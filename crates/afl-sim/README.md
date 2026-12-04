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
- Fault injection loses selected mutation completions after the fake remote
  has committed. The seed and step path determine the schedule. Recovery gets
  the recorded result using the same frame, operation and arguments.

## RC1 fault run

The command above returned 0 with 1,700 matched case runs and zero assertion
failures. The simulated workflows had these terminal outcomes and effect counts.

| Suite | Cases × seeds | Succeeded | Cancelled | Escalated | Effect calls | Remote commits | Receipts consumed | Lost completions reconciled |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| af-dev-issue | 10 × 100 | 400 | 400 | 200 | 12,700 | 400 | 400 | 193 |
| review-pipeline | 7 × 100 | 200 | 300 | 200 | 6,200 | 200 | 200 | 99 |

All 292 lost completions reconciled. Each successful publication used one
receipt and recorded one simulated remote commit.
