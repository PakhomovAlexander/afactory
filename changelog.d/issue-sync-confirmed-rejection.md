- The issue-sync reference host forwards a worker rejection when the matching lookup confirms
  absence. A refused mutation leaves its key available for retry, and subsequent reads see the
  last successful issue revision.
