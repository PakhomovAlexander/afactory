# ADR-2026-12-13-order-local-task-verification: Check local Task configuration before building

**Status:** proposed (2026-12-13).

## Context

The local Task profile can build the workspace before detecting invalid formatting or policy
drift. Its aggregate test receipt records failures and isolation reruns. An evaluator also
needs to know which focused tests ran, which were skipped, and what the harness observed.

## Decision

Run applicable formatting before Task profile resolution. Check project policy parity and the
required contract inventory before the Rust build. Satisfy the release step's inventory
obligation through the same successful execution in the sequential local Make graph. Every
local plan resolution also supplies the base catalog audit for that same invocation. A new
invocation has a fresh dependency graph and runs its own validation. Preserve the
configured release step exclusions and existing build-phase receipts.

Extend the audited Rust-independent route in
[ADR-2026-12-10](2026-12-10-diff-aware-local-task-gate.md) to the single regular file
`.config/task-gate.json` when the kernel finds identical bytes after trimming outer
whitespace from both Snapshot entries, and the wrapper uses the default Task selection.
The existing phase marker and skip sidecar still record Rust as `NOT RUN`. The wrapper
validates the candidate config and retains its required Python and release checks.
Provide `make check-config` for intermediate validation of project configuration.

Emit bounded JUnit observations and exact focused nextest commands in the check log.
Associate the log with the kernel's Snapshot-bound check receipt. Use its existing evidence
for confinement and leave the check report wire schema unchanged.

## Considered options

- A persistent success cache could reuse a verdict across invocations, but would require
  admission of all verification inputs and integrity checks for retained evidence.
- A broad configuration path allowlist would let changes to selection or required policies
  remove validation that can depend on those files.
- Extending the check report wire format would require a coordinated migration of its
  producers, consumers and schemas. The retained check streams already carry diagnostic data.

## Consequences

Formatting, configuration, and required inventory failures stop before compilation. The
shortcut has a small scope and consumes the kernel's comparison of the exact source manifests.
PR and release workflows retain their existing checks and scheduling. Harness evidence
identifies observed outcomes, while assertions and confinement require their own evidence.
