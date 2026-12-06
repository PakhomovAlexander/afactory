- Require unique, presentable preimages for every explicit replacement when a Kimi source scan
  reaches its limits. The adapter checks the eligible Snapshot files before sending any prompt.
- Keep related small files eligible when contextual quotes rank a complete Kimi source scan.
  On incomplete scans, present every explicitly requested file or refuse before launch. Count
  exact token-boundary matches consistently when projecting and applying excerpt edits.
- Allow one format repair under the common recovery policy when a trusted adapter certifies a
  per-invocation ceiling and the Task Store can charge both ceilings in advance. Provider usage
  remains unknown or incomplete as reported. See the
  [format repair decision](../docs/adr/2026-12-05-charge-certified-ceilings-before-format-repair.md).
- Parse complete Kimi edit target lists, including quoted paths with spaces or literal percent
  signs, and follow-up directives such as `Also edit`. Refuse ambiguous targets, including
  wrapped file lists, from incomplete projections before starting the Worker.
- Bound certified Provider calls by the smaller of the invocation ceiling and remaining
  reservation, including transient retries and metered format repairs. Keep exact known charges.
- Enforce single-envelope Kimi replies through the signed Provider wrapper. Certified repair
  records use the current Task event, inspection and journal contracts.
- Start fresh Stores for the current journal format. Earlier layouts are refused without
  migration. Read retained history with the release that wrote it.
- Use one JSON Lines schema for Task events and their terminal record, and identify the terminal
  record as the one that carries Task state in `af help json`.
