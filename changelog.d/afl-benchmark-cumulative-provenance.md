- AFL benchmark trials now measure a host-materialized candidate tree. The host verifies that
  the reported diff recreates that tree from the original base before attesting changed paths
  and protected-path status, including across stacked trials.
- AFL verifies that the benchmark evaluator returns the host-prepared commit for the measured
  tree and checks the commit again when a later trial reconstructs that predecessor.
- Patch evaluators measure the read-only candidate tree outside the candidate's writable
  scratch directory.
