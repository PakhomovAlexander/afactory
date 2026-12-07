# Kimi labeled directive verification

The fake CLI fixture exercises complete and partial source scans with ordinary Requirements and
with the captured and bundled Kimi package instructions. It checks verb-named operands,
coordinated labeled clauses, terminal punctuation, supported purposes and direct record
instructions. Successful calls check the digest and text of each requested preimage, the
on-disk edits and the assigned change note for package calls. Refusal cases check that the
CLI stays unstarted and the on-disk source stays intact.

## Linux checks

- `cargo fmt --all` exited 0.
- `cargo clippy --workspace --all-targets -- -D warnings` exited 0 and printed
  `Finished dev profile` (unoptimized with debug information).
- `python3 -I scripts/changelog-notes.py --check` exited 0.
- The filtered nextest run exited 0. The Kimi binary started 50 tests and passed all 50.
  The live-provider test was skipped.

```sh
cargo nextest run --workspace --locked --profile ci -E 'binary_id(af-runner-kimi-cli)'
```

```text
PASS af-runner-kimi-cli edits::projection::tests::labeled_operands_share_classification_and_admission_grammar
PASS af-runner-kimi-cli edits::adapter_tests::labeled_directives_project_the_same_preimages_in_both_scan_modes
Summary 50 tests run: 50 passed, 1 skipped
```

Markdownlint exited 1 before linting. npm reported `EAI_AGAIN` resolving `registry.npmjs.org`.

```sh
npx --yes markdownlint-cli2@0.22.1 docs/providers.md \
  docs/design/kimi-labeled-directive-verification.md changelog.d/kimi-labeled-document-clauses.md
```
