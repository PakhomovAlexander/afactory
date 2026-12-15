# Stage 7C restart CLI regression evidence

The native AF report for `afl-v016-7c-codex-repair-02` records passing kernel and Markdown
gates and no bugs or correctness findings on the repaired snapshot
`sha256:6b24c4ff713292a150634fe4ca40b08e3e4f28bf8017c833e8cf2e515216c4a8`.
The evaluator marked acceptance inconclusive because it could not inspect the pre-edit
command outputs or an isolated pass of the original UI test.

| Native acceptance record | SHA-256 |
| --- | --- |
| Parent AF Task report | `6cc985965ecaadf93f29ebb9989c98cd91b5a2a7d4870304bf9e520268fd8cc9` |
| Parent AF Task findings | `a2eba4dac63d786876dcf6a66508ca42624d88d6a063e3bdf05fccdef7e3ebb7` |

## Before the UI test repair

The Task requirements cite the Stage 7C gate record for `afl-v016-7c-runtime-01`, with 396 of
397 UI tests passing. The isolated failure in
`lang_cli::offline_help_explain_and_deferred_commands_follow_closed_contracts` expected
exit 1 and observed exit 3. The original assertion printed only stderr on failure.

| Recorded identity | Value |
| --- | --- |
| Sealed source commit | `1cb0f3a6272d1d14a1e0b8ede7f7de9dd293081a` |
| Sealed source tree | `48aefb90b09c95f8dc84fe6492edb3d753b05bda` |
| Predecessor snapshot | `sha256:4af685658733c72438fd699b919f694153ca7b54cfa4ca3ace86c98248439b9b` |
| Archived gate log SHA-256 | `b960e3c5bbb6a5fec64f12f1540b230950618d745c6cfad0103262dcd92b881a` |
| Captured executable SHA-256 | `0b6a66f0df85341a867dca36b988c6dd145227bd419e05bbb5773e49015f4c3f` |
| Six-invocation capture SHA-256 | `9b935cdf48c85769552ed0cf64241d1159ceeb547b30c2c6d39d16efe64fead7` |

The following stdout was retained by the parent implementer before editing the UI test.
Each command produced zero bytes on stderr. The offline working directory was empty after
all six invocations.

### `af lang validate --fit missing.afl --json`

Exit `1`.

```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0901",
      "severity": "error",
      "message": "--fit is deferred to Stage 4",
      "primary_span": {
        "file": "missing.afl",
        "line": 1,
        "col": 1,
        "byte_start": 0,
        "byte_end": 0
      },
      "fixes": []
    }
  ]
}
```

### `af lang validate missing.afl --bundle-only --json`

Exit `1`.

```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0901",
      "severity": "error",
      "message": "--bundle-only is deferred to Stage 5",
      "primary_span": {
        "file": "missing.afl",
        "line": 1,
        "col": 1,
        "byte_start": 0,
        "byte_end": 0
      },
      "fixes": []
    }
  ]
}
```

### `af lang validate --write missing.afl --json`

Exit `1`.

```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0901",
      "severity": "error",
      "message": "--write is deferred to Stage 5",
      "primary_span": {
        "file": "missing.afl",
        "line": 1,
        "col": 1,
        "byte_start": 0,
        "byte_end": 0
      },
      "fixes": []
    }
  ]
}
```

### `af lang compile --opt=default missing.afl --json`

Exit `1`.

```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0901",
      "severity": "error",
      "message": "optimizing IR is deferred to Stage 6",
      "primary_span": {
        "file": "missing.afl",
        "line": 1,
        "col": 1,
        "byte_start": 0,
        "byte_end": 0
      },
      "fixes": []
    }
  ]
}
```

### `af lang pkg export missing --json`

Exit `1`.

```json
{
  "schema": "afl/diagnostics@1",
  "source_digest": "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
  "error_count": 1,
  "warning_count": 0,
  "diagnostics": [
    {
      "code": "E0901",
      "severity": "error",
      "message": "pkg export is deferred to Stage 5",
      "primary_span": {
        "file": "missing",
        "line": 1,
        "col": 1,
        "byte_start": 0,
        "byte_end": 0
      },
      "fixes": []
    }
  ]
}
```

### `af lang restart run --pin new --from step --json`

Exit `3`.

```json
{"schema":"af/error@2","command":"af lang restart","error":"run: No such file or directory (os error 2)","exit_code":3}
```

