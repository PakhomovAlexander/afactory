# AFL RC1 simulation

`af lang test` compiles each suite's AFL source with the offline compiler and
executes the resulting `afl/ir@1`. A source argument selects its neighboring
`.afl.sim.json` suite. The two RC1 suites sit beside the original blueprints in
[the AFL fixtures](../afl-lang/tests/fixtures).

```sh
target/debug/af lang test \
  crates/afl-lang/tests/fixtures/af-dev-issue.afl.sim.json \
  crates/afl-lang/tests/fixtures/review-pipeline.afl.sim.json \
  --faults --seed 1..100 --json
```

Seed ranges are inclusive and default to `1..1`.
Exit 0 means every case matched its assertions. Exit 1 indicates a source
read or compiler error. Exit 2 indicates invalid invocation, fixture, mock or
assertion. Exit 3 indicates package, lock, policy, or environment admission
failed, or that required budget verification was unavailable. Use
`af lang test WORKFLOW.afl --scaffold-mocks` to print the
compiler's mock selectors and result-field placeholders.

The zero-configuration quickstart uses symbolic local mocks. Only these mocks
have zero-cost authority, and their report always leaves the paid budget
unverified. Pass `--env FILE` with an `afl-env/1` document to simulate paid
attempts against pinned provider ceilings. Every agent dispatch, including a
retry, reserves its provider's explicit positive `max_attempt_cost_usd` against
the shared workflow `max_cost_usd`. An attempt with a missing pin or insufficient
budget is refused before dispatch. Observed outcomes settle the simulated
ceiling. Unknown outcomes keep their reservations. Accounting is exact to
18 fractional places. The simulation uses only fixture responses and treats
the environment as data. No provider or credential backend is contacted.

```sh
af lang test WORKFLOW.afl --env FILE --require-verified-budget --json
```

Use `--require-verified-budget` when matching assertions alone is insufficient.
A case verifies the simulated paid budget when a successful, matched run
settles priced attempts and leaves no outstanding ceilings. The report records
the cost mode, the verification result, and each case's settled and outstanding
ceilings as exact decimal USD strings. A suite can match an expected budget
refusal while carrying an unverified paid budget. Verification applies to
the supplied simulation ceilings. Actual provider charges are outside the
simulation. A budget hook evaluates after an agent attempt updates the ledger.
Its percentage is the floor of 100 times settled plus reserved cost divided by
the ceiling. A matching hook fires once, including for a zero-cost attempt or
an attempt below one percent. Registering the hook does not produce a budget event.

- The [suite schema](../../schemas/afl-sim-suite-v1.json) describes the fixture
  shape. When a direct call or reconciliation observes a successful response,
  its fields are checked against the compiled operation's result type. A
  latency-only mock can exercise a timeout with no observed response. Exact
  selectors take precedence over loop wildcards.
  The closed suite expectation supports terminal state, outputs and other
  behavioral assertions. Regression tests check effect counts, attempts,
  and simulated time on the report.
- The [report schema](../../schemas/afl-sim-test-report-v2.json) covers the
  matched and mismatched assertions, terminal state, outputs, effect counts,
  and ordered events for each case and seed. Boot time starts at zero and
  UTC starts at the fixture timestamp. Decision waits spend boot time.
  `Size` input values are nonnegative JSON integers in bytes. AFL size
  literals support `B`, `KiB`, `MiB`, `GiB`, and `TiB`.
- Unsigned simulation takes signer identities from fixture data. The executor shares the compiler's
  distinct-principal matching and operation catalog. It evaluates the
  decision exclusions and consumer arguments before a fake mutation can
  consume a receipt. Simulation uses the same source and package loader
  as `af lang check`, including its lock validation. Every connector response
  comes from the fixture or the in-memory fake remote ledger.
  A union input can supply its concrete arm as `{"type": TYPE, "value": VALUE}`
  using the compiled type descriptor. Historical bare inputs remain usable
  when one arm matches. A bare string also selects `Text` when it spells a
  valid value of a more specific arm. Use an explicit tag for that arm.
  Comparisons and literal patterns select the arm of the concrete operand.
  Explicit alternatives remain distinct when their values have the same spelling.
