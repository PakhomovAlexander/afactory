- Preserve a nested AFL subrun's active allowance during suspension, including across restart, while
  enforcing its total wall deadline. Resume settles revoked subrun trees with the current trusted
  time even after the pinned trust expires.
- Check requester authority and cancellation before committing a child result, including after
  its last frame has completed.
- Keep unresolved AFL child effects reachable for reconciliation when cancellation races dispatch
  and across repeated recovery after cancellation, expiry, or requester revocation.
