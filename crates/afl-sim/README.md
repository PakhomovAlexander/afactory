# AFL RC1 simulation

`af lang test` compiles each suite's AFL source with the offline compiler and
executes the resulting `afl/ir@5`. A source argument selects its neighboring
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

A monitor with a named grant requires a matching suite delegation before
its first observation. A granted call also requires a delegation that covers
its operation and scope keys, with room under the send ceiling.

An `on_diff` watch uses `monitor#poll@0` for the silent baseline and
`monitor#poll@1` for the first active poll. Handler mocks use event epochs such
as `monitor@0/step`, regardless of how many quiet polls preceded the event.
An `on_tick` watch continues to use `monitor@0` for its first observation.
Set `error: "read_failed"` on a watch mock to simulate a confirmed read failure.
The watch repeats that mock under its declared retry limit and backoff unless
a selector such as `monitor#poll@1/attempt@1` supplies the first retry's result.
An observation after the watch timeout cannot trigger the handler. Watch mocks
can supply boolean `settled_observations` by name for the monitor's `until`.

Pass `--policy FILE` with an `afl/policy@9` document to supply values to each
suite. File values fill missing suite keys. A key supplied in both places must
have the same JSON value, including list order. A suite's `allowed_repos`
may instead select a subset of the file's repository allowlist. Conflicting
values cause an exit 3 policy error before the affected suite runs any cases.
Suite-only values and workflow defaults still apply where present.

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

A `pause_for_decide` budget threshold requires a positive owner quorum and
a finite `expires`. Gate 6 adds `max_pauses * expires` to the required wall
bound. The default is one pause. Use the mock selector `budget_pause@0` for
the first pause and increasing indices for later pauses. Prefix the selector
with the subflow frame for a threshold declared in a subflow. The decision
uses the `resume_within_cap` choice and the ordinary simulated decision rules,
including detached signatures under authenticated trust. Waiting spends wall
time. Every subsequent attempt still reserves against the original workflow
cost ceiling.

- The [suite schema](../../schemas/afl-sim-suite-v2.json) describes the fixture
  shape. When a direct call or reconciliation observes a successful response,
  its fields are checked against the compiled operation's result type. A
  latency-only mock can exercise a timeout with no observed response. Exact
  selectors take precedence over loop wildcards.
  The closed suite expectation supports terminal state, outputs and other
  behavioral assertions. Regression tests check effect counts, attempts,
  and simulated time on the report.
- The [current report schema](../../schemas/afl-sim-test-report-v2.json) covers the
  matched and mismatched assertions, terminal state, outputs, effect counts,
  and ordered events for each case and seed. Boot time starts at zero and
  UTC starts at the fixture timestamp. Decision waits spend boot time.
  `Size` input values are nonnegative JSON integers in bytes. AFL size
  literals support `KiB`, `MiB`, `GiB`, and `TiB`.
  `git.Sha` input and connector values use lowercase `sha1:<hex>` or
  `sha256:<hex>`. A bare hex literal used as a source `git.Sha` is compiled
  to the corresponding algorithm-prefixed value.
  The contract inventory also tracks the
  [original report schema](../../schemas/afl-sim-test-report-v1.json).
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
  Scalar membership and list subset checks compare values in the allowlist's
  type. Explicit alternatives remain distinct when their values have the same
  spelling. A package `Url` input constrained by a URI allowlist uses the same
  origin and path-segment containment as the `within` expression.
- A bounded `revise` that exhausts its iterations returns the final state with
  `on_exhaust: emit_state`. The `cancel` and `escalate` actions end the case with
  their respective status and use the supplied reason when written with one.
  A `break` returns its state before the exhaustion action runs.
- A `for_each` runs every item within its declared bound. A body without
  `yield` produces an empty list. With `yield`, the output list follows input
  order. The `parallel` setting defaults to one and limits the number of
  simulated items in flight. Admitted items share a virtual timeline. Calls
  dispatch and settle in simulated time, and ready items at the same instant
  run in admission order. Shared budget hooks run on the lane that triggers
  them. A terminal item result stops admission of queued items. Already
  admitted items finish before the join. Among terminal item results the
  highest priority wins, with the first result winning ties. The join precedes
  the next workflow step or, on failure, workflow cleanup. Cleanup registrations
  retain their item scope and run in reverse registration order. Static budget
  checks still multiply the body bound by `max_items`.