- Ordinary mock errors spend the attempt latency and declared backoff on each
  retry. AFL diagnostic codes and the explicit mock error `non_retryable`
  stop after one attempt. Exhausted retries preserve the mock error.
- Fault injection selects lost acknowledgements for reconcilable mutations
  after the remote commits. It also lets selected timed-out requests commit
  at their fixture latency. The seed and step path determine the schedule.
  The scheduler checks the independent ledger using the same frame, operation
  and arguments before retrying. A confirmed absence permits a retry and
  preserves `E0702` after timeout retries are exhausted. A known commit
  returns its checked response, and an unresolved effect escalates as
  `AmbiguousEffect` without dispatching again. A mutation without a reconciliation
  operation escalates after timeout regardless of the fault schedule. In an
  optional arm the deadline covers approval and all nested work. Each call
  uses the remaining grace up to its own timeout. Expiry before dispatch
  can leave the arm absent, as can a timed-out read. A dispatched
  mutation follows timeout recovery at that deadline, including escalation
  when its outcome remains unknown. For optional mutations, `present: false`
  without a latency or error models absence before dispatch. With a latency,
  it models a scheduled remote request whose successful response is missing.
  Confirmed cancellation can return absence. A committed or pending request
  without a recoverable response escalates and retains its consumed receipt.
  The report counts commits from the independent remote schedule.
  Reconciliation spends its configured timeout in virtual active and wall time.
  A timed-out reconciliation also spends cancel grace.

## RC1 fault run

The command above returned 0 with 1,700 matched case runs and zero assertion
failures. The simulated workflows had these terminal outcomes and effect counts.

| Suite | Cases × seeds | Succeeded | Cancelled | Escalated | Effect calls | Remote commits | Receipts consumed | Lost completions reconciled |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| af-dev-issue | 10 × 100 | 400 | 400 | 200 | 12,700 | 400 | 400 | 193 |
| review-pipeline | 7 × 100 | 200 | 300 | 200 | 6,200 | 200 | 200 | 99 |

All 193 lost acknowledgements for `git.open_pr` and 99 for `git.merge`
reconciled. The review suite recovered 52 ordinary merges and 47 protected
merges. Each successful publication used one receipt and recorded one
simulated remote commit.

Both workflows declare a 2-minute publication timeout with zero backoff and
cancel grace. Reconciliation defaults to the call timeout. Gate 6 includes
480,000 ms for opening a PR with one retry and 720,000 ms for merging with
two retries. Each recovered acknowledgement adds one 120,000 ms interval
to the case's original virtual time. The test verifies that interval
separately and retains the original bounds for the rest of each case.

## Signed offline simulation

Pass the same `--trust`, `--trust-anchor`, `--trust-anchor-digest` and `--policy`
arguments used for compilation. With authenticated trust, the signed directory
supplies the simulation's owner groups. The suite's repository allowlist must
stay within signed scope and any supplied offline policy allowlist.

A decision mock with a choice supplies `decision_proof` with schema
`afl/sim-decision-proof@1` and a map of principals to detached signatures.
Each signature covers the JCS object with the schema, `ir_digest`, `frame`,
`started_by`, `start_time`, `requested_at_ms`, `choice`, `authority`, `operation`,
`arguments` and `payload_digest`. The authority object comes from the compiled
decision with `exclude` resolved to the sorted, unique principals. The argument
object uses the version 3 typed encoding. Operation and payload digest are
null when absent. The proof is specific to offline simulation.

For a mutation subject to signed path policy, put the complete simulated
base and head trees in `bytestore_fixtures`. Each entry has schema
`afl/sim-cumulative-diff@1`, the `repo`, `base_sha`, `head_sha` and two maps
`base` and `head` from repository-relative path to tree entry digest. The
entry's key is the SHA-256 digest of its canonical JSON. The receipt binds
that digest as `diff_digest`. Simulation recomputes the changed paths from
the two maps, including deletions, and requires the signed protected group
when a verified path matches its policy. All evidence and effects stay within
the offline fixture.
