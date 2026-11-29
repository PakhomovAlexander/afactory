- Keep integration-test homes in private scratch so AF storage registry links cannot invalidate
  a reusable Cargo target, including when the test executable runs from a relocated target.
  Keep standalone homes available to surviving children and independent AF clients after the
  test parent exits. Reclaim interrupted executable staging from reusable Cargo targets.
- Preserve startup for ordinary homes with test-fixture-shaped names, including symlinks and
  homes under `TMPDIR`. Keep marked test homes leased when clients reach them through a symlink,
  and refuse startup through either path while a claimed test home is being removed.
- Check the missing-goal diagnostic in isolation and alongside the real stale-sandbox cleanup
  notice, including when the diagnostic is returned as JSON.
- Exercise the exact gate-retry refusal both with and without an abandoned sandbox, and report
  exit status and both output streams when the registered Store or Git setup fixture fails.
