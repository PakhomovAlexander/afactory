# ADR-2026-12-05-verify-signed-afl-reports-in-hosted-pr-checks: Verify signed AFL reports in hosted PR checks

**Status:** proposed (2026-12-05).

## Context

AFL Git publication produces a detached signed report with enough evidence to
verify without the author Store. The existing PR report workflow validates
the native Task report and maintains Lines added. Its write access is scoped
to that maintenance. The AFL verifier needs the exact PR subject and
independent public verification inputs.

## Considered options

- Select AFL PRs by the envelope marker. Removing the marker would remove the
  verification requirement.
- Run verification in the candidate checkout under `pull_request`. The
  candidate could replace the verifier, trust inputs, or workflow.
- Put verification into the existing write-permitted job. AFL verification
  needs only read access.

## Decision

Add a read-only AFL job to the existing `pull_request_target` workflow.
Same-repository publication refs and the configured publication account
require AFL evidence independently of the description. Claims in the body
also require validation. Admit only the configured author, the publication
ref bound to the envelope, and the exact repository and commit identities
from GitHub.

Use the existing `af lang run-report verify` and `afl/run-report@1` contract
with the trusted base's tooling and public verification inputs. Fetch the
head as Git objects. The approved AFL body and its detached envelope occupy
the start of the description. Native report blocks may follow and remain
subject to the existing native job and its exemptions. The AFL job reads the
current description through the read-only API so an earlier run's bytes
cannot substitute for a stripped envelope. The existing required report job
runs the native checks and also requires a completed AFL verdict in the same
workflow run. Ordinary PRs return an explicit not-required verdict. Failed or
skipped verification blocks the existing required check.

## Consequences

The operator provisions the expected Pin, workflow bytes and public trust
on the reviewed base, and protects the publication namespace. Ordinary PRs
continue to use the native reporting rules. AFL evidence cannot replace the
project's own merge checks. The report schema and publication and merge
authority are unchanged. [Operator setup](../afl-publication.md#operator-setup)
