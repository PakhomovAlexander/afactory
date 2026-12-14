# AFL disjoint winning-baseline regression evidence

The paired selection covers `reducer::bench::tests::rootless_winner_*` in `afl-engine`.
Both runs used Rust 1.88.0 and cargo-nextest 0.9.132 from the repository root.

```sh
cargo nextest run --workspace --lib --locked --profile ci -E 'binary_id(=afl-engine) & test(/^reducer::bench::tests::rootless_winner_/)'
```

The before run used Task Snapshot
`sha256:91f153deedcb65eec65187c9c97bea8a9d65f9533bfe191827361c579d6ef618` with only the signed
regression fixture and its tests added. The evaluator identifies the base as `ce8822066206`.
The sandbox has no Git metadata to verify that commit independently. The captured
`bench.rs` SHA-256 was `24344df7d563642b601de8dd49f55fb2d36ffe2bb169b54f020ecde760f6d29a`.
A byte comparison confirmed that the production reducer was unchanged in the before run.
The after run used this candidate's reducer and the identical fixture.
[Evaluator record](https://github.com/PakhomovAlexander/afactory/issues/1372#issuecomment-7694098792)

| Run | Selected | Passed | Failed | Skipped | Ignored in selection | Exit | Nextest time | Command wall time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixture only | 11 | 9 | 2 | 61 | 0 | 100 | 0.072 s | 0.341 s |
| With reducer fix | 11 | 11 | 0 | 61 | 0 | 0 | 0.075 s | 2.660 s |

Both `rootless_winner_ignores_disjoint_producers_on_prior_winner_first_order` and
`rootless_winner_ignores_disjoint_producers_on_prior_winner_reverse_order` passed the assertion
that B's lookup returns `ambiguous attested benchmark trial`. They then failed at A's lookup
with the same error. Both passed after the fix, with A's lookup returning no winner and B's
lookup still refusing the ambiguous producers.

The `rootless_winner_refuses_unproven_prior_winner` control checked a missing receipt, a future
receipt, a cycle, a wrong baseline report and duplicate receipts. Both runs retained refusal
for relevant producers, a missing producer root and a signed wrong base in both orders.
The focused initial-baseline, unique-producer and equal-digest controls passed in both runs.

The focused commands ran with Cargo offline, three build jobs, and debug info disabled
for the dev and test profiles. Command wall time includes any build or lock wait.

A broader selection checked the entire benchmark module before and after.

```sh
cargo nextest run --workspace --lib --locked --profile ci -E 'binary_id(=afl-engine) & test(/^reducer::bench::tests::/)'
```

| Run | Selected | Passed | Failed | Skipped | Ignored in selection | Exit | Nextest time | Command wall time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixture only | 30 | 12 | 18 | 42 | 0 | 100 | 0.287 s | 143.662 s |
| With reducer fix | 30 | 14 | 16 | 42 | 0 | 100 | 0.214 s | 0.492 s |

The same 16 tests failed at Store creation with `NotPrivate` in both runs, including the
Store-backed equal-digest workflow cases. The sandbox's filesystem root reports UID 65534
while the tests run as UID 1000. Store path admission requires ancestors owned by UID 0
or the effective UID. The 11-test selection includes the shared-digest controls that run
without a Store. An initial fixture-only run with the default build targets reported the same
30 selected, 12 passed, 18 failed, 42 skipped and 0 ignored in the selection, with exit 100,
0.302 s in Nextest and 382.947 s command wall time.

```sh
cargo nextest run --workspace --locked --profile ci -E 'binary_id(afl-engine) & test(/^reducer::bench::tests::/)'
```

## 4B27 current winning baseline regression

Task `afl-v016-4b-codex-repair-27` returned `changes_requested` at
`e370d4f62539879261614fab6b53c4c8d83db8ba`. The kernel check, Markdown check and both reviewers
passed. The evaluator rejected the current-winner proof, and both signed probes reproduced its
finding. That verdict stands. The fixture-only run below used the captured source Snapshot
`sha256:680180458d1a6d81d48e716e92fd7142e330aba2779292efa4d13f58b25b65ca`.
The sandbox lacks Git metadata, and GitHub could not resolve the full commit SHA. The initial
`bench.rs` SHA-256 was `4c2fe0a2a992046b8b3bd16ee4d2e49e9e7e0c030a5e09ff05d9b218c148b124`.
A byte comparison confirmed the production reducer was identical in the fixture-only run.
The paired run with the fix used identical test code.
[4B27 evaluator record](https://github.com/PakhomovAlexander/afactory/issues/1372#issuecomment-7696620283)

Both runs used Rust 1.88.0 and cargo-nextest 0.9.132. They ran from the repository root with
an offline Cargo registry, three build jobs and debug info disabled for the dev and test profiles.

```sh
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=3 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
cargo fmt --all
cargo nextest run --workspace --lib --locked --profile ci -E 'binary_id(=afl-engine) & test(/^reducer::bench::tests::rootless_winner_/)'
cargo fmt --all -- --check
```

| Run | Selected | Passed | Failed | Filtered tests | Ignored in selection | Skipped tests | Skipped binaries | Exit | Nextest time | Command wall time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixture only | 16 | 11 | 5 | 61 | 0 | 61 | 29 | 100 | 0.171 s | 2.723 s |
| With reducer fix | 16 | 16 | 0 | 61 | 0 | 61 | 29 | 0 | 0.152 s | 2.669 s |

The 61 tests outside the filter in the selected binary are the 61 tests Nextest reported as
skipped. Nextest skipped another 29 binaries at the binary filter. Command wall time includes
building and listing. The selection exercises the signed reducer harness without a Store.

Both new producer-order cases first confirmed that suite B selected the accepted epoch-1 trial
with score 70. They then confirmed that `resolve_recorded_baseline` refused both signed epoch-2
trials with `benchmark baseline_report is superseded by a newer winning trial`. The two trials
retained the epoch-0 evaluation report and its source commit as their baseline.

The test names below share the prefix `reducer::bench::tests::rootless_winner_`.

| Test suffix | Failing assertion on fixture-only run |
| --- | --- |
| `refuses_superseded_prior_winner_first_order` | Suite A must return `ambiguous attested benchmark trial` when both trials used B's superseded winner (`reverse=false`). |
| `refuses_superseded_prior_winner_reverse_order` | Suite A must return the same ambiguity after swapping the two signed producers (`reverse=true`). |
| `refuses_stale_initial_base_in_prior_winner_chain` | Suite A must return the ambiguity when the prior trial used the initial base after B had a winner. |
| `refuses_stale_intermediate_base_in_prior_winner_chain` | Suite A must return the ambiguity when the intermediate trial used a winner that B had already superseded. |
| `accepts_current_chain_with_later_winner_and_unrelated_scope` | Suite A's lookup returned `Invalid("ambiguous attested benchmark trial")` where the test expected `Ok(None)`. |

All five assertions passed with the fix. The following controls passed in both runs.

- `ignores_disjoint_producers_on_prior_winner_first_order`
- `ignores_disjoint_producers_on_prior_winner_reverse_order`
- `ignores_two_valid_disjoint_producers_first_order`
- `ignores_two_valid_disjoint_producers_reverse_order`
- `refuses_pair_with_missing_producer_root_in_both_orders`
- `refuses_relevant_producers_first_order`
- `refuses_relevant_producers_reverse_order`
- `refuses_signed_producer_with_wrong_base_in_both_orders`
- `refuses_unique_trial_with_missing_root_and_shared_report`
- `refuses_unproven_prior_winner`
- `uses_its_trial_root_before_tracing_shared_report`

Workspace Clippy passed with exit 0 in 117.411 s of command wall time. The changelog
script ran 13 tests with 13 passed, 0 failed, 0 skipped and exit 0 in 1.117 s of command
wall time. The changelog note check exited 0.

```sh
cargo clippy --workspace --all-targets -- -D warnings
python3 -I scripts/test-changelog-notes.py
python3 -I scripts/changelog-notes.py --check
npx --yes markdownlint-cli2@0.22.1 docs/design/afl-v1/STAGE-4B-BASELINE-REGRESSION-EVIDENCE.md docs/design/afl-v1/LANGUAGE-SPEC.md changelog.d/afl-benchmark-superseded-baselines.md
```

## Later matching producer regression

Both runs used source Snapshot
`sha256:13a0779700d459b06736d97e8588ce9e67dcd8ded87129ca12d0637d488d1e97`.
The fixture-only run left the production reducer byte-identical to the supplied Snapshot.
The original `bench.rs` SHA-256 was `c28874cb5f21a1ba758b7cb74e488b432b8e938843497197030f5752faf189af`.
The fixed run used identical tests. These results extend the historical evidence above.

Commands ran from the repository root with Rust 1.88.0 and cargo-nextest 0.9.132.

```sh
export PATH="/home/lab/.cargo/bin:/home/lab/.local/bin:$PATH" RUSTUP_HOME=/home/lab/.rustup CARGO_HOME=/home/lab/.cargo
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=3 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
time cargo nextest run -p afl-engine --lib --locked --profile ci -E 'test(/^reducer::bench::tests::rootless_winner_/)'
time cargo fmt --all -- --check
time python3 -I scripts/changelog-notes.py --check
```

| Run | Selected | Passed | Failed | Filtered out | Ignored in selection | Skipped tests | Exit | Nextest time | Command wall time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixture only | 19 | 17 | 2 | 61 | 0 | 61 | 100 | 0.182 s | 63.607 s |
| With reducer fix | 19 | 19 | 0 | 61 | 0 | 61 | 0 | 0.256 s | 2.804 s |

Nextest considered one binary and reported the 61 tests outside the filter as skipped.
The selected tests use the signed reducer harness without a Store. Command wall time includes
building and listing. The formatting check exited 0 in 5.887 s. The changelog note check
exited 0 in 0.051 s.

The cached Markdown linter version 0.22.1 checked three files with zero errors, exit 0 and
0.234 s of command wall time.

```sh
time node /home/lab/.npm/_npx/38d773fe1452947e/node_modules/markdownlint-cli2/markdownlint-cli2-bin.mjs docs/design/afl-v1/STAGE-4B-BASELINE-REGRESSION-EVIDENCE.md docs/design/afl-v1/LANGUAGE-SPEC.md changelog.d/afl-benchmark-later-matching-trials.md
```

The two failures below reached the same assertion at `bench.rs:6163` in the fixture-only file.
Both had already confirmed that suite B returned `ambiguous attested benchmark trial`.
Suite A was expected to return `Ok(None)`. It returned
`Invalid("ambiguous attested benchmark trial")`, triggering
`a later matching trial cannot obscure a disjoint delta` in each producer order.

All test names share the prefix `reducer::bench::tests::rootless_winner_`.

| Test suffix | Fixture only | With fix |
| --- | --- | --- |
| `ignores_later_matching_trial_first_order` | Fail | Pass |
| `ignores_later_matching_trial_reverse_order` | Fail | Pass |
| `accepts_current_chain_with_later_winner_and_unrelated_scope` | Pass | Pass |
| `ignores_disjoint_producers_on_prior_winner_first_order` | Pass | Pass |
| `ignores_disjoint_producers_on_prior_winner_reverse_order` | Pass | Pass |
| `ignores_two_valid_disjoint_producers_first_order` | Pass | Pass |
| `ignores_two_valid_disjoint_producers_reverse_order` | Pass | Pass |
| `refuses_missing_or_unordered_producers` | Pass | Pass |
| `refuses_pair_with_missing_producer_root_in_both_orders` | Pass | Pass |
| `refuses_relevant_producers_first_order` | Pass | Pass |
| `refuses_relevant_producers_reverse_order` | Pass | Pass |
| `refuses_signed_producer_with_wrong_base_in_both_orders` | Pass | Pass |
| `refuses_stale_initial_base_in_prior_winner_chain` | Pass | Pass |
| `refuses_stale_intermediate_base_in_prior_winner_chain` | Pass | Pass |
| `refuses_superseded_prior_winner_first_order` | Pass | Pass |
| `refuses_superseded_prior_winner_reverse_order` | Pass | Pass |
| `refuses_unique_trial_with_missing_root_and_shared_report` | Pass | Pass |
| `refuses_unproven_prior_winner` | Pass | Pass |
| `uses_its_trial_root_before_tracing_shared_report` | Pass | Pass |

## 4B28 later repeat of the accepted ancestor

AF returned `changes_requested` at `dbe31c08b189` after the kernel, Markdown and targeted
verification checks passed. The evaluator reproduced the blocker one link earlier in the
baseline chain. That verdict stands. [4B28 evaluator record](https://github.com/PakhomovAlexander/afactory/issues/1372#issuecomment-7699854388)

The fixture-only run used Task Snapshot
`sha256:11bd6a0a93e852118e81c40f19bf5d85643ce8227408217684298f3de7ea2fe6`.
The sandbox lacks Git metadata and GitHub did not resolve the evaluator's commit ref.
The initial `bench.rs` SHA-256 was `e671bbc81c0353fac2bfe827cb0ea3c46c12a1e971c36966dd76d8f5525129b2`.
A byte comparison confirmed the fixture-only run kept the supplied production reducer intact
and the fixed run used identical test code.

The two new tests extend `prior_winner_pair_fixture` with a signed `fk1:search@2/trial_b`
that has a distinct commit and repeats the epoch-0 winner's report, score, suite root,
harness and worker bindings. The second test reverses all four measurements. Both confirmed
that suite B refused the lookup as `ambiguous attested benchmark trial`. Both then failed at
suite A's `Ok(None)` assertion in the fixture-only run because A returned the same ambiguity.
After the fix, A returned `Ok(None)` and B still refused ambiguity in both
`rootless_winner_ignores_later_matching_ancestor_first_order` and
`rootless_winner_ignores_later_matching_ancestor_reverse_order`. The two original outer-pair
repeat tests passed in both runs. The same filter also covers the existing initial and
intermediate stale-base, supersession, missing and unordered producer, cyclic ancestry,
same-suite ambiguity and wrong signed base controls.

The paired commands ran from the repository root with Rust 1.88.0 and cargo-nextest 0.9.132.

```sh
export PATH="/home/lab/.cargo/bin:/home/lab/.local/bin:$PATH" RUSTUP_HOME=/home/lab/.rustup CARGO_HOME=/home/lab/.cargo
export CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=3 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
time cargo nextest run --workspace --lib --locked --profile ci -E 'binary_id(=afl-engine) & test(/^reducer::bench::tests::rootless_winner_/)'
```

| Run | Selected | Passed | Failed | Ignored in selection | Skipped tests | Skipped binaries | Exit | Nextest time | Command wall time |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Fixture only | 21 | 19 | 2 | 0 | 61 | 29 | 100 | 0.243 s | 224.670 s |
| With reducer fix | 21 | 21 | 0 | 0 | 61 | 29 | 0 | 0.200 s | 2.836 s |

All selected tests ran. The 61 skipped tests were outside the filter in the selected binary.
Command wall time includes compilation and test listing.

```sh
time cargo fmt --all
time cargo fmt --all -- --check
time cargo clippy --workspace --all-targets -- -D warnings
time python3 -I scripts/test-changelog-notes.py
time python3 -I scripts/changelog-notes.py --check
time npx --yes markdownlint-cli2@0.22.1 docs/design/afl-v1/STAGE-4B-BASELINE-REGRESSION-EVIDENCE.md docs/design/afl-v1/LANGUAGE-SPEC.md changelog.d/afl-benchmark-later-matching-trials.md
```

Formatting and its check exited 0 in 5.983 s and 5.653 s wall time respectively. Workspace
Clippy exited 0 in 122.977 s. The changelog script ran 13 tests with 13 passes, zero failures,
zero ignored or skipped, and exit 0 in 0.569 s wall time. The changelog note check exited 0
in 0.052 s. Markdown lint checked three files with zero errors and exit 0 in 0.603 s wall
time using an offline copy of the npm cache. The regressions inherit the existing functional
classification for `afl-engine`.
