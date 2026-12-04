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
assertion. Exit 3 indicates package, lock, or concrete policy admission
failed. Use `af lang test WORKFLOW.afl --scaffold-mocks` to print the
compiler's mock selectors and result-field placeholders.

- The [suite schema](../../schemas/afl-sim-suite-v1.json) describes the fixture
  shape. Mock result fields are checked against the compiled operation's
  result type. Exact selectors take precedence over loop wildcards.
  The closed suite expectation supports terminal state, outputs and other
  behavioral assertions. Regression tests check effect counts, attempts,
  and simulated time on the report.
- The [report schema](../../schemas/afl-sim-test-report-v1.json) covers the
  matched and mismatched assertions, terminal state, outputs, effect counts,
  and ordered events for each case and seed. Boot time starts at zero and
  UTC starts at the fixture timestamp. Decision waits spend boot time.
- Simulated signers are fixture data. The executor shares the compiler's
  distinct-principal matching and operation catalog. It evaluates the
  decision exclusions and consumer arguments before a fake mutation can
  consume a receipt. Simulation uses the same source and package loader
  as `af lang check`, including its lock validation. Every connector response
  comes from the fixture or the in-memory fake remote ledger.
- Ordinary mock errors spend the attempt latency and declared backoff on each
  retry. AFL diagnostic codes and the explicit mock error `non_retryable`
  stop after one attempt. Exhausted retries preserve the mock error.
- Fault injection selects lost acknowledgements for reconcilable mutations
  after the remote commits. It also lets selected timed-out requests commit
  at their fixture latency. The seed and step path determine the schedule.
  The scheduler checks the independent ledger using the same frame, operation
  and arguments before retrying. A confirmed absence permits a retry, a known
  commit returns its result, and an unresolved effect escalates as
  `AmbiguousEffect`. Reconciliation spends its configured timeout in virtual
  active and wall time. A timed-out reconciliation also spends cancel grace.

## RC1 fault run

The command above returned 0 with 1,700 matched case runs and zero assertion
failures. The simulated workflows had these terminal outcomes and effect counts.

| Suite | Cases × seeds | Succeeded | Cancelled | Escalated | Effect calls | Remote commits | Receipts consumed | Lost completions reconciled |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| af-dev-issue | 10 × 100 | 400 | 400 | 200 | 12,700 | 400 | 400 | 193 |
| review-pipeline | 7 × 100 | 200 | 300 | 200 | 6,200 | 200 | 200 | 0 |

All 193 lost acknowledgements for `git.open_pr` reconciled. The catalog
classifies `git.merge` as a mutation without reconciliation, so the
acknowledgement-loss fault is scoped to `git.open_pr`. Each successful
publication used one receipt and recorded one simulated remote commit.

The development oracle previously allowed zero active and boot milliseconds
for those successful cases. With fault recovery enabled, an affected case
spends the original 0 ms plus one 120,000 ms reconciliation. The workflow
declares a 2-minute call timeout and one retry, with zero backoff and cancel
grace. Reconciliation defaults to the call timeout. The signed active bound
allocates `(1 + 1) × (120,000 + 0) = 240,000 ms` for reconciliation and
`(1 + 1) × 120,000 + 0 + 240,000 = 480,000 ms` for the call as a whole.
The test asserts the measured virtual reconciliation interval separately
and retains the original bounds for the rest of each case.
