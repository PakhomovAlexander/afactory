- Verify sealed release harness artifacts against an externally selected prepared release
  commit and recompute capabilities at the release boundary. Let the release controller
  manage deadlines during local release rehearsal and retry. In Git, require the selected
  commit to identify the prepared checkout or the prepared parent and exact tree of the
  authorized release merge.
- Exercise the release harness regression from both the adoption checkout and a prepared
  successor, including sealed checks with missing or incorrect release authority.
