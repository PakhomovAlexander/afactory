# DevRec prepared release regression results

On 2026-12-03, the harness regression passed from the adoption checkout and from a
disposable prepared successor (`0.15.4-rc.1`, `integration = null`). Both runs used the
pinned DevRec CLI and the real harness commands selected by Make.

```sh
python3 -I scripts/test-release-contract.py -v \
  HarnessRecords.test_independent_harness_records_and_release_preflight
```

Each run compared the complete staged projections and tree IDs from two merge orders.
Sealed development preflight accepted the combined records, preserved the reviewed
bytes, and rejected missing or modified artifacts. Exact sealed checks rejected absent
release authority and the wrong commit in a real external Git store. With the correct
prepared commit selected, validation rejected a stale protected projection.
The complete `scripts/test-release-contract.py` run from the adoption checkout passed
all 24 tests. The named run from the prepared successor passed its single test.

The successor fixture committed a captured copy of the candidate and bumped its
workspace version. It ran `scripts/release-contract.py --prepare` and
`scripts/performance/cli.py harness-digest --prepare-release` against the captured
commit twice. The retry produced identical bytes. After committing the prepared
metadata, `scripts/release-contract.py --verify-bound` and exact harness preflight
both passed before the named regression ran from that checkout.

The six `ConcurrentRecords` tests in `scripts/test-devrec-records.py` passed, including
the compatibility and inspection conflict fixtures, independent assignments and
contract-family revisions, and combined-tree policy fingerprints. All eight tests in
`scripts/test-contract-inventory.py` passed, including reference and fragment checks.
The `PublicCli.test_help_tracks_revised_shipped_schemas_in_rebuilt_af` regression passed
after an offline rebuild. `af schema show` returned the exact bytes of the three
revised schemas, and the affected text and JSON help used their revised IDs.

The filtered workspace run under Nextest's `ci` profile passed eight tests.

| Binary | Passed coverage |
| --- | --- |
| `af-runtime::perf_probe` | The real `af task show` history oracle over the 10,000-event seed. All six real waiter fixtures passed their running-state, timeout and resource-usage oracles. |
| `af-process::rusage` | The workspace child-reap guard. |
| `af-contracts::schema_parity` | Published schema references resolve within the current inventory. |
| `af::bin/af` | All four shipped-schema checks, including help and registry parity and unsupported-ID diagnostics. |

## PR #1315 child-reap guard repair

Hosted perf job 144456154818 reported two thread barrier waits in the opt-in roadmap
fixture. Both calls now use `Barrier::wait(&barrier)`, preserving the three participants
and the assertion that exactly one concurrent revision succeeds.

The Worker ran the two selected tests with the pinned Rust toolchain:

```bash
other_packages=$(cargo metadata --locked --no-deps --format-version 1 |
  jq -r '.packages[].name | select(. != "af-process" and . != "af-scenario")')
excludes=()
while IFS= read -r package; do
  excludes+=(--exclude "$package")
done <<< "$other_packages"
guard='binary_id(=af-process::rusage) & test(=every_child_reap_outside_af_process_is_locked)'
roadmap='package(=af-scenario) & kind(=lib) & test(=roadmap::tests::roadmap_restart_immutable_history_and_concurrent_revision_conflict)'
cargo nextest run --workspace --locked --profile ci --features af-scenario/scenario-tests \
  --lib --test rusage "${excludes[@]}" -E "($guard) | ($roadmap)"
```

Nextest ran 2 tests. The child-reap guard passed. The roadmap regression compiled and
started, then failed at `Store::isolated` with `Scenario state must be outside a Git checkout`.
The sandbox mounts an empty, read-only `.git` at both writable roots, including `/tmp`.
The roadmap test needs a scratch directory outside any directory with that marker.

The three release cases previously reported for R5 by worker `r-609` on tree
`2c2c605f741f855b1e9dc1c4f0bddf8baa2746c0` were rerun locally with the R6 source repair:

```sh
python3 -I -B scripts/test-release-contract.py -v \
  HostedReleaseDependencies.test_release_workflow_packages_with_the_admitted_runner \
  HarnessRecords.test_preflight_evidence_driver_compares_all_required_features \
  HarnessRecords.test_independent_harness_records_and_release_preflight
```

All 3 passed (`Ran 3 tests in 162.951s`, `OK`). The local Git fixture cloned the release
tag at depths one and two, the prepared branch at depth two, and the integrated branch
twice at depth two. Each of the five clones exited zero.

`python3 -I -B scripts/performance/cli.py harness-digest --check` reproduced the staged
digest `sha256:ffd3ef0b5b8cffb4d602b1752aa54f2d117797c3fdc821bf50c0ad1fb198adc4`.
The pinned DevRec CLI admitted all 839 records.