The five deferred invocations returned `afl/diagnostics@1` with `E0901`. Restart returned
the active `af/error@2` missing-source refusal. The repaired tests exercise these contracts
separately. The restart test also checks the refusal against an existing empty Store and
compares its bytes before and after the invocation.

## Isolated pass after the UI test repair

The parent implementer selected only the original test on the repaired candidate. To repeat
that selection, run the following command.

```sh
cargo nextest run --workspace --locked --profile ci -E \
  'binary_id(af::it) & test(=lang_cli::offline_help_explain_and_deferred_commands_follow_closed_contracts)'
```

The retained isolated nextest output records the selected test and result.

```text
 Nextest run ID 22fae24b-52a0-4e57-9734-8c23bc7c3442 with nextest profile: ci
    Starting 1 test across 1 binary (1289 tests and 82 binaries skipped)
        PASS [   0.885s] (1/1) af::it lang_cli::offline_help_explain_and_deferred_commands_follow_closed_contracts
────────────
     Summary [   0.887s] 1 test run: 1 passed, 1289 skipped
```

## Stage 7C restart and accounting repair

The requirements identify the reviewed candidate as commit
`204b9b2fc536345c0e89c450bb027cbd5086c77d`, tree
`7115cd89915b4f29908ac73bd2831d62601887ab`. They report that
`afl-v016-7c-codex-repair-02-full-e93ac0939725-r2` passed the kernel and Markdown
gates and returned `changes_requested` with two Bugs majors and two Correctness
majors. This section records the implementation checks for the repair. The complete
review and evaluator verdict belong to the supervising Task.

The Worker checkout has an empty `.git` directory. Its `.af/rules.md` digest is
`3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`, which
differs from the captured digest in the request. The Worker used the supplied tree.
The private backlog command exited 1 because it could not register the read-only
state home.

The first compiled selection ran 92 tests and exited 100 with 15 passes, 77
failures and 2197 skipped. The failures included `StorageFull` while copying the
provider fixture binary and Store admission failures under the shared `/tmp`.
The focused rerun uses private scratch on the checkout volume and selects
the AFL engine, lifecycle restart tests and the original CLI regression.

```sh
install -d -m 700 stage7c-scratch
export TMPDIR="$PWD/stage7c-scratch" AF_CHECK_SCRATCH="$PWD/stage7c-scratch"
filter='package(afl-engine) | (package(af) & test(/^(lang::lifecycle::tests::.*restart|lang_cli::(restart|offline_help_explain_and_deferred_commands_follow_closed_contracts))/))'
cargo nextest run --workspace --locked --profile ci -E "$filter"
```

The first run of this command selected 86 tests across eight binaries and exited 100.

```text
Nextest run ID 10d9f96d-6f85-434c-ac78-2a8d480afae1 with nextest profile: ci
Summary [   0.965s] 86 tests run: 11 passed, 75 failed, 2203 skipped
```

The original deferred-command test passed. In this sandbox `stat -c %u /`
returned 65534 and the test process ran as UID 1000. Store admission rejects an
ancestor owned by neither UID 0 nor the effective user, so the Store-backed
restart and engine cases did not reach their assertions. The provider fixture
failed earlier when the sandbox refused its Unix socket bind with `EPERM`.

The blocked regressions exercise the following behavior through product entry points.

| Regression | Assertions |
| --- | --- |
| CLI unlaunched reservation | Exit 99 after reserve, pending and reconciling. Reject stale ownership and exit 3 with a durable abort. Resume the original run twice without a second entitlement. |
| CLI completed provider result | Exit 99 in reconciling. Restore the exact checkpoint from the durable result, repeat the restart with exit 0, and replay the target without another provider request. |
| CLI launched effect | Keep unknown outcomes fenced with exit 3, then reconcile the original receipt and return the same committed target on retry. |
| CLI and public cutover APIs | Refuse an excluded completed frame or a missing prefix checkpoint without creating a target. |
| Store operation admission | Reopen A → B → C with settled usage and a retained reservation. Refuse cost and token overages separately and accept the exact remainder. |

`cargo clippy --workspace --all-targets -- -D warnings` and
`python3 -I scripts/changelog-notes.py --check` exited 0. The output of
`cargo tree --locked -i af-telemetry` contained no AFL engine or connector
dependency. The local query smoke check against SQLite returned usage
`(11, 17)` and both unique completed frames for a synthetic A → B → C
lineage with an aborted target excluded.
