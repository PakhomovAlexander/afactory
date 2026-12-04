# AF development records

Each JSON file under `.devrec/fragments/` holds one DevRec record. Its
`metadata.family` picks the AF projection and `metadata.key` identifies the
logical record. The body contains the AF declaration as JSON text. A new
record gets a new DevRec ID. For a revision, keep the family and key and
name the predecessor with `revises`. If two revisions compete, add a
successor that names both in `supersedes`. Review the complete projection
before accepting a successor.

Build the exact host CLI from the vendored revision using the pinned Rust
toolchain. The normal AF dependency cache covers the locked CLI dependencies.
Both the build and validation can run offline with a populated cache.

```sh
devrec="$(CARGO_NET_OFFLINE=true python3 -I scripts/devrec_records.py)"
"$devrec" --root .config/devrec check
"$devrec" --root .config/devrec render --nightly
```

To use `new` or `revise`, put the temporary input JSON alongside this README,
pass its repository-relative name to the command, and remove it after the
CLI has written a fragment. Commit the fragments. A compacted history
commits `.devrec/baseline.json` and the remaining fragments together.
If finalization was interrupted, use `devrec release finalize RELEASE_ID`
on the original writable DevRec workspace before committing the recovered
record state. AF refuses to project a checkout that holds the journal.
The AF release train binds the selected source and version through `dev release`.

- Use `scripts/release-contract.py --json` to inspect the release selection,
  current capability digest and prior or prepared release binding.
  The adoption checkout retains the published contract. The next release
  binds its new version and capabilities to the prepared source.
- Use `scripts/release_policy.py --matrix` to inspect the release build platforms.
  The release controller also projects validation commands and fingerprints
  the reviewed workflow inputs and catalog from the same source.
  A release feature record carries its admission `order` and required `tokens`.
  The adoption base already pins `0.15.3-rc.8`. Adopting `0.15.3-rc.9`
  requires signed checksums for the reviewed historical target inventory.
  Record edits and baseline compaction require ordinary validation. The hosted
  `nobuild` check derives pin targets only from inputs that match the reviewed PR base.
- Use `scripts/performance/cli.py harness-digest --write --output target/devrec-render`
  to preview the current harness inventory and staged measure policy. Use
  `--preflight` to check integrated record changes. Feature changes commit
  their records, and release preparation updates the tracked pair and binding.
- Use `scripts/contract-inventory.py --json` for schema ownership and
  whole Worker requests, and `scripts/test-classes.py catalog` for
  classifications, reviewed exceptions and hosted checks.
- Build AF and run `af schema show` and `af help json` to inspect the
  shipped schema and topic projections.

Run the Python scripts with `python3 -I`. They provision the same locked CLI
automatically. They use the checkout's `target/` by default and the supplied
gate target or check scratch in a sealed check. The build workspace holds
verified copies of the pinned sources and lock. Unchanged inputs reuse the
same workspace across checkouts. Set `CARGO_NET_OFFLINE=true` when supplying
a populated offline Cargo cache. If a runner puts a test-only Cargo on
`PATH`, set `CARGO` to the real host Cargo's absolute path before invoking
the scripts.
