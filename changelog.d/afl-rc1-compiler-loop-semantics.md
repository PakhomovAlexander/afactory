- Fix AFL `revise` exhaustion so it can emit state, cancel, or escalate. Allow steps-only
  `for_each` bodies and honor the declared concurrency limit in offline simulation while
  preserving input order for yielded values.
