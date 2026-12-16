- Replay pinned source bindings when validating completed AFL decision-hook and review
  verification calls during live migration. A mismatch in the original consumer keeps the
  source fenced even when the journal already contains the call checkpoint.
