- AFL patch evaluators receive the read-only cumulative patch and its artifact reference so they
  can report stacked changes from the original base. The host still verifies the staged patch
  against the measured tree before attesting.
