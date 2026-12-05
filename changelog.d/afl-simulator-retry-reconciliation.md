- Honor AFL simulator retries and virtual time limits, and reconcile uncertain mutation outcomes
  against the simulated remote ledger before dispatching again.
- Apply bounded reconciliation to simulated PR merges. Validate successful mock responses
  when observed and preserve timeout errors after confirmed cancellation exhausts retries.
