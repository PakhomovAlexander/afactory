- Require matching native Apple Silicon startup proof alongside installed issue-sync RPC and
  network evidence. Bind all four target receipts and bundles to an independently approved
  manifest and lock. Clear stale eligibility reports before verification and publish the
  replacement atomically after verification.
- Require delegated authority for simulated named grants and classify issue-sync writes as
  reconcilable mutations, preserving idempotent replay. Monitor IR uses `afl/ir@4` inside
  `afl/compilation@5` ([decision](../docs/adr/2026-12-13-version-afl-monitor-ir.md)).
- Enforce each simulated grant's issued send ceiling and bound resource. Require explicit host
  approval and same-session reconciliation for mutations in the confined issue-sync package.
- Bind issue-sync keys to their mutation arguments, preserve worker JSON-RPC errors, and enforce
  the probe input limit and exact JSON types in native qualification evidence.
- Simulate a silent diff baseline, quiet polls, distinct event epochs and bounded watch attempts.
  Correct the Windows confinement helper's process attribute cleanup declaration.
