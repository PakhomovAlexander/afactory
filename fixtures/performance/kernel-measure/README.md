# Guarded kernel experiments for this repository

The staged policy of package p7 of
[`docs/design/continuous-performance.md`](../../../docs/design/continuous-performance.md)
([ADR-0185](../../../docs/adr/0185-measure-guarded-kernel-experiments-through-a-literal-bootstrap-over-a-protected-harness.md)),
is rendered from the [DevRec measure records](../../../.config/devrec/README.md) and the combined
checkout. This subtree is excluded from the protected digest and admits only nonexecuted
`.md`, `.toml` and `.json` data.

- `code-policy-measures.toml` — four `[measures.perf_*]` tables and their `*_elapsed`
  objectives. Each measure runs `python3 -I -S -B -c BOOTSTRAP DIGEST measure --case ID --metric
  KEY`, where the record selects `KEY` and its unit comes from the protected suite.
  `BOOTSTRAP` is the literal text of `BOOTSTRAP` in
  `scripts/performance/perflab/kernel_guard.py` and `DIGEST` the protected-harness digest of this
  revision. Before the measured Snapshot's driver is imported or anything is built, the
  bootstrap refuses every symbolic link and special file, a missing or extra protected file and
  any changed byte. Protected names match whatever their case or canonical spelling, because a
  case-insensitive filesystem hands Cargo `BUILD.RS` and `.CaRgO/config.toml` too
  ([ADR-0186](../../../docs/adr/0186-fold-protected-paths-key-warm-targets-by-the-whole-snapshot-bound-measure-output-and-replan-bridge-runs.md)). Only then does `cli.py measure` build `perf-probe` offline into the kernel's
  `CARGO_TARGET_DIR`, run one judged sample and print one `af.measure-report/1` line.
- `receipts.json` — kept as recorded: the compact `af.perf-kernel-receipts/1` export of p7's
  integration run on its source before sealing, for that source's harness digest. Its stream IDs
  name a Store that no longer exists. It is evidence only, read by no code, and the current
  reader refuses its version. The integration now exports `af.perf-kernel-receipts/3` to
  `$AF_PERF_KERNEL_RECEIPTS` as three homogeneous v3 documents named
  `receipts-<pid>-missing-inputs.json` (0 ms), `receipts-<pid>-improve.json` (7,500 ms),
  and `receipts-<pid>-refusal.json` (0 ms). The last retains six tampered baseline
  refusals and the build-free policy refusal; the manual test also exports
  `receipts-<pid>-candidate-refusal.json` (1,500 ms) with six tampered-candidate refusals
  and two report-policy cases. The fixture asserts the exact phase partition;
  every document passes both validators. Together these exports hold every Task's typed result, each output's
  complete envelope and every repetition's public stdout and stderr, whole up to 64 KiB, else
  the first and last 32 KiB. It is checked against `schemas/performance-kernel-receipts-v3.json`
  and the laboratory's reader, which recomputes each envelope's content and artifact IDs with
  the kernel's canonical JSON and domains, each whole stream's content ID, and requires the Task
  result to name exactly the retained outputs. A cut stream says so (`retained =
  "head_and_tail"`): its ID and hash are the exporter's, and nothing rehashes the omitted middle
  ([ADR-0187](../../../docs/adr/0187-bind-kernel-receipts-to-their-task-results-word-reports-by-what-was-admitted-and-retain-a-real-local-run.md)).
  The reader also applies `ArtifactEnvelope::validate` and `TaskResultV1::validate`. It refuses
  every retained part longer than 32 KiB once decoded
  ([ADR-0188](../../../docs/adr/0188-validate-kernel-receipts-as-the-kernel-does-and-restore-the-retained-history.md)),
  and a result's `evidence` or `missing_obligations` that is not strictly ascending, as the
  kernel's set deserialization refuses it
  ([ADR-0189](../../../docs/adr/0189-read-a-task-result-s-sets-in-the-kernel-s-order-and-reconcile-a-second-repair-through-the-first.md)).
- `inventory.json` — every protected file's path, size and SHA-256 (`af.perf-kernel-inventory/1`),
  so a re-pin's review shows exactly which instrument, fixture or build input changed.
- `release-binding.json` ([schema](release-binding.schema.json)) — hashes of both artifacts and the contract in
  `scripts/release-contract.json`. An integration binding records the exact migration base
  and combined protected digest. A release binding carries the exact source and version
  through its release contract.

The objectives compare the kernel's own `elapsed_ms`. Every Measurement also records the judged
inner metric, `wall_ms` for the four existing measures. The guarded inner metric stays
`pending` until the guard's real kernel integration and tampered-candidate tests
(`crates/af/tests/it/perf_kernel_measure.rs`) are accepted on a sealed source and a reviewed
human change selects it. A protected harness does not make arbitrary product code trustworthy;
the golden oracles and code review remain necessary.

