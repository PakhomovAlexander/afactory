- Require both harness validation commands to prove release source and capabilities when exact
  release validation is requested. During development, check the staged harness against current
  protected inputs while carrying the reviewed release capability fingerprint forward.
- Verify that prepared, merged and sealed releases change only release metadata in their
  committed trees. Preserve index and working-tree checks and keep the adoption rehearsal's
  Git diagnostics read-only.
