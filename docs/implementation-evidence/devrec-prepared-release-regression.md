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
