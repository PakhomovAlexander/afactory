# ADR-2026-12-10-diff-aware-local-task-gate: Skip Rust compilation and tests in local task gates for audited non-Rust diffs

**Status:** accepted (2026-12-10); partially supersedes
[ADR-0231](0231-run-python-performance-tests-after-the-real-build.md) and
[ADR-0236](0236-scope-class-builds-to-their-execution.md) for `--profile task`
diffs touching only audited non-Rust paths.

## Context

`scripts/verify-body.sh --profile task` executes a full workspace Rust build
(`test-build`, `class-build`), `fmt`, `lint`, and selected Rust test classes
even when a Task diff touches only documentation, changelog fragments, or
Markdown lint configuration. On non-Rust-only diffs, this adds 20-30 minutes
of Rust compilation and test execution that cannot be invalidated by the
changed files.

[ADR-0231](0231-run-python-performance-tests-after-the-real-build.md) and
[ADR-0236](0236-scope-class-builds-to-their-execution.md) require a genuine
Rust build receipt (`test-build` / `class-build`) before test suites run and
forbid fabricating a build receipt when compilation did not occur. In addition,
`crates/af-runtime/src/task/code.rs` runs checks in both host-local and
container-isolated modes (`CheckRunner::with_env` vs. `with_local_env`), so
host-only file paths cannot supply changed-file metadata inside containers.

## Decision

Amend [ADR-0231](0231-run-python-performance-tests-after-the-real-build.md) and
[ADR-0236](0236-scope-class-builds-to-their-execution.md) strictly for the
`--profile task` local gate when all paths changed between the Task's root
baseline Snapshot and candidate Snapshot are proven independent of Rust builds
and tests:

1. **Kernel-computed portable changed-file list (host and container parity).**
   `CodeTaskDomain` computes the sorted set of repository-relative paths
   changed between the CAS-verified root Snapshot manifest and candidate
   Snapshot manifest (`changed_paths_between`). When non-empty, free of
   control characters (`\n`, `\0`), and at most 32 KiB when newline-joined,
   it passes the list via `CheckRunner::with_env("AF_CHECK_CHANGED_FILES_LIST",
   ...)` so both host-local and container checks receive the exact same
   tamper-resistant value without adding container bind mounts. When omitted,
   empty, or above the size bound, the gate fails closed and runs the full Rust
   build and tests.
2. **Fail-closed non-Rust path allowlist.**
   `scripts/test-classes.py non-rust-only` accepts a diff only when every
   changed path is in an explicitly audited Rust-independent set:
   `changelog.d/*.md`, `docs/**/*.md` (excluding `docs/agents.md` and
   `docs/design/afl-v1/scenarios/**`), `.github/ISSUE_TEMPLATE/*.md`,
   `.github/PULL_REQUEST_TEMPLATE.md`, `.markdownlint.json`,
   `.markdownlint-cli2.jsonc`, and `.markdownlintignore`, AND a live scan of
   all `.rs` files under `crates/` confirms no Rust source or test references
   the path or its filename (`_referenced_by_rust`). All `scripts/`,
   `Cargo.toml`, `Cargo.lock`, `Makefile`, `.af/`, `crates/`, fixtures,
   schemas, and unrecognized or malformed paths fail closed to the full Rust
   gate.
3. **Retain all non-Rust gate obligations.**
   When `AF_TASK_GATE_SKIP_RUST=1` is active under `--profile task`,
   `task-gate-check` retains `base-check` (preflight, source-integrity,
   catalog/schema, changelog, and release checks) and every Rust-independent
   Python suite in the selected plan. Only Rust compilation (`test-build`,
   `class-build`), `fmt`, `lint`, Rust `nextest` runs, `container-probes`, and
   class-level Python suites that require a freshly compiled candidate
   `target/debug/af` binary (`test-backlog-check-triage.py`,
   `test-devrec-records.py`, `test-durability-report-collection-quorum.py`,
   `test-durability-report-collection.py`, `test-worker-development.py`) are
   omitted so cold targets never fail on a missing binary and warm targets
   never test an unverified binary. Standalone `make check`, `--profile fast`,
   `--profile full`, `--gate-config`, and `--test-plan` remain unchanged.
4. **Honest non-synthetic receipts.**
   Rather than emitting a fake `test-build` or `af.test-class-receipt/3`
   receipt, `scripts/verify-body.sh` closes the warm-check build phase with an
   explicit `rust-build-not-run` step record (`scripts/ci-step.py --stage build
   rust-build-not-run true`) and `scripts/test-classes.py` writes a dedicated
   `rust-skipped.json` (`af.test-class-rust-skipped/1`, `state: "NOT RUN"`)
   sidecar instead of `receipt.json`, recording `rust: {state: "NOT RUN",
   reason: "non-Rust-only diff", skipped_binary_scripts: [...]}` in both
   `report.json` and `rust-skipped.json`.

## Considered options

- **Always run Rust compilation and tests on `--profile task`:** rejected
  because docs-only and changelog-only Tasks spend 20-30 minutes compiling and
  running Rust suites that cannot be affected by the diff.
- **Pass a host-side temporary file via `with_local_env`:** rejected because
  container-mode checks receive only `portable_env` and cannot read host
  runtime paths.
- **Skip `base-check` or release checks on non-Rust diffs:** rejected because
  ADR-0231 explicitly retains lightweight preflight, source-integrity,
  catalog/schema, and release checks; only Rust compilation and Rust tests
  should be skipped.
- **Emit a synthetic `test-build` or `af.test-class-receipt/3`:** rejected
  because receipt consumers must never mistake a skipped Rust build or skipped
  Rust suite for a passing compilation or test run.

## Consequences

- Audited non-Rust-only `--profile task` runs complete in seconds while
  preserving `base-check`, Python suites, and sibling mandatory checks such as
  `markdownlint`.
- Any diff touching Rust sources, build/harness files, scripts, `.af/` policy,
  or any doc referenced by a `.rs` file fails closed and executes the full
  ADR-0231/ADR-0236 Rust build and test gate.
- Host-mode and container-mode checks receive identical changed-file metadata
  via `AF_CHECK_CHANGED_FILES_LIST`.
