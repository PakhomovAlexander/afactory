- Verify installed AFL subrun cleanup against the original ambiguous request with and without
  launch bookkeeping. The CLI regression checks connector receipts and reuses the capacity
  probe that was rejected while the original execution held the Store lease.
  The engine regression retains one constrained coordinator through cancellation, expiry,
  and revocation for both launch histories. A local retry reuses its original admission
  and child expiry releases the settled descendant slots on that same coordinator.
