# ADR-2026-12-13-version-afl-monitor-ir: Version AFL monitor IR

**Status:** proposed (2026-12-13).

## Context

Main at `5f5633b4c112` already emits `afl/ir@3` and `afl/compilation@4`.
Stage 5E adds an optional grant operand to the existing monitor opcode. The
portable compilation embeds the IR under a schema reference. Both identities
therefore describe changed shapes
under [ADR-0145](0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).

## Considered options

- Keep the existing IR and portable compilation identities. This would allow
  two shapes under the same persisted contract.
- Accept both versions and translate earlier documents. This would add a
  compatibility reader and bypass the requirement to verify the lowered source
  under the current contract.

## Decision

Emit and accept `afl/ir@4` and `afl/compilation@5`. Update both schema identities
and the portable compilation's reference to the IR schema. Check the identities
before the existing digest and exact re-lowering checks. The AFL source language
version remains 1.

## Consequences

Regenerate earlier portable compilations from source. Current monitor programs
with and without grants round-trip under the new identities. The previous IR
and compilation identities fail closed, including `afl/ir@3` and
`afl/compilation@4`.
