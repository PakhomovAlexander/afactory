- **AFL Stage 7C Live Migration Cutover & Paid-Key COW Index (`afl-engine`, `af`)**:
  - Implemented the durable 4-state live migration cutover state machine (`CutoverPending -> Reconciling -> Committed | AbortedUnfenced`) with `verify_migration()` (pin/workflow/input compatibility, fence ownership, committed-prefix IR/arg equivalence, structural checkpoint lineage, and zero un-reconciled in-flight effects) and crash recovery at every transition boundary in `crates/afl-engine/src/migration/` backed by `afl/store@24`.
  - Implemented the durable Paid-Key Copy-on-Write (COW) index (`paid_key_cow_lineage` and `paid_key_cow_overlay`) so migrated runs inherit committed paid/idempotent keys read-only without copying historical payloads while writing new mutations into a local overlay and failing closed on double-spend attempts.
  - Wired `af lang restart --pin <pin> --from <run-id>` (also supporting `<run-id> --pin <pin> --from <step>`, `--store`, `--dry-run`, and `--json`) in `crates/af/src/lang.rs` and updated `crates/af/src/command_catalog.rs`.
  - Restart safely releases the source fence for proven unlaunched reservations and restores
    missing call checkpoints from durable results. Cutover requires completed-effect checkpoint
    replay, and new calls account for cost and tokens across the committed run lineage.
  - With no explicit step, restart accounts for completed effects as it installs the source fence.
    Ordinary remote mutations recover through their pinned adapters, and a target verification
    failure retains the fence while a potentially launched source effect is unresolved.
