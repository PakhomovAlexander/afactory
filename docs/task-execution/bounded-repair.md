# Bounded repair after embedded Review

The `bounded-repair` fixture implements a pagination ticket, receives an original S1 Finding
about negative offsets, repairs the code into S2, checks S2, and independently verifies that
Finding. It uses the same Review package boundary as ordinary reviewed implementation.

```text
Task: implement this Jira ticket                  one parent allowance: 8 Attempts
  |
  +--> implement S0 --> seal S1 --> call Review(S0, S1, empty history)
                                      |
                                      +--> checks --> reviewers --> canonical Round 1
                                                                   |
                             +-------------------------------------+
                             |
                         review_accept
                             |
              +--------------+--------------------------+
              | passed       | failed                   | incomplete
              v              v                          v
             S1       call bounded repair              incomplete S1
                      |  repair original claims
                      |  seal S2
                      |  attest S1-to-S2 paths, rebind original claims to S0-to-S2
                      |  check S2
                      |  independent fix verifier
                      v
                 targeted acceptance
                             |
                             v
                  typed Select of final Snapshot, checks and acceptance
                             |
                  independent goal evaluation on selected source
                             |
                  require repair guarantee AND goal acceptance
                             |
                  explicit delivery to a new local worktree
```

The repair call has a three-Attempt ceiling: repair, checks, and fix verification. The parent
protects six verification Attempts before implementation starts: three for initial Review,
two for repair and one for the final requirements evaluation. Conditional paths retain their bounds and selected values across resume. A real-process
interruption test kills the CLI during a started verifier Attempt and resumes after lease expiry;
the original Round and repair context retain their IDs, and the lost Attempt remains charged.
A call that cannot hold its protected verification plus unconditional paid work is refused.
Neither a child call nor a retry creates another budget.

## Two explicit guarantees

`af/ReviewedImplementation@1` requires complete current-Snapshot Review. Targeted repair cannot
produce this acceptance type. A Task can explicitly request `verification =
"review_or_targeted_fixes"`, or use an installed `repair_allowed_implementation` Task-kind
profile, to require `af/RepairAllowedImplementation@1` instead. The captured project Review
policy must also set `allow_targeted_repairs = true`. This is independent of Worker settings.

The latter receipt records `scope = complete_review` when S1 passes the original Review and
`scope = targeted_fixes` when repair succeeds. The public type and exact verifier policy prevent
a targeted branch from satisfying a Task that requires complete S2 Review. A heavy strategy
must explicitly admit another discovery Round to obtain that stronger guarantee.

## Evidence and history

Review exposes a typed `af/TaskReviewClaims@1` repair input containing the original claim text,
file/line, remedy, view IDs and closed Round ID. Repair Workers receive these declared inputs without a
parent transcript or ambient Ledger access.

`attest_fixes` checks that S2 is the direct sealed descendant of S1 and computes the S1-to-S2
changed paths. It rebinds the original Ledger to the S0-to-S2 Subject without closing another
Round. `af/TaskRepairContext@1` retains original view IDs, current view IDs, per-Finding
`ChangeAttestation@1` artifacts and the exact `VerificationContinuation@1`.

A reserved `fix_verify` Worker receives only current source, repair context and passing current
checks. Its typed reply must account for every original Finding with the exact current view,
Subject and attestation. `repair_accept` emits one `af/TaskFixReceipt@1` per Finding and a
`RepairAssessment@1` with the distinct `targeted_fixes` scope. Missing output produces explicit
inconclusive receipts without impersonating a verifier Attempt. Negative receipts, failed
checks, unresolved required Demands and scope-authority failures cannot produce acceptance.

The original closed Round remains immutable, including its Finding-bearing conclusion. Task
inspection displays `review_rounds` and `repair_assessments` separately. Delivery follows the
bounded captured Snapshot ancestry back to exact S0; it never recaptures live HEAD.

## Credential-free example

Copy `fixtures/task-runtime/bounded-repair` into a new Git repository, commit the fixture,
then run these commands:

```sh
af task plan --file ticket.json --json
af task run repair-cli --execute --json
af task deliver repair-cli --confirm repair-cli \
  --branch pagination-fixed --worktree ../pagination-fixed
```

The fixture verifies one original negative-offset case and the existing pagination check. Its
eight command Attempts demonstrate mechanics and authority; they run without a live model.

## AFL V1 template for implementation and bugfix workflows

