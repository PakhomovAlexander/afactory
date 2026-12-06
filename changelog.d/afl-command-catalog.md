- List the offline AFL commands in `af help --json`, including which commands write files
  ([ADR-0247](../docs/adr/0247-generate-a-machine-readable-command-catalog.md)).
- Integrate offline AFL package resolution and strict simulation. Add `af lang dev`,
  `help`, and `explain`, identity IR inspection, and digest-bound decision binding fixes.
- Keep the first-run commands at the top of `af --help` and document the AFL arguments in
  command help and the generated reference.
