# ADR-2026-07-07-accept-verified-afl-reports-in-the-pr-gate: Accept verified AFL reports in the PR gate

**Status:** proposed (2026-07-07).

## Context

[ADR-0142](0142-carry-the-af-task-report-in-every-pull-request.md) requires a legacy Task report
block. The read-only AFL job already verifies a signed report against the exact PR and trusted
base. Requiring both reports duplicates reporting for an AFL publication.

## Considered options

- Require both reports. This duplicates evidence for a signed AFL publication.
- Accept a signed report marker from the body. A marker alone conveys no verified evidence.
- Accept a successful verified verdict from the same read-only job. This reuses the existing
  verification and preserves the quality checks on the description.

## Decision

Supersede the legacy-only report requirement of ADR-0142. A successful `verified` verdict
satisfies the report requirement for the exact description the job verified. Any legacy block
present still goes through its existing validation. An explicit `not-required` verdict keeps
the legacy report requirement for non-exempt PRs. A failed or skipped AFL job still fails the
required check.

What and Why prose follows the signed envelope and precedes any native blocks on an AFL PR.
The signature covers the same prefix as before. Each job still uses the trusted base under
`pull_request_target`. The lines refresh and quarantine checks retain their existing authority.

## Consequences

Publishers can qualify an AFL report without a duplicate legacy report. Authors supply What and
Why in the description. The required check refuses to apply a verdict to edited description bytes.
