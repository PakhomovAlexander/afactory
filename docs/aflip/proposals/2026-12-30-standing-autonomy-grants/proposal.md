# AFLIP-2026-12-30-standing-autonomy-grants — Standing Autonomy Grants, live revocation floor, and auto-merge on green CI

Kind: tooling
Requires: AFLIP-2026-12-09-aflip-process
Supersedes: none

## Problem

Under `afl-trust/1` (`v0.16.0-rc.13`), every consequential PR publication, merge, or workflow promotion requires an interactive human `decide` signature and per-run plan confirmation. Running autonomous SDLC workflows on cron (`green_ci.afl`, `flaky_test_autofixer.afl`, `bugfix.afl`, `implement.afl`, and `workflow_meta_improve.afl`) without human supervision is impossible while every PR blocks on interactive approval, yet removing all authority checks would allow runaway spend, weakened verifiers, or continued use of revoked signing keys.

## Proposed behavior

Introduce `afl-trust/2` **Standing Autonomy Grants** backed by cross-release `af/authority-ledger@1` and monotonic live `af/revocation-floor@1`:

1. **Sign once per project window:** A repository owner signs a bounded, renewable, revocable Standing Autonomy Grant in `.af/trust.toml` specifying:
   - Allowed workflow classes and Ring-0 protected paths (verifiers, CI definitions, trust roots, and holdouts remain strictly non-editable by autonomous bots).
   - Rolling-window run, token, and USD ceilings (`window`, `max_runs`, `max_tokens`, `max_cost_usd`) plus consecutive-failure and consecutive-rollback circuit breakers (exact initial Tenant #1 ceilings are `TBD` awaiting owner sign-off).
   - **Host-issued exact-subject standing authorization (`StandingGrantAuth@1`):** For admitted unattended runs whose scope lies within an active Standing Autonomy Grant, the synchronous host coordinator/broker mints a short-lived, exact-subject `StandingGrantAuth@1` token with the canonical field set `(grant_digest, trust_serial, live_revocation_floor_rev, rolling_budget_reservation_id, dual_clock_expires_at, exact_subject_digest, required_evidence_digest)` — matching `FORMAL-SPEC.md` §4.2 identically (dual-clock expiry rejects expiration on either monotonic boot clock or UTC clock; stale `trust_serial` fails closed). Mutating publication, merge, and Ring-2 workflow-pin rollout sinks (`open_pr_with_report@2`, `repair_pr_metadata@2`, `merge_cas@2`, `activate_bounded_canary@1`, `promote_workflow_pin@1`) accept `AuthorizationProof = HumanReceipt(Receipt<Decide>) | StandingAuth(StandingGrantAuth@1)` where permitted by ring and grant policy, while Ring-0 mutations, signed binary releases (`ReleasePromotionCap`), and excluded high-risk operations continue to require `HumanReceipt(Receipt<Decide>)`.
   - Auto-merge authorization: all PRs produced by admitted workflows may execute `github.merge_cas@2` automatically via `StandingGrantAuth@1` once protected-base CI and required automated checks pass for the exact `base_sha`/`head_sha` and current labels.
2. **Live revocation intersection:** Every admission, `StandingGrantAuth@1` issuance, brokered write, and merge checks the active signer, `trust_serial`, and principal epoch against linearizable `af/revocation-floor@1` head evidence; stale, regressed, or revoked authority fails closed.
3. **Ring-1 vs Ring-2 meta-evolution:** For Ring-2 workflow/prompt edits, **auto-merge** requires sealed holdout 4x4 Pareto + 100% planted traps + protected-base CI green, while subsequent **workflow-pin promotion** (`promote_workflow_pin@1` via `WorkflowPinActivationCap`) strictly requires verified `MergeReceipt` + `ReleaseProof` + `CertifiedRolloutCap` + mandatory reversible canary/watchdog checks (keeping merge and pin promotion cleanly ordered and non-circular). Ring-1 meta-optimizer self-edits require frozen `Gen_k` + 100% planted-trap meta-corpus verification and remain **blocked from `StandingGrantAuth@1` across publication, merge, and pin activation** until the owner resolves the deferred Ring-1 policy (immediate promotion vs. 24h veto window, currently `TBD`).

## Examples and conformance

- **Passing case:** `flaky_test_autofixer.afl` runs under a valid `afl-trust/2` Standing Autonomy Grant, fixes a race in a non-Ring-0 test file, passes protected-base CI and independent review (`0` blockers), and executes `github.merge_cas@2` unattended via `StandingGrantAuth@1` while debiting the 24h rolling budget in `af/authority-ledger@1`.
- **Refusal case 1 (Ring-0 tamper):** A workflow candidate touches `.github/workflows/ci.yml` or `.af/trust.toml`; boundary verification fails closed (`FatalBoundaryRejected`) with zero PR opened and zero budget spent on trials.
- **Refusal case 2 (Revoked key / stale trust serial / expired dual clock / absent grant / budget exhausted):** After a key is appended to `af/revocation-floor@1`, `trust_serial` lags behind the floor, either clock exceeds `dual_clock_expires_at`, the workflow has no matching `[standing_autonomy]` grant stanza, or the 24h rolling budget hits its ceiling, the next scheduled trigger or brokered sink fails closed (`E_SIGNER_KEY_REVOKED` / `E_TRUST_SERIAL_STALE` / `E_GRANT_EXPIRED` / `E_STANDING_GRANT_ABSENT` / `E_ROLLING_BUDGET_EXHAUSTED`) and surfaces an owner notification.

## Compatibility and delivery

- Affected shapes: `afl-trust/2`, `af/authority-ledger@1`, `af/revocation-floor@1`, `af/project-selection@1`.
- Existing `afl-trust/1` workflows remain valid on their captured release stores (`ADR-0145`).
- Target delivery: Self-Improving SDLC Phase 1 / Wave 1 (following closure of the Wave-0 empirical gap prerequisites `GAP-RC13-01`, `02`, `09`, `12` and shipping alongside Wave-1 runtime gaps `GAP-RC13-05`, `06`, `07`, `08`, `10`, `11`; distributed pool scheduling `GAP-RC13-03` and durable multi-tranche continuations `GAP-RC13-04` close in Phase 2 / Wave 2 when continuous fleet cron cuts over onto `@af/pool@1` + Etcd `v2`). Availability will be recorded in `record.json` once conformance tests and signed release proofs pass.

## Alternatives, objections and open decisions

- **Alternative considered:** Keep per-PR interactive `decide` prompts. Rejected because it contradicts unattended cron-driven SDLC maintenance.
- **Open decisions (independently gated per operational stage):**
  1. *(Gates Stage 1 / Phase 1 Tenant #1 standing-autonomy activation)* Initial rolling run/token/USD ceilings per workflow class for Tenant #1 (`PakhomovAlexander/afactory`).
  2. *(Independently gates Stage 3 Ring-1 self-edit activation; Ring-1 stays blocked from `StandingGrantAuth@1` until resolved)* Whether Ring-1 meta-optimizer self-edits auto-promote immediately after `Gen_k` meta-corpus + CI pass or observe a 24h owner veto window.
