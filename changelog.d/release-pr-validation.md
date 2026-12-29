- Run release PR validation on Linux and keep both Linux and macOS in the tagged release gate.
  Keep draft release events from cancelling ready PR checks and reuse class receipts when
  rerunning failed validation jobs.
  [ADR-0045](../docs/adr/0045-one-release-train-and-a-pin-that-binds-bytes.md)
- Let the release controller reuse the retained plan and passing jobs after a failed-jobs
  rerun. A cancelled or skipped rerun with a retained plan still blocks merge.
