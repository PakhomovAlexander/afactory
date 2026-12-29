- AFL binds the entries of `context.filesystem` in compiled workflows. Every such run stopped with
  "invalid expression in AFL execution", because the engine misread the compiled entry.
- An agent's repository copy can be made from a snapshot with `history: "none"` or `"shallow:N"` (the
  default). The strict unpack ran before the history boundary was set and refused every commit
  whose parent was left out.
- `git.snapshot_repo@1` with `history: "none"` works on a shallow clone. It failed when the parent
  of the captured commit was missing.
- AF removes an agent's read-only repository copy after the run. The copy could not be deleted and
  stayed in the temporary directory.