## Installing

A reviewed human change, never a Worker:

1. Check the staged pair from the reviewed checkout, then append the staged
   `code-policy-measures.toml` to `.af/code-policy.toml`. The measures need `[warm]`
   with `build_cache = ["cargo_target", "cargo_home"]` (this repository's policy has it), and a
   Cargo home that already holds the locked dependencies: the build is `--offline --locked`, so
   a missing input fails the repetition instead of being fetched. Appending the tables changes
   the code policy's identity: re-pin any Worker package whose `[signature.evidence]` names the
   old policy digest.
2. Add a `kernel/experiment` Pipeline whose measure node names one of the staged measures and
   whose compare node names its `*_elapsed` objective, as `fixtures/kernel-experiment/`
   describes for `release_build`.

## Re-pinning

Any change to a protected file changes the digest, including a DevRec fragment, the laboratory
driver, build inputs and version bumps. Development and hosted PR validation carry the tracked
release artifacts forward and run the preflight against the combined source.

```sh
python3 -I scripts/performance/cli.py harness-digest --preflight
python3 -I scripts/performance/cli.py harness-digest --write --output target/devrec-render
```

In a Git checkout, development preflight compares the carried artifacts with the committed
checkout. Hosted PR preflight compares them with the exact first parent of the checked-out
merge. It then renders into external scratch from the combined DevRec and protected input
bytes. A release PR binds the new version to that parent and requires the tracked pair and
capability fingerprint to match the combined source. The Task gate selects
`harness-digest --development-preflight` for a sealed Snapshot. It checks the retained
release binding, workspace version and installed measures, then renders and validates the
current DevRec projection in external scratch. The retained release statement can describe
earlier schema and fixture bytes while development changes those inputs. This preflight
refuses requests for exact release validation or trusted release authority.
`--check` also requires the exact staged pair in development. Both commands recompute
capabilities for a prepared release, its release PR or merge, and a sealed release with
external authority. Set `AF_HARNESS_EXACT_RELEASE=true` to require one of those release states.
Both commands refuse this request for the DevRec integration or a checkout whose first parent
disagrees with the bound release source.

For a sealed release export, set `AF_HARNESS_RELEASE_GIT_DIR` to a local Git object store
outside the export, such as the reviewed repository's `.git` directory, and
`AF_HARNESS_RELEASE_COMMIT` to the full commit ID selected during review of the prepared
release. Both `--check` and `--preflight` compare the exported contract, pair and binding to
those Git blobs, check the bound source against the commit's first parent, render the
current protected source, and recompute the capability fingerprint.
Supply both variables from the calling environment. In Git, both commands also require
the selected commit to be HEAD in a plain prepared checkout. A release PR or integrated
merge must have the recorded release source and the selected prepared commit as its two
parents, in that order, and its committed tree must match the prepared commit exactly.
Sealed adoption uses the pinned migration identity and exact protected projection.

The DevRec adoption pins main commit `7fe9aafe4347607cc00ad76f41a2e36a29e9079f`,
tree `461ac16cf9371ec3a2089ca34eacc1e223a5341f` and release contract blob
`5fbc21ab0a570ef0bdb68585b8ed9ba0611209c1`. The release contract retains the exact
published `0.15.3-rc.9` bytes and release source `38ed26f7459a302854b58a220d34852b29545d9d`.
The integration binding ties that contract to the combined protected digest. Main has
no harness binding before adoption. The next release writes a version 2 contract for the
new version, bound to the exact prepared source and its schema and fixture bytes.

Review a preview inventory to see which protected inputs changed. Rendering refuses untracked
record paths hidden by Git's ignore rules, including `.git/info/exclude`. Remove the local
exclude or track the intended record before rendering.

`dev release` verifies the predecessor, updates the workspace version and release contract,
then re-pins the pair and its binding from the exact source. Full `make check` and the release
controller use `harness-digest --check` to require the exact current pair and verify its binding
to the release contract. Both checks verify the adoption identity in Git and offline snapshots
and check installed guarded measures. Reinstall an authorized measure when its protected digest
changes.

From a clean Git checkout of the sealed adoption candidate with the original base in its
history, run the standalone acceptance driver after sealing. Retain its transcript outside the
checkout.

```sh
python3 -I scripts/devrec-harness-acceptance.py > /path/to/acceptance.log 2>&1
```

The driver checks adoption against the original base, runs unfiltered `make base-check` on
independent records and both merge orders, and runs `make check` on the exact integrated
release tree after preparation and retry on a disposable local transport. The transcript
includes commands, Git identities, rendered hashes and exit statuses.
