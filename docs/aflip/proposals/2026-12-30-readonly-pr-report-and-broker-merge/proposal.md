# AFLIP-2026-12-30-readonly-pr-report-and-broker-merge — Read-only PR report inspector and broker-redeemed auto-merge

Kind: process
Requires: AFLIP-2026-12-09-aflip-process, AFLIP-2026-12-30-standing-autonomy-grants
Supersedes: none

## Problem

Under `ADR-0270`, `.github/workflows/pr-report.yml` holds `pull-requests: write` to refresh `<!-- af-pr-lines:v1 -->` directly inside a hosted CI workflow, violating strict separation between read-only Ring-0 verifiers and mutating AFL publication paths. Simultaneously, enabling unattended **auto-merge when CI passes** across all PRs requires a credential-isolated merge sink that independently rederives required checks and current labels at submission time so stale or partial check lists cannot merge unverified code.

## Proposed behavior

1. **Read-only `pr-report.yml` (amending `ADR-0270` and `ADR-0142` while preserving `ADR-0268`):** Narrow `.github/workflows/pr-report.yml` to strictly read-only `GITHUB_TOKEN` permissions (`contents: read`, `pull-requests: read`, `checks: read`, zero PR-body writes). Move `<!-- af-pr-lines:v1 -->` and conditional `<!-- af-pr-quarantine:v1 -->` rendering and refresh into admitted PR publication/repair writers under `BusinessMutationReservation@1`—explicitly requiring both (a) a qualified metadata writer/repair operation (Wave 1 broker `GAP-W1-PUB-01` `open_pr_with_report` / `repair_pr_metadata`, superseded in Wave 2 by `@af/github@2/{open_pr_with_report@2, repair_pr_metadata@2}`), and (b) **`afl-run-report@2`** writer + inspector support (allocating a new closed report version under `ADR-0145` that binds `AuthorizationProof` = `HumanReceipt` or `StandingGrantAuth@1` and either a bound issue number or verified non-issue trigger origin such as cron `green_ci`, because shipped `afl-run-report@1` requires a human `SignedDecision` and positive issue number) to be live and conformance-verified **before** `pr-report.yml` drops `pull-requests: write` or rejects unwaived native reports.
2. **Broker-only guarded auto-merge (`merge_cas@2` + JIT `afl/hosted-write-grant@1`):** Hosted workflows never hold ambient merge or release write credentials. At merge dispatch, the synchronous write broker independently derives the required hosted check universe from protected-base policy, exact `base_sha`/`head_sha`, actual diff, and current PR labels, verifies live parent authority (`StandingGrantAuth@1` or `Receipt<Decide>`) and `af/revocation-floor@1`, atomically redeems a single-use deadline-clamped write grant, and executes CAS merge once CI passes.

## Examples and conformance

- **Passing case 1 (Signed AFL publication, Route 1):** An admitted `bugfix.afl` (issue-backed) or `green_ci.afl` (cron/non-issue origin) PR embeds a valid signed `<!-- afl-run-report@2 ... -->` envelope (binding `StandingGrantAuth@1` or `Receipt<Decide>` plus verified issue or trigger origin) and fresh `<!-- af-pr-lines:v1 -->` (plus `<!-- af-pr-quarantine:v1 -->` iff quarantined tests are added), passes read-only `pr-report.yml` and all required protected-base CI checks, and is merged automatically by the broker via `merge_cas@2` under `StandingGrantAuth@1`. Interactive human-signed PRs using shipped `<!-- afl-run-report@1 ... -->` remain valid on their captured release scope.
- **Passing case 2 (Waived native publication, Route 2):** Under a consumed per-job capability waiver, a native `af task` PR embeds `<!-- af-task-report:v1 -->`, `<!-- af-gap-waiver:v1 -->`, fresh `<!-- af-pr-lines:v1 -->`, and a signed `waiver_execution_receipt` binding exact `task_report_sha256`, selected impl/verify Task & Attempt IDs, Link-8 governance proof, and Git tree/diff digests; read-only `pr-report.yml` verifies all 8 links and passes.
- **Refusal case 1 (Post-cutover unwaived native report):** After the companion `ADR-0142` amendment takes effect at enforcement commit `E`, a non-exempt PR supplies `<!-- af-task-report:v1 -->` and `<!-- af-pr-lines:v1 -->` without a signed `<!-- afl-run-report@2 ... -->` (or eligible `@1`) envelope and without a consumed per-job `<!-- af-gap-waiver:v1 -->` + `waiver_execution_receipt`; read-only `pr-report.yml` fails closed (`E_UNWAIVED_NATIVE_REPORT_FORBIDDEN`). Prior to `E`, the existing `ADR-0142` native Task report route remains accepted.
- **Refusal case 2 (Label drift after verification):** A label expanding required CI coverage is added after `wait_checks@2` completed; the broker rederives the required check universe at merge time and rejects the stale merge attempt (`E_VALIDATION_SELECTION_DRIFT`).
- **Refusal case 3 (Unexpected quarantine block):** A PR with zero newly quarantined tests carries `<!-- af-pr-quarantine:v1 -->`; read-only `pr-report.yml` fails closed (`E_PR_FORBIDDEN_QUARANTINE_BLOCK_PRESENT`), preserving `ADR-0268`.

## Compatibility and delivery

- Requires companion ADRs amending **`ADR-0270`** (zero PR-body writes in `pr-report.yml`) AND **`ADR-0142`** (gating native `af task` reports behind a per-job waiver after enforcement commit `E`, keeping the existing `ADR-0142` native route intact through the transition), plus `afl-run-report@2` writer/inspector parity and GitHub branch-protection authorization for the AFactory write broker on `main`.
- Target delivery: Self-Improving SDLC Phase 1.

## Alternatives, objections and open decisions

- **Alternative considered:** Keep `pull-requests: write` in `pr-report.yml` and use GitHub's native auto-merge button with ambient PATs. Rejected because hosted verifiers must stay Ring-0 read-only and merges must revalidate live revocation and complete check selection atomically.
- **Open decisions:** Exact GitHub App / broker identity binding for `PakhomovAlexander/afactory` `main` branch protection will be finalized during Phase 1 cutover.