The [targeted-repair template](../../.af/afl/lib/targeted-repair.afl) starts with a sealed
candidate. Copy the schemas, subflow and required imports into the caller's AFL source.
Use the example workflow to bind four separate agents for repair writing, bugs discovery,
correctness discovery and read-only fix verification. The caller provides the original base
SHA, the sealed candidate and the requirements ArtifactRef, and selects the check profile.
Set the bounded `policy.max_repair_rounds` to 1–3. The initial check and assessment count
as round one. A value of 2 allows one repair. For the migration, bind `blockers_only`
from the pipeline's reviewed severity policy. The default gates on blockers and majors
and the blocker-only setting treats majors as advisory. Minors are advisory in both modes.
Before a live migration, bind a writer harness that accepts `input.open_findings` and
returns a PatchCandidate against the mounted candidate tree. The native Codex writer's
closed issue-implementation input requires an explicit binding for this structured handoff.

Each round runs the check profile against its current sealed tree. A failed check sends
its summary and any already-open findings to the next repair round. The first green tree
gets a parallel bugs and correctness review. Once discovery opens findings, later green
trees go to the independent fix verifier. The verifier receives the checked candidate tree and diff,
the original finding snapshot's commit and diff digest, the current check digest and the structured
findings grouped by reviewer and severity. The subflow requires an exact match of the
verified findings for acceptance. A partial verdict leaves the original set open for the
next round. This keeps one stable verification obligation across retries.

The caller handles the returned `result.assessment.outcome`.

| Outcome | Meaning |
| --- | --- |
| `review_passed` | Checks passed and discovery found no required fixes on the returned snapshot. |
| `targeted_fixes_passed` | Checks passed and the independent verifier confirmed all required findings on the repaired snapshot. |
| `changes_requested` | Rounds ran out with required findings still open after the latest green check. |
| `checks_failed` | Rounds ran out with the latest check failing. Any outstanding review findings are retained. |

Use the latest snapshot and check digest for any outer goal evaluation. Keep publication
and acceptance decisions in the caller. This AFL result carries workflow evidence. Native
Task acceptance still requires the exact typed receipts and authority described above,
and `targeted_fixes_passed` carries the narrow guarantee from ADR-0054.

Run the strict neighboring simulation suite offline with the CLI built from this checkout.
The template uses local AFL `schema` declarations. The released `af 0.16.0` binary pinned
by this checkout predates those declarations.

```sh
af lang check .af/afl/lib/targeted-repair.afl
af lang compile .af/afl/lib/targeted-repair.afl
af lang test .af/afl/lib/targeted-repair.afl
```

### Phase 1 implementation and bugfix workflows

The AFL V1 programs use versioned Git and check operations and the repository's major
severity gate. Both discovery lanes keep blockers and majors as repair obligations.
Minors remain advisory. The first round checks the initial sealed patch. A second round
can repair the gate failure or the open findings. A separate read-only agent verifies
the exact finding set on the repaired tree, and an independent evaluator checks the Task
requirements on the final candidate. The program reports `verified`, `changes_requested`,
or `gate_failed`. The evaluation output is absent when checks or review stopped the workflow
before goal evaluation. The repair assessment records whether verification covered a clean
discovery round or the original findings only.

| Workflow | AFL source |
| --- | --- |
| `impl/default-codex` | [default-codex.afl](../../.af/afl/impl/default-codex/default-codex.afl) |
| `impl/default-codex-targeted` | [default-codex-targeted.afl](../../.af/afl/impl/default-codex-targeted/default-codex-targeted.afl) |
| `impl/light-kimi-codex` | [light-kimi-codex.afl](../../.af/afl/impl/light-kimi-codex/light-kimi-codex.afl) |
| `bugfix/default-codex` | [default-codex.afl](../../.af/afl/bugfix/default-codex/default-codex.afl) |
| `bugfix/light-codex` | [light-codex.afl](../../.af/afl/bugfix/light-codex/light-codex.afl) |
| `bugfix/light-kimi-terra-sol` | [light-kimi-terra-sol.afl](../../.af/afl/bugfix/light-kimi-terra-sol/light-kimi-terra-sol.afl) |
| `bugfix/research-fix-codex` | [research-fix-codex.afl](../../.af/afl/bugfix/research-fix-codex/research-fix-codex.afl) |

The targeted implementation workflow sets a two-round limit. The other workflows accept a
policy bound of one or two rounds. The research fix workflow requires a research report
ArtifactRef and mounts it for the initial writer alongside the requirements and source tree.
Each workflow has its own directory because `afl.lock` binds the exact program bytes
and package closure. Regenerate it with `af lang pkg lock PATH` after editing a program.
Run the neighboring strict simulation suite with a checkout-built CLI:

```sh
af lang check .af/afl/impl/default-codex/default-codex.afl
af lang compile .af/afl/impl/default-codex/default-codex.afl
af lang test .af/afl/impl/default-codex/default-codex.afl
```

Live pins require the operator's admitted provider bindings, trust and round policy.
The native Task catalog remains the execution authority for the existing TOML packages.
