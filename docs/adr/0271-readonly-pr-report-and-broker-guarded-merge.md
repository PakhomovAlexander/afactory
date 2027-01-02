# ADR-0271: Read-only PR report inspector and broker-redeemed guarded auto-merge

**Status:** proposed (2027-01-02). Companion ADR to
`AFLIP-2026-12-30-readonly-pr-report-and-broker-merge`. Amends in part
[ADR-0270](0270-let-ci-maintain-the-lines-added-block.md) and
[ADR-0142](0142-carry-the-af-task-report-in-every-pull-request.md) once enforcement commit `E` is
activated, while preserving
[ADR-0268](0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md) unchanged.

## Context

Under [ADR-0270](0270-let-ci-maintain-the-lines-added-block.md), `.github/workflows/pr-report.yml`
holds `pull-requests: write` so hosted CI can refresh `<!-- af-pr-lines:v1 -->` in pull request
descriptions. Under [ADR-0142](0142-carry-the-af-task-report-in-every-pull-request.md), every
non-exempt pull request carries either a verified `<!-- afl-run-report@1 ... -->` or an
`<!-- af-task-report:v1 -->` block.

For the Self-Improving Autonomous SDLC platform (Epic `#1563`), Ring-0 hosted verifiers must hold
strictly read-only permissions (`contents: read`, `pull-requests: read`, `checks: read`, zero PR
body writes) so verifiers never share mutation authority with AFL publication writers. In addition:

1. `afl/run-report@1` requires a human `SignedDecision` and a positive `issue` number, so it cannot
   represent autonomous `StandingGrantAuth@1` runs or non-issue cron triggers such as `green_ci.afl`.
2. Automated `merge_cas@2` on green CI requires independent submission-time re-derivation of
   required checks and live PR labels, refusing merges on `E_VALIDATION_SELECTION_DRIFT` or when
   atomic/serialized validation-state enforcement is unavailable (`E_GUARDED_MERGE_UNAVAILABLE`).

## Decision

1. **Allocate closed `afl/run-report@2` (ADR-0145).** Preserve `afl/run-report@1` unchanged for
   historical pre-`E` inspection. Introduce `afl/run-report@2` (`af:run-report:v2\0` signing
   domain) carrying the mandatory 8-link evidence digest chain, `AuthorizationProof`
   (`HumanReceipt` or `StandingGrantAuth@1`), and either an `Issue` origin or a verified
   `NonIssueTrigger` origin.
2. **Staged cutover to read-only `pr-report.yml` (amends ADR-0270 & ADR-0142 at commit `E`).**
   - **Pre-`E` (current transition):** Existing `.github/workflows/pr-report.yml` behavior,
     `<!-- af-task-report:v1 -->`, and `<!-- afl-run-report@1 ... -->` remain accepted while
     `afl/run-report@2` writer/inspector parity and the qualified PR metadata writer/repair path
     (`open_pr_with_report` / `repair_pr_metadata` under `BusinessMutationReservation@1`) are
     deployed and conformance-verified.
   - **At and after enforcement commit `E`:** `.github/workflows/pr-report.yml` drops
     `pull-requests: write` (strictly read-only) and passes `--enforce-post-e` to
     `scripts/check-pr-report.py`. Non-exempt PRs must carry either a verified
     `<!-- afl-run-report@2 ... -->` envelope (Route 1) or a waived native
     `<!-- af-task-report:v1 -->` paired with a consumed `<!-- af-gap-waiver:v1 -->` (Route 2).
     Bare legacy `@1` envelopes fail closed (`E_LEGACY_REPORT_VERSION_INSUFFICIENT_POST_E`) and
     unwaived native reports fail closed (`E_UNWAIVED_NATIVE_REPORT_FORBIDDEN`).
   - **ADR-0268 preserved:** An unexpected `<!-- af-pr-quarantine:v1 -->` block on a PR adding zero
     newly quarantined tests continues to fail closed (`E_PR_FORBIDDEN_QUARANTINE_BLOCK_PRESENT`).
3. **Broker-only guarded `merge_cas@2`.** Hosted workflows never hold ambient merge tokens. Before
   submitting a merge, the synchronous write broker independently re-derives required checks from
   protected-base policy, exact `(base_sha, head_sha)`, actual diff paths, and live PR labels,
   verifies live parent authority and `af/revocation-floor@1`, refuses drift
   (`E_VALIDATION_SELECTION_DRIFT`), and disables automated merge if atomic/serialized
   validation-state enforcement cannot be guaranteed (`E_GUARDED_MERGE_UNAVAILABLE`).

## Consequences

- Hosted CI verifiers stay strictly Ring-0 read-only once commit `E` activates.
- Existing pre-`E` PR workflows continue without disruption until `E` lands after full writer and
  inspector verification.
- Auto-merge on green CI cannot race label additions or stale check lists.
