# AFLIP-2026-12-09-type-check-evidence — Type check evidence for the selected candidate

Kind: language
Requires: none
Supersedes: none

## Problem

An agent editing the issue-development workflow can pass a patch digest into the checks slot at `verify_goal`. The two arguments have the same AFL type, `Digest`. In a scratch copy, changing one expression from `checks_digest: dev_loop.checks_digest` to `checks_digest: dev_loop.diff_digest` passed static validation and all ten existing strict issue simulations at seed 1. One additional `expect_input` assertion on the protected-path approval case passed on the original and caught the edited workflow at `eval_gate` with `E0805`. The probe used signed macOS AF 0.15.4-rc.1 and symbolic local mocks. Native goal verification already joins the check receipt to the selected round, sealed tree and task profile. [Recorded experiment](evidence/rc1-digest-substitution.json) · [Source call](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a/docs/design/afl-v1/scenarios/af-dev-issue.afl#L223) · [Native verification](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a/crates/afl-engine/src/reducer/review.rs#L328)

The archived observation has SHA-256 `fa571d784101e99aa8ae42dc684089305b469f18fd073679b1e0565c1e14197a`.

## Proposed behavior

Cover one path first. The bundled task check produces check evidence for a particular tree and execution round. The bundled snapshot operation produces a patch digest. The checks slot in `@af/review@1.verify_goal@1` consumes the task-check evidence for the candidate, round and profile that the native verifier selects. These relationships come from the operation contracts. A field’s spelling or an equal hash string cannot establish provenance.

Carry the relationship through named values, record projections and bounded loop state. Reject a statically known mismatch at the consumer argument. If the relationship depends on runtime values, retain the obligation and require the simulator and native verifier to check it before accepting the goal. Unknown provenance cannot by itself authorize acceptance. Scope this first change to the named producers and consumer. General package annotation syntax can follow experience with this path. [Current contracts](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a/crates/afl-ir/src/catalog.rs#L229)

## Agent experience and conformance

Use the existing command `af lang validate FILE --json` for the source cases below. The rows describe the behavior a future implementation must demonstrate.

| Case | Expected evidence |
| --- | --- |
| The checks slot takes the task-check result for the selected candidate and round | Validation succeeds. A strict case with matching concrete identities reaches the verification step and consumes those check results. |
| The checks slot takes the patch digest from the sealing step | Validation fails at that argument. The diagnostic identifies the expected kind, supplied kind and producer location. The example’s in-scope checks value appears as a repair candidate when its subject can be established. |
| The supplied check evidence is for tree A, while the candidate is statically known to be tree B | Validation fails for a subject mismatch even though both evidence values have the right kind. The diagnostic identifies both producer locations. |
| A repeated round checks the same tree, and a stale receipt can only be distinguished when the round is known | A strict simulation selecting the earlier round’s receipt refuses verification of the later round. The same check must refuse at the native boundary. The fixture records zero PR publications. |
| A branch or input determines the candidate tree and the compiler cannot resolve equality | Run the same workflow against one matching and one mismatching fixture. Only the matching fixture may satisfy the evidence obligation. |

As an immediate baseline, the focused RC1 fixture places the check producer’s digest at `mocks.eval_gate.expect_input.checks_digest` in `protected_path_approved_with_ci_owner`. Run it with `af lang test af-dev-issue.afl.sim.json --json`. This assertion checks concrete data on one path. The language change should diagnose a provable kind error even when the author omits the assertion. The stable code for the proposed static diagnostic is still open.

## Alternatives, compatibility and availability

Adding input assertions to each affected case is available today and reproduced the failure. It requires each fixture author to restate the relationship. Two named digest kinds would catch the observed substitution while still accepting a well-typed check for a different candidate. The proposed subject check also covers that second failure.

The public source contract would tighten. The current reference loop uses an empty diff digest as its initial checks value before any checks exist. The proposal needs a representation for that state and evidence that all paths reaching goal verification supply a real completed check. Ordinary values of type `Digest` elsewhere remain outside the pilot. Historical Pins and signed receipt bytes retain their original semantics. If the adopted design changes a persisted contract, identify its new version and update its writer, reader, schema and conformance fixtures together. [Reference initialization](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a/docs/design/afl-v1/scenarios/af-dev-issue.afl#L104) · [Repository versioning decision](https://github.com/PakhomovAlexander/afactory/blob/080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a/docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)

## Open decisions and dissent

- Should the example model the unchecked round explicitly, or can path-sensitive analysis prove the initial value cannot reach the consumer? Show the verifier cost and the diagnostic each option produces.
- What representation keeps a deferred subject obligation visible in compiler output and ensures the simulator exercises it? Specify the expected JSON diagnostic fields, error code and schema impact before review.
- Evidence for this draft covers the digest substitution. The wrong-tree and stale-round cases are proposed conformance tests. Reviewers should challenge whether the additional checks justify the implementation cost. No formal challenge or language decision has been recorded. No release is listed as providing the proposed feature.
