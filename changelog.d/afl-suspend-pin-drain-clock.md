- Check live AFL suspend-wait adapter declarations against the signed operation pin before
  preparation, polling, dispatch, and reconciliation.
- Preserve each nested AFL drain hook and its captured bindings when replaying a completed frame.
  Account for its loop epochs in the compiled execution limits.
- Reject same-boot UTC rollback across Store reopen while preserving conservative wait and run
  deadlines. The AFL Store now uses `afl/store@29` and structural checkpoints use
  `afl/structural-checkpoint@5`.
