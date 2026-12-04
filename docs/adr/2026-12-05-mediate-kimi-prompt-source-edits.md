# ADR-2026-12-05-mediate-kimi-prompt-source-edits: Mediate Kimi prompt source edits

Status: proposed, 2026-12-05

## Context

The legacy source-only implementation binding selected Kimi Code CLI with default effort.
Its signed Worker declared `write-source`. Prompt mode refused the effect before the
implementer could produce a candidate. This decision supersedes the source-writing refusal in
[the profile-staging decision](2026-11-30-stage-kimi-code-cli-profiles-per-attempt.md).

## Options

- Give the native CLI access to the workspace and enable its tools. Prompt mode has no
  admitted tool sandbox for that access.
- Treat the Worker report as a candidate. A report alone cannot establish the edited bytes
  or their lineage.
- Guess a token cost or use the entire Attempt reservation as the ceiling for a format
  repair. The CLI supplies no certified per-call cap, and
  [ADR-0143](0143-charge-zero-and-record-unknown-usage-when-no-usage-is-reported.md) distinguishes
  reservation from reported usage.

## Decision

The CLI stays in its disposable working directory with tools disabled and its selected
staged profile. For the signed source-only effect, the adapter gives the model a bounded text
projection of its admitted SourceTree. The projection prioritizes paths and names mentioned
in the request. The Attempt keeps the rendered prompt as private evidence.

The model returns its typed reply and up to 32 file changes. The host validates the reply
against the captured output schemas and checks paths, file types and preimage digests before
writing. It opens directories relative to the pinned workspace with symlink following
disabled. An existing file must come from the projection and match its captured preimage.
A new file needs an absent destination in an existing Snapshot directory. Each editable file
is at most 16 KiB of UTF-8 text. The host stages new bytes on the workspace filesystem before
replacing or creating files. The Task captures the workspace through its existing candidate
and Snapshot seal. Verification keeps its own authority and checks the sealed Snapshot.

## Consequences

Read-only raw replies keep their bytes. The transport also accepts one whole-message Markdown
JSON fence before ordinary typed validation. Extra prose or blocks fail validation. A rejected
Kimi response with unknown usage ends format recovery without another call. A certified call
ceiling and durable accounting would be needed to admit an unknown-usage repair. Metered
format recovery keeps the original Attempt deadline and token allowance.

Profile staging and OAuth refresh use their existing paths. The edit transport receives no
shell effect or repository credentials and does not alter the model selector or catalog.