- Ordinary mock errors spend the attempt latency and declared backoff on each
  retry. AFL diagnostic codes and the explicit mock error `non_retryable`
  stop after one attempt. Exhausted retries preserve the mock error.
  With `fail_fast: false`, an optional parallel arm yields `null` for an
  ordinary connector failure. Authority, signature, budget, and other
  simulator refusals retain their diagnostics with either fail-fast setting.
  When several parallel arms report errors, an ambiguous effect takes
  precedence over a budget refusal, which takes precedence over other
  terminal outcomes and invalid results. Those outcomes take precedence over
  ordinary connector failures and inherited optional expiry. The first
  recorded error wins when the outcomes have equal precedence.
  An error hook that reaches an optional arm's deadline cannot replace
  a higher-priority step error. Each registered cleanup runs in reverse
  registration order. The workflow result, each cleanup result, and the
  final limit check are compared in that order using the same precedence.
  A successful workflow reports the highest-priority error from cleanup
  or the final limit check, if either fails.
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
  uses the remaining grace up to its own timeout. Retries recompute the
  remaining grace, including inside subflows. Backoff stops at the arm deadline
  when it would otherwise run past it. Expiry before dispatch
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
`afl/sim-decision-proof@2` and a map of principals to detached signatures.
Each signature covers the normative RFC 8785 `afl/signed-decision@3` object.
This simulation-only signing context binds the compiled IR digest. Simulation derives `run_id` as
`run_` plus the SHA-256 hex of the canonical JSON object with `domain` set to
`afl/sim-run@1` and fields `pin_digest`, `scenario`, `case`, `started_by`,
`requested_by` (null when absent), `start_time`, `inputs`, and `seed`.
The frame key is `fk1:` followed by the case's decision selector. The nonce is
`n_` plus the SHA-256 hex of the canonical array of run ID, frame key,
compiled decision path and request boot milliseconds (decimal string).
The expiry is the request's virtual UTC milliseconds plus the decision timeout.
The prompt digest covers the canonical object with the evaluated `prompt` and
`payload_digest`, using null for absent fields. The signed authority includes
the digest of the sorted, unique excluded principals. The consumer's
`args_jcs` is the canonical JSON string of the typed argument map. A standalone
decision uses `@std/control@1.decide@1` with its typed `bindings` array.

For a signed `git.open_pr` or `git.merge` simulation, the operator must
capture the repository identity, full base ref, and exact base and head
commit IDs from a trusted repository before preparing the suite. For a
local fixture, resolve the base ref and the selected head in the known
checkout, and record those observations in the host admission file.
Use the machine-controlled admission file or include the following table
in the separately supplied owner anchor. The digest passed via
`--trust-anchor-digest` must come from the capture step over the original
anchor bytes.

```toml
[[simulation_repositories]]
schema = "afl/sim-repository-capture@1"
repo = "example/test-only"
base_ref = "refs/heads/main"
base_sha = "sha1:1111111111111111111111111111111111111111"
head_sha = "sha1:2222222222222222222222222222222222222222"
```

These values must match the mutation arguments before the simulator
processes the supplied Git objects. The
[repository capture schema](../../schemas/afl-sim-repository-capture-v1.json)
is independent of the suite's cumulative diff proof.

The simulator reads both suite versions. `af lang init` ships an
[`afl/sim-suite@2` suite](../../schemas/afl-sim-suite-v2.json) for the quickstart.
Repository proofs require an [`afl/sim-suite@2` suite](../../schemas/afl-sim-suite-v2.json).
Place the Git objects in the case's `cumulative_diff_proofs`
map, keyed by the SHA-256 digest of the canonical proof JSON. Each proof has schema
`afl/sim-cumulative-diff@2`, `repo`, `base_sha`, `head_sha`, and
`objects`. An object entry maps a Git object ID (`sha1:<hex>` or
`sha256:<hex>`) to its `kind` (`commit`, `tree`, or `blob`) and `data`
(unpadded base64url of the raw Git object payload). The receipt binds
the proof digest as `diff_digest`. The simulator verifies the object hashes
for the captured commits, their complete root trees, and referenced
blobs before comparing paths, modes and object IDs offline. A matching
protected path, including a deletion, requires the signed protected group.
Missing objects and unsupported tree entries such as submodules fail
closed. The v1 case still accepts the optional `bytestore_fixtures` field
for deferred Arrow fixture data.
