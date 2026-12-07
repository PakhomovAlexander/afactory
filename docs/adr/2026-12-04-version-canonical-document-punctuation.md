# ADR-2026-12-04-version-canonical-document-punctuation: Keep trailing punctuation outside canonical code spans

**Status:** accepted (2026-12-04).

## Context

Canonical Document and Report Markdown uses code spans to keep authored identifiers, URLs, email
addresses and mentions inert. Wrapping a whole word also takes its trailing sentence punctuation
into the span. For example, the code span for `af/KnowledgeQuery@1.` includes the sentence period
as part of the identifier.

## Considered options

- Keep the old rendering and fix only the readable presentation. This leaves the canonical
  report bytes with the wrong code span.
- Change the rendering under the existing payload version. Replay requires an exact match
  and [ADR-0145](0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)
  requires versioning the changed contract.

## Decision

Keep trailing commas and periods outside canonical code spans generated to suppress autolinks.
Preserve the authored text and the existing Markdown escaping rules. Write this canonical
rendering as `af.document/3` and require that version when reading a Document. Keep
`af/Document@1` as the artifact type used by pipeline ports.

## Consequences

Readers refuse Documents with retired rendering versions. The canonical report and Document
profiles share the same rendering, and the readable presentation retains its own layout.
