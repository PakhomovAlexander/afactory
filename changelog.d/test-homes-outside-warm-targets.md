- Keep integration-test homes in private scratch so AF storage registry links cannot invalidate
  a reusable Cargo target, including when the test executable runs from a relocated target.
  Keep standalone homes available to surviving children after the test parent exits.
- Exercise the exact gate-retry refusal both with and without an abandoned sandbox, and report
  exit status and both output streams when the registered Store or Git setup fixture fails.
