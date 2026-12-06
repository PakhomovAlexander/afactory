# ADR-2026-12-05-project-bounded-kimi-source-spans: Project bounded Kimi source spans

Status: proposed, 2026-12-05

## Context

The [prompt source-edit decision](2026-12-05-mediate-kimi-prompt-source-edits.md)
limits whole-file edits to 16 KiB. A small edit can be necessary far inside a
larger admitted file whose name is absent from the issue. This decision
supersedes the projection and editable-file limits of that decision.

## Options

- Raise the prompt bound and send complete large files. This would disclose
  unrelated contents and leave context cost proportional to the source size.
- Let the CLI search or patch the workspace. Prompt mode lacks admitted shell
  confinement and would give the CLI authority that the host owns.
- Search on the host and use exact excerpts. This keeps the process outside
  the workspace and lets the host verify the before and after bytes.

## Decision

Rank admitted UTF-8 blobs by exact quoted text, requirement words found
together in source, and path cues. Search the typed Requirements text and
structured values as well as Worker instructions. Leave schemas and artifact
metadata out of the search. Complete files up to 16 KiB still support the
existing replacement, deletion and creation format. For a larger file,
present an excerpt of at most 4 KiB with its UTF-8 byte offset and full blob
digest. Give exact quotes from Requirements priority over Worker instructions.
Replacement instructions rank the existing text, including when issue text quotes a current
value and the following sentence asks to replace it. A replacement value is excluded from
quote matching. With a complete scan, contextual quotes and replacement selectors rank
files within the presentation bounds and leave other small files eligible.
With an incomplete scan, explicit edit paths constrain the eligible files, and an
existing-text selector, when supplied, must match uniquely within that scope at source
token boundaries. Without a selector, an explicit edit path is required. The projection must
present every explicit edit path and selected preimage or refuse before invoking the CLI.

To edit an excerpt, echo its offset and provide the exact old text in
`span.before` alongside the file digest in `before`. The old text must fit
within the presented excerpt and occur once at source token boundaries in the full file.
Use `text` for the replacement of at most 4 KiB. The host checks the pinned workspace,
repository path, file type and full preimage digest, then stages the replacement with the original prefix,
suffix and executable bit. All edits and the typed reply are validated before
application. The native Task seal still verifies the resulting tree.

Projection reads at most 8 KiB each for the Snapshot and origin metadata and
8 MiB for the Manifest. It scans up to 8,192 files and 32 MiB in total, with a
1 MiB per-blob limit. It uses up to 16 quoted strings and 64 words, and
presents up to 32 files in at most 64 KiB of serialized context within the
existing 120 KiB prompt limit. If those bounds prevent suitable context from
being presented, the adapter refuses before starting the CLI. The existing
1 MiB response limit and 32-change maximum also bound staging and workspace
reads. Projection checks the remaining Attempt time and cancellation while
scanning.

## Consequences

Large blobs are edited through the same isolated workspace and sealing path.
The adapter can decline an issue that needs additional excerpts, larger
blobs or a more distinctive anchor. There is no new persisted artifact or
schema, and verification retains its existing authority.
