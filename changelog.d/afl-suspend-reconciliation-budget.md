- Persist AFL suspend-wait reconciliation attempts and their active allowances in
  `afl/store@31`. An adapter error or restart consumes the reservation. Initiation
  and timeout reconciliation share the compiled limit, with one attempt held
  for timeout reconciliation after an uncertain initiation.
