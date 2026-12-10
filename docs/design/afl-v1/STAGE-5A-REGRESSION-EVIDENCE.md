# Stage 5A ordered regression evidence

These receipts cover the three original regressions from the Stage 5A functional gate on
`2905dd235f2f`. The Stage 5A monitor requirements are in the
[implementation plan](IMPLEMENTATION-PLAN.md) and [language specification](LANGUAGE-SPEC.md#72-ntp-slew-retention-drift-err_remote--quiet-poll-durability).

## Candidate and verifier record

| Identity | Value |
| --- | --- |
| Reviewed Task | `afl-v016-5a-codex-repair-02` (5A-02) |
| Reviewed commit | `8a6294811acd373b2213e1ea03dfcbcc8361283e` |
| Git tree | `6d9221097c9be805a19656442c63a5ad90f91306` |
| Sealed 5A-02 output Snapshot | `sha256:aa472ddb1c3a8e4cb772cd406129f9574cb43eeb47e78ed2abb58cdba9bb8df3` |
| Evidence repair input Snapshot | `sha256:78095d9998df888a5b9e0155d780b3d568e4887fd8b419e75f6733a9cab29cba` |
| Private verifier record | `5a-aa472ddb1c3a/progress.json` |
| Lead verification | `task-609`, exec `20261212T053346-8e95a9` |

The lead verified all 5,350 files from the sealed output against the Git tree and confirmed an
empty worktree status. The evidence repair's input also matched all 5,350 files in that tree by
content and Git executable bit. This repair adds this record and its changelog note. The
implementation, schemas, original tests, fixtures and gate configuration retain the tested bytes.

5A-02 passed its kernel gate, Markdown check, bugs review and correctness review. Its evaluator
returned inconclusive because the ordered execution proof was missing. The private verifier
collected the receipts below in a separate verification after 5A-02. They precede the fresh AF
kernel gate for this evidence repair. The fresh gate, independent reviews and evaluator have their
own receipts.

## Ordered single-test runs

Times are UTC Unix seconds as recorded in `progress.json`. The duration and test counts come from
each original log's `test result` line. Each row represents a separate command, in execution order,
with zero ignored and zero measured tests.

| Order | Exact logged test name | Start | End | Exit | Passed | Failed | Filtered out | Duration | Log SHA-256 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 1 | `lang::lifecycle::tests::effects::execution_reader_refuses_a_schema_invalid_content_addressed_declaration` | `1796974750` | `1796974750` | 0 | 1 | 0 | 914 | 0.32 s | `d9feba45ca856d9140e8948818710837b94a8dc6610a4e94e934ba00eeaccf6a` |
| 2 | `lang::lifecycle::tests::effects::signed_cli_dispatches_and_resumes_checked_local_effects` | `1796974750` | `1796974751` | 0 | 1 | 0 | 914 | 0.76 s | `466fb7e9dd936a663e17227970c866efd0bc4c5470bd0963dcfef986484b701f` |
| 3 | `lang::lifecycle::tests::effects::local_git_cases::signed_frozen_issue_reaches_development_only_for_trusted_author_and_editor` | `1796974751` | `1796974752` | 0 | 1 | 0 | 914 | 0.87 s | `5cb368b10bed1fed5ddfe9e795c920485b1f1efcfc5ad3df5014be7e8c638f47` |

To check the receipts in the private verifier directory, match each test's final component to the
corresponding `steps[].name` in `progress.json` and append `.log` for the filename. Compare each
log's `test` and `test result` lines with the table and run `sha256sum` on the original log bytes.
The three entries are consecutive and immediately followed by `kernel` in `steps`.

## Separate private verifier gate outcome

The private verifier's kernel gate started at `1796974752`, ended at `1796975768` and failed with
exit 2. Its `kernel.log` SHA-256 is
`1137f3a5a361df7fa3b216c99679f7f33d6bb7d9504913901a5e86d947e52535`.
The unrelated `af::it` test `tui::a_command_line_hands_the_terminal_to_af_task_show_and_enter_returns`
failed in the UI class and again in isolation. Its ASCII screen dropped the storage-sweep `→`
present in the expected output. The three individual regression passes above preceded this failed
gate.
