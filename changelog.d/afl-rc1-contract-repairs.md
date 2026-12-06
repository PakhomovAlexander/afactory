- Simulate zero-bound workflows without a limits block and account for RC1 hook invocations
  in the workflow's active time and agent attempt bounds.
- List RC1 hook events and filters in machine help, and compile the E0305 and E0702
  counterexamples to their advertised diagnostics.
- Bind signed workflow and package protected-path patterns to PR mutation calls. Verify
  each mutation's required decision groups and require a verified cumulative diff at dispatch.
- Preserve mutation receipts when an optional result goes missing after dispatch. Reconcile
  against the fake remote or report ambiguity when a confirmed response is unavailable.
