# Kimi labeled directive verification

The fake CLI fixture exercises complete and partial source scans with ordinary Requirements and
with the captured and bundled Kimi package instructions. The cases include
`Carefully update file register.`, `Amend docs/index.md and update file roster.`, and
`Update file register and edit docs/index.md.` They also check a modifier on the second
directive, verb-named operands, terminal punctuation, supported purposes and direct record
instructions. Successful calls check the digest and text of each requested preimage, the
on-disk edits and the assigned change note for package calls. Refusal cases check that the
CLI stays unstarted and the on-disk source stays intact.

## Linux checks

- `cargo fmt --all` exited 0.
- `cargo clippy --workspace --all-targets -- -D warnings` exited 0.
- `python3 -I scripts/changelog-notes.py --check` exited 0.
- `python3 -I scripts/test-changelog-notes.py` exited 0 with 13 tests passed.
- The filtered nextest run exited 0. The Kimi binary started 51 tests and passed all 51,
  including both 5,050-file fixtures. The live-provider test was skipped.

```sh
cargo nextest run --workspace --locked --profile ci -E 'binary_id(af-runner-kimi-cli)'
```

```text
    Starting 51 tests across 1 binary (1 test and 69 binaries skipped)
        PASS [   0.824s] (18/51) af-runner-kimi-cli edits::adapter_tests::captured_kimi_request_applies_existing_edit_and_bound_note_in_one_reply
        PASS [   0.006s] (24/51) af-runner-kimi-cli edits::projection::tests::modified_and_mixed_directives_admit_exactly_the_requested_paths
        PASS [   0.567s] (27/51) af-runner-kimi-cli edits::adapter_tests::labeled_directives_project_the_same_preimages_in_both_scan_modes
        PASS [   0.483s] (29/51) af-runner-kimi-cli edits::adapter_tests::report_help_calibration_on_5050_files_changes_one_line_with_an_offline_reply
     Summary [   3.728s] 51 tests run: 51 passed, 1 skipped
```

Markdownlint ran from the local npm cache and exited 0 with zero errors.

```sh
npx --yes markdownlint-cli2@0.22.1 docs/providers.md \
  docs/design/kimi-labeled-directive-verification.md changelog.d/kimi-labeled-document-clauses.md
```
