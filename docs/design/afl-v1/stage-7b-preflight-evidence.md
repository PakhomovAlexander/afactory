# Stage 7B standalone preflight

This evidence covers the complete product and test diff from the 7B10 input commit
`35e5a26f2755a4bc158e8253a385400468728d49` to the sealed 7B11 candidate
`a757c4ee5c2ab433fe8ca97f711db9d582d660d2`. The repair Worker received Snapshot
`sha256:688bc22415d25acdcd602ccaa4724bd34c8a97b527488b00f3901c4df43fd36f`.
The export has an empty `.git` directory. Its tracked file bytes matched the sealed candidate
before this evidence refresh. The exported `.af/rules.md` and both Git commits gave SHA-256
`3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`.
The Worker request listed
`ae28e2fbe6fd1de3a613aec6d83d75f87505daeed773a1bf29c5fb76aa4f7b65`
for that file.

## Diff identity

The native report for `afl-v016-7b-codex-repair-11` recorded
`finished/changes_requested/reviewer_findings` with two major findings. The kernel and Markdown
checks passed. Both reviewers and the evaluator found that the 7B11 evidence omitted the changed
`crates/afl-engine/src/reducer/mod.rs` and listed the unchanged `crates/afl-engine/src/subrun/mod.rs`.
The incomplete path list produced `b6b306366b3142ae75c08b34f58e5edd1b3fae92a78c3438c3ad7bce61f307a6`.
The corrected inventory includes all eight paths and excludes this evidence file.
[#1377 acceptance record](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7664805923)

Each path lists its input SHA-256 or `absent` if it is new. The last line hashes the unified
product and test diff in path order.

```text
df4af211a627799cbe38dfba8ec0bdd081781f2a6f99c2940a984d50dfcd05a0  crates/afl-engine/src/lib.rs
b26f5f72a9c69e29826b86a470b5bbe9cf4389df85e40a6fe37a3587ab06b9ec  crates/afl-engine/src/reducer/execution.rs
048a4d753379f6f3ae8c475c6b5b21abd6d03396a0e8b42866eae789525b70d4  crates/afl-engine/src/reducer/mod.rs
05d8d310dddefd02fc20dde464b000a909cf48197f14b1eb4368aca556e726ed  crates/afl-engine/src/reducer/subruns.rs
48069514ef559b24a9de5a6160b9a391ccd4f761d6c59e9185bf2491f4f757f3  crates/afl-engine/src/subrun/local.rs
c5356113923606d4305d77115221aeacc588042a583c8d6f74ee8eead75b434c  crates/afl-engine/tests/approval.rs
b88b79d336e220d6c5da182563e328e03f1aa66c9eea9f7a18f8133c3a607bd6  crates/afl-engine/tests/approval/execution.rs
absent  crates/afl-engine/tests/approval/fixture.rs
diff sha256: 1ad159179c6e3f95798f522b5b4bded020741fac205400236c07b99702ec85d7
```

Run the following from the candidate root with a Git checkout containing both commits as the
first argument. Git enumerates the changed paths and supplies the baseline bytes. The script
checks each exported product and test file against the sealed Git candidate before hashing.

```python
import difflib
import hashlib
from pathlib import Path
import subprocess
import sys

repository = sys.argv[1]
baseline = "35e5a26f2755a4bc158e8253a385400468728d49"
sealed = "a757c4ee5c2ab433fe8ca97f711db9d582d660d2"
evidence = "docs/design/afl-v1/stage-7b-preflight-evidence.md"


def git(*args):
    return subprocess.check_output(["git", "-C", repository, *args])


names = git(
    "diff", "--name-only", "--no-renames", "-z", baseline, sealed,
    "--", ".", f":(exclude){evidence}",
).decode().split("\0")
baseline_files = set(git("ls-tree", "-r", "--name-only", "-z", baseline).decode().split("\0"))
digest = hashlib.sha256()
for name in sorted(filter(None, names)):
    existed = name in baseline_files
    old = git("show", f"{baseline}:{name}") if existed else b""
    new = Path(name).read_bytes()
    if new != git("show", f"{sealed}:{name}") or new == old:
        raise ValueError(f"candidate path differs from the sealed diff: {name}")
    print(f"{hashlib.sha256(old).hexdigest() if existed else 'absent'}  {name}")
    patch = difflib.diff_bytes(
        difflib.unified_diff, old.splitlines(keepends=True), new.splitlines(keepends=True),
        f"a/{name}".encode() if existed else b"/dev/null", f"b/{name}".encode(),
    )
    digest.update(b"".join(patch))
print("diff sha256:", digest.hexdigest())
```

The CLI test used the repository's Rust 1.88.0 toolchain and an offline Cargo cache.
A nested user and mount namespace provided an owned filesystem root and private scratch
directory for the Store's normal ownership checks. Cargo built in the Worker checkout's
`target/` with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0`.

## Lifecycle recovery evidence

The recorded 7B10 AF verdict was `changes_requested`. Bugs and correctness found missing
proof of same-coordinator capacity release and exact active allowance after recovery.
[#1377 acceptance record](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7662135965)

`subrun_cleanup_preserves_uncertain_grandchild_across_reopens` covers persistent cancellation,
parent expiry, child expiry and requester revocation. The attemptless cases use the original
signed run and effect, and recover precisely 8,000 ms of the child's 10,000 ms active grant
before reopening, before and after reconciliation, and after both cleanup passes. The pending
leaf handoff marks suspension and has no wake. The persistent cancellation, parent expiry,
and requester revocation cases refuse a separately signed probe before cleanup on the original
coordinator, admit it after cleanup, and replay cleanup while the probe occupies that
coordinator's only worker. The child-expiry case admits its existing sibling in the same
execution. The tests also check the exact persisted disposition, stable child identity and
one original external dispatch and operation attempt.

The Store-only control ran the same test with `cancel_root` delegating to the original
durable `cancel_pending` path without updating the retained coordinator. The signed probe
still hit the original reserved return slot after cleanup. The delivered diff includes the
coordinator update.

```sh
cargo nextest run --workspace --locked --profile ci --lib -E 'binary_id(=afl-engine) & test(=approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens)'
```

- UTC start `2026-12-13T02:24:42Z`
- UTC end `2026-12-13T02:24:44Z`
- Exit status `100`
- Full combined log SHA-256 `7824f9ca9a57ed44928011e6589a8fef0cf766153f0078322c7469f48c7a9126`

```text
subrun-still-cancelled: Err(Subrun(DepthTierSaturated { depth: 0, reason: "remaining depth slots are reserved for suspended parent return" }))
Summary [   0.259s] 1 test run: 0 passed, 1 failed, 55 skipped
```

The 7B11 focused nextest run covered the signed recovery cases, coordinator and compiler
controls, and CLI replay. Full combined log SHA-256 `ef18205eb889968b43a317391bc562896dbec2e1630d623e38ba87796dbe82fd`.

```text
Summary [   1.883s] 46 tests run: 46 passed, 971 skipped
```

## Contract inventory

```sh
python3 -I scripts/contract-inventory.py
```

- UTC start `2026-12-13T03:44:02.805675+00:00`
- UTC end `2026-12-13T03:44:03.440336+00:00`
- Exit status `0`

**stdout** had 2 lines and 123 bytes.
Full SHA-256 `6b367a9ffc9073f89c63ed0896550ace22b8d4cdf4a114967b90e0dfecd9b85c`.

```text
contract inventory: 857 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 0.580s
```

**stderr** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

## Isolated two-hop CLI lifecycle test

```sh
cargo nextest run --workspace --locked --profile ci -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
```

- UTC start `2026-12-13T03:44:03.440567+00:00`
- UTC end `2026-12-13T03:44:04.138698+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 7 lines and 461 bytes.
Full SHA-256 `30481c2efc5708b93af9a2767bb4072b6361b32ad113f080d35e919755196304`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.12s
────────────
 Nextest run ID fee8c905-5818-4e6f-8d26-95914b8154c4 with nextest profile: ci
    Starting 1 test across 1 binary (915 tests and 82 binaries skipped)
        PASS [   0.398s] (1/1) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
────────────
     Summary [   0.401s] 1 test run: 1 passed, 915 skipped
```

The exact test name matched one test, and that test passed. The full native kernel gate,
Markdown gate, independent bugs and correctness reviews, and evaluator remain acceptance steps.

## Complete Stage 7B correction

The implementation input is commit `79a52db271b79ffdf21b280f9e51b46b952fb303` and Snapshot
`sha256:3b219b5e87723dd0e0fbf417ea61c5bdd4ad9cc0337aa6796531f37cb27bd69b`.
The Worker compared the export's paths, modes and bytes against that Git commit before editing.
The exported rules file matched the commit and the historical SHA-256 above.

The full review at this input finished `changes_requested` with two bugs majors and four
correctness majors across 41 paths. Kernel and Markdown checks passed under `5da77b435ecc`.
No evaluator verdict was recorded. That historical disposition remains in force.
[#1377 full review](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7666631571)

### Complete relative path inventory

The baseline is `3a81714ddaee5ffc1fd554df5183bfd13085c729`. The resulting diff changes the
following 43 paths after excluding this evidence file from its own digest.

```text
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun-wake.json
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun.json
.config/devrec/.devrec/fragments/tests-binaries-afl-engine-subrun.json
changelog.d/afl-installed-subrun-recovery.md
changelog.d/afl-local-subruns.md
changelog.d/afl-stage7b-recursive-subruns.md
changelog.d/afl-subrun-attemptless-ambiguity.md
changelog.d/afl-subrun-recovery-clocks.md
crates/af/src/lang/lifecycle.rs
crates/af/src/lang/lifecycle/decisions.rs
crates/af/src/lang/lifecycle/execution.rs
crates/af/src/lang/lifecycle/tests.rs
crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs
crates/afl-engine/src/approval/mod.rs
crates/afl-engine/src/approval/requester.rs
crates/afl-engine/src/lib.rs
crates/afl-engine/src/publication/mod.rs
crates/afl-engine/src/reducer/effects.rs
crates/afl-engine/src/reducer/execution.rs
crates/afl-engine/src/reducer/mod.rs
crates/afl-engine/src/reducer/subruns.rs
crates/afl-engine/src/storage/mod.rs
crates/afl-engine/src/storage/path.rs
crates/afl-engine/src/storage/schema.rs
crates/afl-engine/src/subrun/local.rs
crates/afl-engine/src/subrun/mod.rs
crates/afl-engine/tests/approval.rs
crates/afl-engine/tests/approval/execution.rs
crates/afl-engine/tests/approval/fixture.rs
crates/afl-engine/tests/subrun.rs
crates/afl-ir/src/catalog.rs
crates/afl-ir/src/compiler.rs
crates/afl-ir/src/lib.rs
crates/afl-ir/src/model.rs
crates/afl-ir/src/steps.rs
crates/afl-ir/src/trust.rs
crates/afl-ir/tests/compiler.rs
crates/afl-lang/src/parser/mod.rs
docs/design/afl-v1/IMPLEMENTATION-PLAN.md
schemas/afl-local-subrun-admission-v1.json
schemas/afl-local-subrun-completion-v1.json
schemas/afl-local-subrun-v1.json
schemas/afl-local-subrun-wake-v1.json
result sha256: b9e04a7f1ab018aabcca7a1a495d52acd8d462618b69750e484c658b096f4eec
```

Control-01 can reproduce the inventory and SHA-256 with a Git checkout containing both
the baseline and the candidate. Pass the sealed candidate commit as the first argument
to this script. The digest hashes, in byte-sorted path order, each changed path's
resulting Git mode, blob ID and path. A deleted entry uses `- -` for mode and blob ID.
Git blob IDs bind the bytes and the mode binds executable or symbolic-link status.

```python
import hashlib
import os
import subprocess
import sys

base = "3a81714ddaee5ffc1fd554df5183bfd13085c729"
evidence = b"docs/design/afl-v1/stage-7b-preflight-evidence.md"


def entries(revision):
    raw = subprocess.check_output(["git", "ls-tree", "-rz", revision])
    result = {}
    for entry in filter(None, raw.split(b"\0")):
        spec, path = entry.split(b"\t", 1)
        mode, kind, oid = spec.split()
        if kind != b"blob":
            raise ValueError(entry)
        result[path] = (mode, oid)
    return result


before, after = entries(base), entries(sys.argv[1])
digest = hashlib.sha256()
for path in sorted(before.keys() | after.keys()):
    if path == evidence or before.get(path) == after.get(path):
        continue
    mode, oid = after.get(path, (b"-", b"-"))
    print(os.fsdecode(path))
    digest.update(mode + b" " + oid + b"\t" + path + b"\0")
print("result sha256:", digest.hexdigest())
```

### Installed cleanup and clock evidence

`installed_subrun_ambiguity_survives_cleanup_and_reconciliation` exercises cancellation,
parent expiry, child expiry and requester revocation with both an attempted and an
attemptless ambiguous observation. The CLI reopens the original Store, identifies
the blocked leaf and exact effect, continues after explicit Store reconciliation,
and repeats cleanup against the same child IDs, requests and persisted dispositions.
A separately authenticated probe succeeds with a child on the same Store. In the
child-expiry case, the decision remains available one millisecond before the root's
reconstructed active limit and resume refuses it at that limit. The root spent
2,000 ms before suspending, parked for 33,000 ms, and had 28,000 ms remaining at wake.
The engine coverage above retains the same-coordinator rejection and release probes.

`installed_subruns_bind_only_delegated_child_reads` checks direct and nested child-only
read bindings, missing delegation and a nonzero connector ceiling. On a host that
admits Bubblewrap, the connector fixtures require real read results and a diagnostic
confirming receipt of the read before the ambiguous disconnect. This Worker sandbox
refused Bubblewrap's namespace setup. The runs here exercised the refusal through the
installed binding, preserved one original launch claim, reconciled the Store, and
verified replay and capacity. Connector receipt and successful confined dispatch
remain unverified here. An additional existing read control failed when opening its
Unix socket fixture with `Operation not permitted`.

The first focused run exposed a product failure after the child status reader succeeded.
Resume still submitted the child's derived ID to the independent requester validator.
That run exited 100 with 12 of 15 tests passed. Full combined output SHA-256
`25ab05643ff912cf47efe7494cbcb6f056082b0f4bd39c0a12767da9065f7168`.

```text
af lang resume: subrun:b88ddfee2c80fdff08f6a1b1003d8b416263dc4fa5a003b98808a8ed465d804c: E0506 invalid identifier
Summary [   1.917s] 15 tests run: 12 passed, 3 failed, 959 skipped
```

The corrected test authenticates the original root before resuming the child. The
focused compiler, coordinator, engine and installed CLI run passed 25 tests. The
native kernel gate and separate bugs and correctness reviews with an evaluator remain
acceptance steps.

### Fresh contract inventory and isolated CLI proof

Both commands ran from the candidate root after the last source and test edits.
The CLI command ran with Rust 1.88.0 and nextest 0.9.132 in a user and mount namespace
with an owned root and private Store scratch. The outer invocation used
`bash /tmp/af-7b-namespace` to enter that environment. Cargo used the checkout's
`target/` and the offline registry cache. The records below describe the full
captured output streams, including their final newlines.

#### Contract inventory

```sh
python3 -I scripts/contract-inventory.py
```

- UTC start `2026-12-13T05:49:22.261575+00:00`
- UTC end `2026-12-13T05:49:26.889491+00:00`
- Exit status `0`

**stdout** had 2 lines and 123 bytes.
Full SHA-256 `78ef2265740f7c6a57a7c8ec90c0fd70ac87d8c81783c1b5fded1de7dea2d61b`.

```text
contract inventory: 857 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 4.577s
```

**stderr** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

#### Isolated installed CLI replay

```sh
bash /tmp/af-7b-namespace cargo nextest run --workspace --locked --profile ci -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
```

- UTC start `2026-12-13T05:49:26.918381+00:00`
- UTC end `2026-12-13T05:49:27.829685+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 7 lines and 461 bytes.
Full SHA-256 `6976cbcbd6b0d3966d8f6928c53d8dda01739fd7e4c596f4edacd1e55ab2383b`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.11s
────────────
 Nextest run ID f8c03fa9-2388-4f13-a4e7-99bd45571bdb with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 82 binaries skipped)
        PASS [   0.567s] (1/1) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
────────────
     Summary [   0.570s] 1 test run: 1 passed, 917 skipped
```

The filter matched exactly one test in the af crate. That test passed.

## Installed ambiguity fixture correction

The input is commit `e57cd5ac0926674a78eb0bdfcfb0a3d28b297931`, with Git tree
`ded0ca066f56400cb0d5bdf7973c0c896100afdd`, exported to Snapshot
`sha256:c401e13d58fa8c998af08dd2f8f8f3b4e5a96cd4e3e31fc4a7be22a4f2e22152`.
Before editing, the export's tracked paths, modes and blob IDs matched the input commit.
The rules file matched the input commit and the SHA-256 recorded above. The digest in the
Worker request for that file differs from the exported bytes.

The 7B12 kernel gate passed 2,372 of 2,373 tests. The installed nested ambiguity test also
failed on its isolated rerun. The connector closed the RPC stream after receiving the call.
The negotiated read returned `AFL dispatch at fk1:issue has no confirmed outcome: Frame`
while the test expected text from the connector's stderr. The 7B12 Markdown gate passed.
[#1377 7B12 gate evidence](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7667408075)

The revised fixture checks the call method, operation, repository and exact issue number,
then returns an extension error frame with its receipt marker and no result frame. The
installed CLI test requires that marker through the unknown-outcome path on supported
hosts. Its Store assertions still distinguish one original launch claim from the
attemptless observation and verify unchanged identities through explicit reconciliation.
The test prints a case receipt only after cleanup, replay, accounting and the admission
probe complete. The C fixture compiled with warnings as errors in both modes. A local
wire-format check observed the exact error frame for issue 1 and rejection without an
error frame for issue 10.

### Corrected result inventory

The input-relative correction changes two test files. The complete result against
`3a81714ddaee5ffc1fd554df5183bfd13085c729` changes the following 44 paths. The script
under the earlier complete inventory reproduces this digest for the sealed result,
excluding only this evidence file.

```text
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun-wake.json
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun.json
.config/devrec/.devrec/fragments/tests-binaries-afl-engine-subrun.json
changelog.d/afl-installed-subrun-recovery.md
changelog.d/afl-local-subruns.md
changelog.d/afl-stage7b-recursive-subruns.md
changelog.d/afl-subrun-attemptless-ambiguity.md
changelog.d/afl-subrun-recovery-clocks.md
crates/af/src/lang/lifecycle.rs
crates/af/src/lang/lifecycle/decisions.rs
crates/af/src/lang/lifecycle/execution.rs
crates/af/src/lang/lifecycle/tests.rs
crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs
crates/af/tests/fixtures/afl-connector.c
crates/afl-engine/src/approval/mod.rs
crates/afl-engine/src/approval/requester.rs
crates/afl-engine/src/lib.rs
crates/afl-engine/src/publication/mod.rs
crates/afl-engine/src/reducer/effects.rs
crates/afl-engine/src/reducer/execution.rs
crates/afl-engine/src/reducer/mod.rs
crates/afl-engine/src/reducer/subruns.rs
crates/afl-engine/src/storage/mod.rs
crates/afl-engine/src/storage/path.rs
crates/afl-engine/src/storage/schema.rs
crates/afl-engine/src/subrun/local.rs
crates/afl-engine/src/subrun/mod.rs
crates/afl-engine/tests/approval.rs
crates/afl-engine/tests/approval/execution.rs
crates/afl-engine/tests/approval/fixture.rs
crates/afl-engine/tests/subrun.rs
crates/afl-ir/src/catalog.rs
crates/afl-ir/src/compiler.rs
crates/afl-ir/src/lib.rs
crates/afl-ir/src/model.rs
crates/afl-ir/src/steps.rs
crates/afl-ir/src/trust.rs
crates/afl-ir/tests/compiler.rs
crates/afl-lang/src/parser/mod.rs
docs/design/afl-v1/IMPLEMENTATION-PLAN.md
schemas/afl-local-subrun-admission-v1.json
schemas/afl-local-subrun-completion-v1.json
schemas/afl-local-subrun-v1.json
schemas/afl-local-subrun-wake-v1.json
result sha256: b2fde3b0d19ade328e64d873aae10522935e01519763dc6e71ec8ba79dd94833
```

### Fresh contract and CLI preflight

The preflight used Rust 1.88.0, nextest 0.9.132 and the offline registry cache.
The existing namespace wrapper enters a user and mount namespace with private,
owned Store scratch and runs Cargo from the candidate root. Cargo built into the
candidate's `target/`. The inventory ran directly before the isolated replay.

#### Contract inventory

```sh
python3 -I scripts/contract-inventory.py
```

- UTC start `2026-12-13T07:08:40.378987+00:00`
- UTC end `2026-12-13T07:09:01.321354+00:00`
- Exit status `0`

**stdout** had 2 lines and 124 bytes.
Full SHA-256 `9989194222f1947455a41302b8639f86a7f248f5cff45b646bb50c0ceedf9693`.

```text
contract inventory: 857 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 20.713s
```

**stderr** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

#### Isolated installed CLI replay

```sh
bash /tmp/af-7b-namespace cargo nextest run --workspace --locked --profile ci --lib --bins -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
```

- UTC start `2026-12-13T07:09:13.806423+00:00`
- UTC end `2026-12-13T07:11:49.190094+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 8 lines and 516 bytes.
Full SHA-256 `7ec07780b47043a45babc08425653afe7b8afc16c59773bb25d47d53bc397da0`.

```text
    Blocking waiting for file lock on build directory
    Finished `test` profile [unoptimized] target(s) in 2m 33s
────────────
 Nextest run ID 3de700d2-3474-48ab-be6e-88421a5e7e8f with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        PASS [   0.596s] (1/1) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
────────────
     Summary [   0.598s] 1 test run: 1 passed, 917 skipped
```

The replay filter matched one test in the `af` binary. It passed.

#### Required overlay confinement

```sh
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
```

- UTC start `2026-12-13T07:09:49.256544+00:00`
- UTC end `2026-12-13T07:09:49.275794+00:00`
- Exit status `1`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 line and 80 bytes.
Full SHA-256 `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe`.

```text
bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted
```

The exact ambiguity test matched once and stopped at the required confinement assertion.
It reached zero of eight combinations with confinement required.

```sh
AF_REQUIRE_OVERLAY_CONFINEMENT=1 bash /tmp/af-7b-namespace cargo nextest run --workspace --locked --profile ci --lib --bins -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
```

- UTC start `2026-12-13T07:06:46Z`
- UTC end `2026-12-13T07:11:48Z`
- Exit status `100`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 289 lines and 12413 bytes.
Full SHA-256 `f506d159e442c70523cb498a558d97ce4de04471b507c598d12ee9aa17661b63`.

Final excerpt.

```text
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        FAIL [   0.010s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... FAILED

    failures:

    failures:
        lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation

    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 917 filtered out; finished in 0.00s

  stderr ───

    thread 'lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation' panicked at crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs:217:5:
    assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
    note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

────────────
     Summary [   0.014s] 1 test run: 0 passed, 1 failed, 917 skipped
        FAIL [   0.010s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
error: test run failed
```

#### Unsupported-host lifecycle control

```sh
bash /tmp/af-7b-namespace cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
```

- UTC start `2026-12-13T07:11:49.209103+00:00`
- UTC end `2026-12-13T07:11:54.924618+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 24 lines and 1405 bytes.
Full SHA-256 `d32bab84371d28d61fe877928de0aa87aa0b862e2c187823853d4e2609eddfdf`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.10s
────────────
 Nextest run ID 09781110-449a-41ea-8bc0-3e33bbbe11ba with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        PASS [   5.390s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... ok

    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 917 filtered out; finished in 5.38s

  stderr ───
    Cancellation, attemptless=false, confined=false: cleanup and replay passed
    Cancellation, attemptless=true, confined=false: cleanup and replay passed
    ParentExpiry, attemptless=false, confined=false: cleanup and replay passed
    ParentExpiry, attemptless=true, confined=false: cleanup and replay passed
    ChildExpiry, attemptless=false, confined=false: cleanup and replay passed
    ChildExpiry, attemptless=true, confined=false: cleanup and replay passed
    Revocation, attemptless=false, confined=false: cleanup and replay passed
    Revocation, attemptless=true, confined=false: cleanup and replay passed

────────────
     Summary [   5.392s] 1 test run: 1 passed, 917 skipped
```

The control matched one test and reached all eight combinations. In those cases the CLI
recorded a launch claim and a durable ambiguous outcome when confinement was unavailable.
The control verifies Store cleanup, reconciliation, stable identities, replay, accounting
and probe admission. The confined connector receipt remains unverified on this Worker.
The native kernel and Markdown gates, independent bugs and correctness reviews,
and evaluator remain acceptance steps.

## Repair of the 7B13 CLI proof

The captured input is the Stage 7B13 export associated with `91fe1d3447e4`. The native AF
Task `afl-v016-7b-codex-repair-13` finished `changes_requested` on snapshot
`a4a2e256906a`. Its kernel and Markdown checks passed in receipt `e96a6726d021`.
The required isolated test reached zero of eight cases on that Worker. A separate confined
diagnostic on task-605 reached all eight on 7B13. Both are historical records.
[Native review summary](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7668477660)
and [task-605 diagnostic](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7668619568).

The revised CLI fixture holds the original subprocess at the connector return while the
worker slot and Store execution lease are still held. A second signed run reaches the
capacity refusal during this interval. After cleanup, the test resumes that same probe
ID and checks the probe's returned child and its replay. The engine lifecycle regression
retains the checks for slot release and repeated cleanup within one coordinator instance.

The connector sends its explicit receipt after matching the delegated read. A test-only
observer records the decoded receipt with the actual run and effect IDs. Its transcript
spans the initial execution, cleanup and replay. The observer records a separate outcome
when confinement prevents delivery. The attemptless fixture removes only the original
zero-cost, zero-token launch bookkeeping from the private Store after capturing the
original effect and receipt. The same durable request is reopened, observed as ambiguous
without an attempt, and reconciled through the production Store API. The test checks the
original signed root and child headers, handoff grants, persisted outcomes and absence of
another connector invocation or attempt. The child-expiry case still exercises the exact
remaining root active-time boundary after replay.

### Reproducing the focused preflight

On a Linux host that supports the required Bubblewrap probe and has a Store scratch path
with trusted ownership, use Rust 1.88.0 and run the following from the candidate root.

```sh
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
export CARGO_NET_OFFLINE=true
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_BUILD_JOBS=8 CARGO_TERM_COLOR=never
ambiguity='binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
replay='binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo nextest run --workspace --locked --profile ci \
    --lib --bins --success-output immediate -E "$ambiguity"
python3 -I scripts/contract-inventory.py
cargo nextest run --workspace --locked --profile ci --lib --bins -E "$replay"
```

This exported Worker needed a private filesystem root with owned scratch for AFL Store
path admission. The following is the full `owned-root.sh` wrapper used for the records
below. Save it in private scratch and run it with Bash from the candidate root. Set
`RUSTUP_HOME` and `CARGO_HOME` to the installed toolchain and writable offline Cargo
cache paths. The latter can use a symlink to the registry cache at
`/home/lab/.cargo/registry`. Adjust the tool paths in the bind list to the host's
installation and put the corresponding Cargo and nextest directories on `PATH`.

```bash
#!/bin/bash
set -euo pipefail
if [[ $(id -u) != 0 ]]; then
    exec unshare --user --map-root-user --mount -- /bin/bash "$0" "$@"
fi
checkout=$PWD
root=$(mktemp -d /tmp/af-7b14-root.XXXXXX)
trap 'rm -rf --one-file-system -- "$root/scratch"' EXIT
mount --make-rprivate /
for path in /usr /etc/alternatives /proc /dev "$RUSTUP_HOME" "$CARGO_HOME" \
    /home/lab/.cargo/registry /home/lab/.cargo/bin /home/lab/.local/bin "$checkout"; do
    mkdir -p "$root$path"
    mount --rbind "$path" "$root$path"
done
for path in bin sbin lib lib64; do
    ln -s "usr/$path" "$root/$path"
done
mkdir -m 700 "$root/scratch"
/usr/sbin/chroot "$root" /usr/bin/env TMPDIR=/scratch /bin/bash -c 'cd "$1"; shift; exec "$@"' af-7b "$checkout" "$@"
```

### Complete corrected result inventory

The baseline is `3a81714ddaee5ffc1fd554df5183bfd13085c729`. The 7B13 inventory above
supplies the 44 inherited changed paths. This increment modifies the CLI execution test
adapter, its fixture runner and subrun cases, which are already in that inventory, and
adds one change note. The following digest hashes the 45 resulting mode, Git blob ID and
relative path records using the complete inventory procedure above. Only this evidence
file is excluded. This export has no Git metadata. The digest uses the files and modes
in the Worker tree, and the Git-based procedure above can verify the inventory against
the baseline and sealed candidate once both objects are available.

The captured rules file has SHA-256
`3cc330f9d4ffc75bcbcb799bcd6465e7ee136692dd1d1f83af2794bc8a877a3e`.
The request declared the different SHA-256
`ae28e2fbe6fd1de3a613aec6d83d75f87505daeed773a1bf29c5fb76aa4f7b65`.

```text
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun-wake.json
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun.json
.config/devrec/.devrec/fragments/tests-binaries-afl-engine-subrun.json
changelog.d/afl-installed-subrun-recovery.md
changelog.d/afl-local-subruns.md
changelog.d/afl-stage7b-recursive-subruns.md
changelog.d/afl-subrun-attemptless-ambiguity.md
changelog.d/afl-subrun-recovery-clocks.md
changelog.d/afl-subrun-recovery-proof.md
crates/af/src/lang/lifecycle.rs
crates/af/src/lang/lifecycle/decisions.rs
crates/af/src/lang/lifecycle/execution.rs
crates/af/src/lang/lifecycle/tests.rs
crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs
crates/af/tests/fixtures/afl-connector.c
crates/afl-engine/src/approval/mod.rs
crates/afl-engine/src/approval/requester.rs
crates/afl-engine/src/lib.rs
crates/afl-engine/src/publication/mod.rs
crates/afl-engine/src/reducer/effects.rs
crates/afl-engine/src/reducer/execution.rs
crates/afl-engine/src/reducer/mod.rs
crates/afl-engine/src/reducer/subruns.rs
crates/afl-engine/src/storage/mod.rs
crates/afl-engine/src/storage/path.rs
crates/afl-engine/src/storage/schema.rs
crates/afl-engine/src/subrun/local.rs
crates/afl-engine/src/subrun/mod.rs
crates/afl-engine/tests/approval.rs
crates/afl-engine/tests/approval/execution.rs
crates/afl-engine/tests/approval/fixture.rs
crates/afl-engine/tests/subrun.rs
crates/afl-ir/src/catalog.rs
crates/afl-ir/src/compiler.rs
crates/afl-ir/src/lib.rs
crates/afl-ir/src/model.rs
crates/afl-ir/src/steps.rs
crates/afl-ir/src/trust.rs
crates/afl-ir/tests/compiler.rs
crates/afl-lang/src/parser/mod.rs
docs/design/afl-v1/IMPLEMENTATION-PLAN.md
schemas/afl-local-subrun-admission-v1.json
schemas/afl-local-subrun-completion-v1.json
schemas/afl-local-subrun-v1.json
schemas/afl-local-subrun-wake-v1.json
result sha256: 64c87d558c979c2b2c2505685f737749a5848e69153c4401155243c384817904
```

### Observed checks on the corrected source

The contract inventory ran before the exact pinned-subrun replay. The exact pinned replay
matched one test and passed. The required ambiguity test matched one test and failed at
the confinement assertion before entering any of the eight cases. The direct Bubblewrap
probe failed while setting up loopback. The same probe inside the owned-root wrapper
failed to create a child namespace. The unsupported-host control reached all eight
combinations and exercised the original requests and probe admission through cleanup.
Its receipt lines record unavailability for the external dispatch. The required
confined connector evidence and the independent AF checks, reviews and evaluation
remain open for this candidate.

Two earlier focused runs caught fixture errors. The probe's active budget left no room
in its total budget for the declared waits and the compiler reported E0701. The next run
reached six combinations before revocation required the original host principal for
cleanup. The probe now leaves room for its waits. Revocation cleanup uses the original
principal and the probe reopens under its own unrevoked principal with the original
revocation still in force.

#### Contract inventory

```sh
python3 -I scripts/contract-inventory.py
```

- UTC start `2026-12-13T09:50:51.518852+00:00`
- UTC end `2026-12-13T09:50:52.002109+00:00`
- Exit status `0`

**stdout** had 2 lines and 123 bytes.
Full SHA-256 `1329b556f1c74f8ca7ca6f23c5d1067cd55048bdc2c9c2d5dc498341bea7fef0`.

```text
contract inventory: 857 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 0.433s
```

**stderr** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

#### Exact pinned subrun replay

```sh
bash /tmp/af-7b14-proof.5zAvRC/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins \
    -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
```

- UTC start `2026-12-13T09:50:52.020768+00:00`
- UTC end `2026-12-13T09:50:55.850042+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 8 lines and 515 bytes.
Full SHA-256 `2fd50368aac8443caaf620946a5a81dab8c11f910f3ce31fe16869ac35b210d8`.

```text
    Blocking waiting for file lock on build directory
    Finished `test` profile [unoptimized] target(s) in 3.00s
────────────
 Nextest run ID a0eb9e00-e034-4183-afa4-8822c78cc797 with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        PASS [   0.605s] (1/1) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
────────────
     Summary [   0.608s] 1 test run: 1 passed, 917 skipped
```

#### Direct confinement probe

```sh
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
```

- UTC start `2026-12-13T09:50:51.495192+00:00`
- UTC end `2026-12-13T09:50:51.497625+00:00`
- Exit status `1`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 lines and 80 bytes.
Full SHA-256 `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe`.

```text
bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted
```

#### Confinement probe inside the owned root

```sh
bash /tmp/af-7b14-proof.5zAvRC/owned-root.sh /usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
```

- UTC start `2026-12-13T09:44:19.949532+00:00`
- UTC end `2026-12-13T09:44:19.979291+00:00`
- Exit status `1`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 lines and 210 bytes.
Full SHA-256 `0cbac915c0ef2eecb93813c165d1a26c50c871d181752e5e55460df7989febef`.

```text
bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces. See <https://deb.li/bubblewrap> or <file:///usr/share/doc/bubblewrap/README.Debian.gz>.
```

#### Exact ambiguity test with confinement required

```sh
AF_REQUIRE_OVERLAY_CONFINEMENT=1 bash /tmp/af-7b14-proof.5zAvRC/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
```

- UTC start `2026-12-13T09:50:55.873368+00:00`
- UTC end `2026-12-13T09:50:56.229201+00:00`
- Exit status `100`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 27 lines and 1504 bytes.
Full SHA-256 `37da6181efdbc7b0c229e55078cc8901c924e102904fc02aba00956c8e6bd7d4`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.10s
────────────
 Nextest run ID 2f1bbaad-35e5-470a-a060-7b3e16763b4c with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        FAIL [   0.005s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... FAILED

    failures:

    failures:
        lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation

    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 917 filtered out; finished in 0.00s

  stderr ───

    thread 'lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation' panicked at crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs:230:5:
    assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
    note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

────────────
     Summary [   0.008s] 1 test run: 0 passed, 1 failed, 917 skipped
        FAIL [   0.005s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
error: test run failed
```

#### Supported cleanup checks on the unsupported host

```sh
bash /tmp/af-7b14-proof.5zAvRC/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E '(binary_id(af::bin/af) & (test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation) | test(=lang::lifecycle::tests::effects::subrun_cases::installed_subruns_bind_only_delegated_child_reads) | test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli))) | (binary_id(=afl-engine) & test(=approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens))'
```

- UTC start `2026-12-13T09:50:28.192451+00:00`
- UTC end `2026-12-13T09:50:49.297701+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 52 lines and 3172 bytes.
Full SHA-256 `5e6a01a1daa80faa42068ecb7983378fdc82657adb79f8352b3a810450d3eaf2`.

Final excerpt.

```text

        PASS [   1.413s] (3/4) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subruns_bind_only_delegated_child_reads
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subruns_bind_only_delegated_child_reads ... ok

    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 917 filtered out; finished in 1.40s


        PASS [   6.091s] (4/4) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... ok

    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 917 filtered out; finished in 6.09s

  stderr ───
    Cancellation, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Cancellation, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ParentExpiry, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ParentExpiry, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ChildExpiry, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ChildExpiry, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    Revocation, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Revocation, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0

────────────
     Summary [   6.093s] 4 tests run: 4 passed, 970 skipped
```

#### Exact ambiguity control without available confinement

```sh
bash /tmp/af-7b14-proof.5zAvRC/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
```

- UTC start `2026-12-13T09:51:20.084939+00:00`
- UTC end `2026-12-13T09:51:25.859095+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 24 lines and 1965 bytes.
Full SHA-256 `9b08254d43e2739ceaa8f5f1669ac62963beaa6414b9f99b4a179084eb7d223c`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.11s
────────────
 Nextest run ID be394815-b3aa-4881-9ea7-59d6a9a435f7 with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        PASS [   5.447s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... ok

    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 917 filtered out; finished in 5.44s

  stderr ───
    Cancellation, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Cancellation, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ParentExpiry, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ParentExpiry, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ChildExpiry, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ChildExpiry, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0
    Revocation, attemptless=false, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Revocation, attemptless=true, confined=false: occupied probe rejected, cleanup and replay passed, unavailable receipts=1, original attempts=0

────────────
     Summary [   5.450s] 1 test run: 1 passed, 917 skipped
```

## Same-coordinator recovery after 7B14

This Worker read the export associated with `ea138d809cb6`, identified in the
request as Snapshot
`sha256:3d9b640eb8687e9b9a5be9c7e33c67aefb69005c417c899d41fdabdca8368d2c`.
Native AF Task
`afl-v016-7b-codex-repair-13-fix-a4a2e256906a` finished `changes_requested`
on snapshot `4b46a8d923c9`. Kernel and Markdown passed in receipt
`b56f67384a06`. Both reviewers reported the same two proof gaps, and the evaluator
rejected the missing confined run. The request carried no findings payload
and the isolated Worker had no access to the original Task Store. The issue
summary provides the recorded dispositions.
[Review summary](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7670513812)

The installed CLI tests exercise the Store-wide lease between processes and
the signed CLI and connector path. The separate engine test reopens the same Store
on one constrained coordinator. An eligible probe hits the depth-zero limit
while the original leaf occupies the worker and its ancestors reserve return slots.
Both attempt histories keep the original read, request and child identities.
The first four combinations passed in the red run. Child expiry hit a duplicate
root admission when retrying on that same owner. The repair checks the original
binding and the reconstructed active clock before reusing slots, preserves the
immutable handoff on replay, and releases each settled descendant through the
same coordinator. The test accounts for 2,000 ms spent active before suspension,
confirms the remaining 8,000 ms after reopening and cleanup, and checks probe
admission and stable slot accounting after replay. The child-expiry root stays
authorized, uses the reclaimed worker for its sibling and releases its own slot
on successful completion.

The confinement probes still fail in this Worker. The exact required ambiguity
test stops before the eight cases. The supported fallback execution covers
installed cleanup and replay with the explicit confinement-unavailable outcome.
The confined receipt proof and independent native gates, reviews and evaluator
remain open. Use the wrapper above for the recorded owned-root commands, with
the same pinned Rust and Cargo settings.

The baseline is `3a81714ddaee5ffc1fd554df5183bfd13085c729`. The complete list
below uses the 45 paths from the prior export. This increment edits six paths
in that list plus this evidence file. The result SHA-256 uses the ordered Git
mode, blob ID and relative path records described above, excluding only this
evidence file. This export has no Git history. The sealed checkout comparison
can independently verify the path list and digest against the baseline.

```text
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun-wake.json
.config/devrec/.devrec/fragments/docs-own-afl-local-subrun.json
.config/devrec/.devrec/fragments/tests-binaries-afl-engine-subrun.json
changelog.d/afl-installed-subrun-recovery.md
changelog.d/afl-local-subruns.md
changelog.d/afl-stage7b-recursive-subruns.md
changelog.d/afl-subrun-attemptless-ambiguity.md
changelog.d/afl-subrun-recovery-clocks.md
changelog.d/afl-subrun-recovery-proof.md
crates/af/src/lang/lifecycle.rs
crates/af/src/lang/lifecycle/decisions.rs
crates/af/src/lang/lifecycle/execution.rs
crates/af/src/lang/lifecycle/tests.rs
crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs
crates/af/tests/fixtures/afl-connector.c
crates/afl-engine/src/approval/mod.rs
crates/afl-engine/src/approval/requester.rs
crates/afl-engine/src/lib.rs
crates/afl-engine/src/publication/mod.rs
crates/afl-engine/src/reducer/effects.rs
crates/afl-engine/src/reducer/execution.rs
crates/afl-engine/src/reducer/mod.rs
crates/afl-engine/src/reducer/subruns.rs
crates/afl-engine/src/storage/mod.rs
crates/afl-engine/src/storage/path.rs
crates/afl-engine/src/storage/schema.rs
crates/afl-engine/src/subrun/local.rs
crates/afl-engine/src/subrun/mod.rs
crates/afl-engine/tests/approval.rs
crates/afl-engine/tests/approval/execution.rs
crates/afl-engine/tests/approval/fixture.rs
crates/afl-engine/tests/subrun.rs
crates/afl-ir/src/catalog.rs
crates/afl-ir/src/compiler.rs
crates/afl-ir/src/lib.rs
crates/afl-ir/src/model.rs
crates/afl-ir/src/steps.rs
crates/afl-ir/src/trust.rs
crates/afl-ir/tests/compiler.rs
crates/afl-lang/src/parser/mod.rs
docs/design/afl-v1/IMPLEMENTATION-PLAN.md
schemas/afl-local-subrun-admission-v1.json
schemas/afl-local-subrun-completion-v1.json
schemas/afl-local-subrun-v1.json
schemas/afl-local-subrun-wake-v1.json
result sha256: 0b76e9e4798e3d902154dc44d76898468abb76e2cef9d653d8dba28a372c9dce
```

### Engine regression before the product fix

```sh
bash /tmp/af-7b15.oIb6Gy/owned-root.sh \
    "$PWD/target/debug/deps/afl_engine-fa39db625aaae085" --exact --nocapture \
    approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens
```

- UTC start `2026-12-13T11:07:05.893965766+00:00`
- UTC end `2026-12-13T11:07:10.836121772+00:00`
- Exit status `101`

**stdout** had 11 lines and 321 bytes.
Full SHA-256 `5983bc7ee43b025c090df490a3f7a3b0419508ee717aa094a4d6cbfe271b8e5e`.

```text

running 1 test
test approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens ... FAILED

failures:

failures:
    approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 55 filtered out; finished in 4.82s

```

**stderr** had 8 lines and 1115 bytes.
Full SHA-256 `969768207333586cd966590e914e84e558d9951cb82805ef45a775ac21c13f31`.

```text
subrun-still-cancelled, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
subrun-still-cancelled, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
elapsed, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
elapsed, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms

thread 'approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens' panicked at crates/afl-engine/src/../tests/approval/execution.rs:698:13:
subrun-child-expired: Err(Subrun(DuplicateRun("run_reference")))
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
```

### Exact same-coordinator lifecycle regression

```sh
bash /tmp/af-7b15.oIb6Gy/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E 'package(afl-engine) & test(=approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens)'
```

- UTC start `2026-12-13T11:08:06.047870313+00:00`
- UTC end `2026-12-13T11:09:16.539444577+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 25 lines and 2435 bytes.
Full SHA-256 `8d3c71b630d6ffc833b8f128e37c411475dc1819c134b2cfc3f09e488af8cc51`.

```text
    Blocking waiting for file lock on build directory
    Finished `test` profile [unoptimized] target(s) in 1m 03s
────────────
 Nextest run ID 938d4b4f-5479-4860-b5db-7f960aab5b67 with nextest profile: ci
    Starting 1 test across 1 binary (55 tests and 31 binaries skipped)
        PASS [   6.397s] (1/1) afl-engine approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens
  stdout ───

    running 1 test
    test approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens ... ok

    test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 55 filtered out; finished in 6.39s

  stderr ───
    subrun-still-cancelled, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-still-cancelled, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    elapsed, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    elapsed, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    subrun-child-expired, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-child-expired, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    subrun-revoked, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-revoked, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms

────────────
     Summary [   6.400s] 1 test run: 1 passed, 55 skipped
```

### Direct confinement probe

```sh
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
```

- UTC start `2026-12-13T11:09:31.887845261+00:00`
- UTC end `2026-12-13T11:09:31.912651357+00:00`
- Exit status `1`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 lines and 80 bytes.
Full SHA-256 `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe`.

```text
bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted
```

### Confinement probe inside the owned root

```sh
bash /tmp/af-7b15.oIb6Gy/owned-root.sh /usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
```

- UTC start `2026-12-13T11:09:31.924897352+00:00`
- UTC end `2026-12-13T11:09:32.122824748+00:00`
- Exit status `1`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 lines and 210 bytes.
Full SHA-256 `0cbac915c0ef2eecb93813c165d1a26c50c871d181752e5e55460df7989febef`.

```text
bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces. See <https://deb.li/bubblewrap> or <file:///usr/share/doc/bubblewrap/README.Debian.gz>.
```

### Exact installed ambiguity with confinement required

```sh
env AF_REQUIRE_OVERLAY_CONFINEMENT=1 bash /tmp/af-7b15.oIb6Gy/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
```

- UTC start `2026-12-13T11:09:32.133246351+00:00`
- UTC end `2026-12-13T11:11:36.415756358+00:00`
- Exit status `100`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 30 lines and 1769 bytes.
Full SHA-256 `792fb5eb2d007cf7b0d62bf5b2f4eb58102ece07afb63000417715cd1ec9a22f`.

```text
    Blocking waiting for file lock on build directory
   Compiling afl-engine v0.15.4 (/home/lab/.afl-rc1-worker-tmp/af-sandbox-2959491-5Yg64W/tree/crates/afl-engine)
   Compiling af v0.15.4 (/home/lab/.afl-rc1-worker-tmp/af-sandbox-2959491-5Yg64W/tree/crates/af)
    Finished `test` profile [unoptimized] target(s) in 2m 03s
────────────
 Nextest run ID c3513c91-ff4e-4cda-bb32-f90d92d4f7ea with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        FAIL [   0.006s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
  stdout ───

    running 1 test
    test lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation ... FAILED

    failures:

    failures:
        lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation

    test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 917 filtered out; finished in 0.00s

  stderr ───

    thread 'lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation' panicked at crates/af/src/lang/lifecycle/tests/effects/subrun_cases.rs:230:5:
    assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
    note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

────────────
     Summary [   0.008s] 1 test run: 0 passed, 1 failed, 917 skipped
        FAIL [   0.006s] (1/1) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
error: test run failed
```

### Contract inventory

```sh
python3 -I scripts/contract-inventory.py
```

- UTC start `2026-12-13T11:11:36.416885430+00:00`
- UTC end `2026-12-13T11:11:43.044171644+00:00`
- Exit status `0`

**stdout** had 2 lines and 123 bytes.
Full SHA-256 `3d2820fc083c227b20607b3f2a007e4c2835dd53eaeac55b7bdae0162e4ce643`.

```text
contract inventory: 857 schemas, 35 families; ownership and references valid
inventory warm/build-independent wall: 6.572s
```

**stderr** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

### Exact pinned subrun CLI replay

```sh
bash /tmp/af-7b15.oIb6Gy/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins \
    -E 'binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
```

- UTC start `2026-12-13T11:11:43.045810164+00:00`
- UTC end `2026-12-13T11:11:43.947073581+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 7 lines and 461 bytes.
Full SHA-256 `a3f16ef427cd8edb2b49d13932dcdcd3d0440c3e3ca0b82c486dedc9b0834e30`.

```text
    Finished `test` profile [unoptimized] target(s) in 0.11s
────────────
 Nextest run ID 007199c1-ea75-4f19-94e5-e6167f5a7fa3 with nextest profile: ci
    Starting 1 test across 1 binary (917 tests and 31 binaries skipped)
        PASS [   0.523s] (1/1) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
────────────
     Summary [   0.525s] 1 test run: 1 passed, 917 skipped
```

### Filtered engine and installed CLI controls

```sh
bash /tmp/af-7b15.oIb6Gy/owned-root.sh cargo nextest run --workspace --locked --profile ci --lib --bins --success-output immediate \
    -E '(package(afl-engine) & (test(/^approval_execution::subrun_/) | test(/^subrun::local::/))) | (binary_id(af::bin/af) & (test(/^lang::lifecycle::tests::effects::subrun_cases::/) | test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)))'
```

- UTC start `2026-12-13T11:11:43.965634158+00:00`
- UTC end `2026-12-13T11:11:50.719678143+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 141 lines and 8117 bytes.
Full SHA-256 `41f1b07df2ef984687faade1d8b0350403c6c3517e83b33c720d017d1327276e`.

```text
 Nextest run ID d65ae7b2-eaaf-4ac8-8c34-2f35afbda101 with nextest profile: ci
    Starting 13 tests across 2 binaries (961 tests and 30 binaries skipped)
        PASS [   0.142s] ( 1/13) afl-engine approval_execution::subrun_cancellation_preserves_uncertain_dispatch_for_replay
        PASS [   0.077s] ( 2/13) afl-engine approval_execution::subrun_cancelled_after_last_frame_settles_descendants_as_cancelled
        PASS [   0.777s] ( 3/13) af::bin/af lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
        PASS [   0.151s] ( 4/13) afl-engine approval_execution::subrun_resume_charges_unsuspended_time_against_active_allowance
        PASS [   0.086s] ( 5/13) afl-engine approval_execution::subrun_resume_excludes_nested_suspension_from_active_time
        PASS [   0.126s] ( 6/13) afl-engine approval_execution::subrun_resume_reaps_orphan_when_parent_expires
        PASS [   0.017s] ( 7/13) afl-engine subrun::local::tests::cleanup_keeps_a_claimed_launch_and_settles_safe_reservations
        PASS [   0.025s] ( 8/13) afl-engine subrun::local::tests::cleanup_keeps_ambiguous_effects_without_attempts_across_reopens
        PASS [   0.006s] ( 9/13) afl-engine subrun::local::tests::durable_handoff_rejects_invalid_child_identity
        PASS [   0.028s] (10/13) afl-engine subrun::local::tests::suspended_tree_recovers_original_admission_and_reaps_pending_descendants
        PASS [   1.918s] (11/13) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subruns_bind_only_delegated_child_reads
        PASS [   2.074s] (12/13) afl-engine approval_execution::subrun_cleanup_preserves_uncertain_grandchild_across_reopens
    subrun-still-cancelled, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-still-cancelled, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    elapsed, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    elapsed, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    subrun-child-expired, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-child-expired, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
    subrun-revoked, attemptless=false: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=1, child active allowance=8000 ms
    subrun-revoked, attemptless=true: same owner refused the probe during occupancy and admitted it after cleanup; replay stable, original dispatches=1, original attempts=0, child active allowance=8000 ms
        PASS [   6.468s] (13/13) af::bin/af lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
    Cancellation, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Cancellation, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ParentExpiry, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ParentExpiry, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ChildExpiry, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ChildExpiry, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    Revocation, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Revocation, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
     Summary [   6.470s] 13 tests run: 13 passed, 961 skipped
```

### Workspace Clippy

```sh
cargo clippy --workspace --all-targets -- -D warnings
```

- UTC start `2026-12-13T11:12:24.860800188+00:00`
- UTC end `2026-12-13T11:12:25.056555253+00:00`
- Exit status `0`

**stdout** had 0 lines and 0 bytes.
Full SHA-256 `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

The stream was empty.

**stderr** had 1 lines and 60 bytes.
Full SHA-256 `fcce12e8e9a3743502ec98eb1888a43a32489c10219b715f931aa40675ed5311`.

```text
    Finished `dev` profile [unoptimized] target(s) in 0.13s
```

## Same-coordinator continuation repair

The prior `changes_requested` verdict for `a42faa2623e0` and its independent task-605
confinement proof apply to that earlier source.
[Review and reproducer](https://github.com/PakhomovAlexander/afactory/issues/1377#issuecomment-7671740918)

This increment starts from Snapshot
`sha256:c670ffd853f1a3f2b5bedd2ee4fb543f8fe400d79bb28d61efa2c215c4ac986f`.
The changed sources, in path order, are listed below. The delta digest excludes this evidence
file. To reproduce it, concatenate Python `difflib.diff_bytes(difflib.unified_diff, ...)` output
for these paths in order, using the captured and final bytes split with
`splitlines(keepends=True)`. Use `a/<path>` and `b/<path>` as labels, with an empty input
and `/dev/null` as the first label for the new change note. Hash the concatenated diff
with SHA-256.

```text
d5d2839f9e7249bd458488e7da4b9e7383c5cc6ec9578f4ab28717ce5c776542  changelog.d/afl-local-subrun-continuation.md
18df1cea2280d4fd7e2e887d8b9489d053e8d4b748473a4c41a776dd7c4079d2  crates/afl-engine/src/subrun/local.rs
captured local.rs sha256 ec253da1dc4285bedc6843ede0f453705c49feb674dd26c9801bb1e3a43a29dc
delta sha256 e8c4b7c52a7ac0037888d57918a22d34010b935666d4389f9074566af7bda44b
```

### Commands and receipts

The checks used Rust 1.88.0, nextest 0.9.132, the checkout's `target/` and an offline Cargo
cache. `/tmp/af-1377-owned-root.sh` uses the private user and mount namespace and owned
scratch described in the earlier wrapper. It binds the writable offline Cargo cache as a
whole, and uses `/scratch` as `TMPDIR`. The logs below combine stdout and stderr.

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
python3 -I scripts/contract-inventory.py
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
bash /tmp/af-1377-owned-root.sh /usr/bin/bwrap --unshare-all --unshare-user \
    --disable-userns --ro-bind / / -- /usr/bin/true
focused='(binary_id(=afl-engine) & (test(/^subrun::local::tests::/) | test(/^approval_execution::subrun_/))) | binary_id(afl-engine::subrun)'
pinned='binary_id(af::bin/af) & test(=lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli)'
confined='binary_id(af::bin/af) & test(=lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation)'
bash /tmp/af-1377-owned-root.sh cargo nextest run --workspace --locked --profile ci \
    --lib --test subrun -E "$focused"
bash /tmp/af-1377-owned-root.sh cargo nextest run --workspace --locked --profile ci \
    --bin af -E "$pinned"
env AF_REQUIRE_OVERLAY_CONFINEMENT=1 bash /tmp/af-1377-owned-root.sh cargo nextest run \
    --workspace --locked --profile ci --bin af --success-output immediate -E "$confined"
bash /tmp/af-1377-owned-root.sh cargo nextest run --workspace --locked --profile ci \
    --bin af --success-output immediate -E "$confined"
cargo nextest run --workspace --locked --profile ci --lib --test subrun -E "$focused"
cargo nextest run --workspace --locked --profile ci --bin af -E "$pinned"
env AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo nextest run --workspace --locked --profile ci \
    --bin af --success-output immediate -E "$confined"
```

| Check | UTC start | UTC end | Exit | Combined log SHA-256 |
| --- | --- | --- | --- | --- |
| Format | `2026-12-13T17:35:52.458163788Z` | `2026-12-13T17:36:04.907163265Z` | 0 | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` |
| Clippy | `2026-12-13T17:35:13.270727591Z` | `2026-12-13T17:38:12.436596479Z` | 0 | `39b2efbf1f642da48e0662a05a2e68476e3077c8988240cfd3edfdf995b2d2c4` |
| Contract inventory | `2026-12-13T17:37:35.137172782Z` | `2026-12-13T17:37:36.329475986Z` | 0 | `f52bec084aad845e07514d14e4e654ad126709d83ef5f3204e266cb97df62dbb` |
| Direct confinement probe | `2026-12-13T17:35:30.858685048Z` | `2026-12-13T17:35:30.860834884Z` | 1 | `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe` |
| Owned-root confinement probe | `2026-12-13T17:37:35.089788412Z` | `2026-12-13T17:37:35.134556425Z` | 1 | `0cbac915c0ef2eecb93813c165d1a26c50c871d181752e5e55460df7989febef` |
| Focused replay and capacity | `2026-12-13T17:37:56.698241841Z` | `2026-12-13T17:46:53.865680078Z` | 0 | `82dc79beeddb1f5583732f74764b0a23d806b4231e6030a78ac88d68b501e991` |
| Exact pinned replay | `2026-12-13T17:46:53.868589460Z` | `2026-12-13T17:51:35.869848979Z` | 0 | `fc69ec616cc9f058530444414701474c89711f27f2e8efc3fdad9c12a6e6ff9f` |
| Mandatory installed ambiguity | `2026-12-13T17:51:35.872679322Z` | `2026-12-13T17:51:36.174604546Z` | 100 | `27b0e49df8981db65b6c370d470536f5e2ed3401463101f1e6094de881694207` |
| Confinement-unavailable control | `2026-12-13T17:51:36.177457282Z` | `2026-12-13T17:51:42.128428593Z` | 0 | `88a1879d06b13a41ec703e4a2a13498e8991802aa66343b7f24303feb933dc4a` |
| Direct focused replay | `2026-12-13T17:38:12.439901501Z` | `2026-12-13T17:46:50.918960166Z` | 100 | `b4ea35a2d5d3365ef27cf58c3065d3bc919b50a14ef871aa3d93f02b417d6086` |
| Direct exact pinned replay | `2026-12-13T17:46:50.930628861Z` | `2026-12-13T17:51:35.046692377Z` | 100 | `c48360448917f1d10fe08d93ab9ea902a549697592ac9c9f9f192ed56f7a4983` |
| Direct mandatory installed ambiguity | `2026-12-13T17:51:35.068726990Z` | `2026-12-13T17:51:35.673300402Z` | 100 | `9210deb8c915a668e3b3e66f0dce37f722e4afc1f183ee50af84321f64f9b468` |

```text
Contract inventory
contract inventory: 858 schemas, 35 families; ownership and references valid
Direct confinement probe
bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted
Owned-root confinement probe
bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces. See <https://deb.li/bubblewrap> or <file:///usr/share/doc/bubblewrap/README.Debian.gz>.
Focused replay and capacity
     Summary [   3.756s] 21 tests run: 21 passed, 50 skipped
Exact pinned replay
     Summary [   0.944s] 1 test run: 1 passed, 924 skipped
Mandatory installed ambiguity
    assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
     Summary [   0.008s] 1 test run: 0 passed, 1 failed, 924 skipped
Confinement-unavailable control
    Cancellation, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Cancellation, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ParentExpiry, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ParentExpiry, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    ChildExpiry, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    ChildExpiry, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
    Revocation, attemptless=false, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=1
    Revocation, attemptless=true, confined=false: Store lease refused concurrent CLI, cleanup and replay passed, unavailable receipts=1, original attempts=0
     Summary [   5.656s] 1 test run: 1 passed, 924 skipped
Direct focused replay
     Summary [   0.505s] 21 tests run: 14 passed, 7 failed, 50 skipped
Direct exact pinned replay
     Summary [   0.265s] 1 test run: 0 passed, 1 failed, 924 skipped
Direct mandatory installed ambiguity
    assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
     Summary [   0.011s] 1 test run: 0 passed, 1 failed, 924 skipped
```

Without the owned scratch root, seven focused tests and the pinned replay failed because
the sandbox's filesystem root has an unmapped owner. Both selections passed with the private
owned root and the production Store ownership checks in force.

The two confinement probes failed at Linux namespace setup. The mandatory installed case
reached zero of eight variants. The confinement-unavailable control is diagnostic evidence
for the cleanup and replay path on this source. The required confined connector receipt proof
remains open.

## Bounded confinement proof retry

The bounded Worker received Snapshot
`sha256:f3aea7d0be9a3c7a6887f15662174c03b87de17b3d6c76d7f2e439b9b161aedf`.
Only this evidence file was edited during the retry. The earlier failed proof and the
`changes_requested` verdict for `a42faa2623e0` remain in the record.

The exported source tree, excluding this evidence file, has manifest SHA-256
`b13369355158f72a2f1f902718cef324519c7f41dbc96b0ea7351993875bb959`.
To reproduce it from the root of the Worker export, run the following. It hashes each
file's contents or symlink target and includes its executable mode in the manifest.
Root checkout metadata and build outputs are excluded.

```python
import hashlib
import json
import os
from pathlib import Path

excluded = {".git", "target", "docs/design/afl-v1/stage-7b-preflight-evidence.md"}
manifest = hashlib.sha256()
for root, dirs, files in os.walk("."):
    dirs[:] = [d for d in dirs if (Path(root) / d).as_posix() not in excluded]
    entries = files + [d for d in dirs if (Path(root) / d).is_symlink()]
    for name in sorted(entries):
        path = Path(root) / name
        if path.as_posix() in excluded:
            continue
        if path.is_symlink():
            mode, data = "120000", os.fsencode(os.readlink(path))
        else:
            mode = "100755" if path.stat().st_mode & 0o111 else "100644"
            data = path.read_bytes()
        row = [path.as_posix(), mode, hashlib.sha256(data).hexdigest()]
        manifest.update((json.dumps(row, ensure_ascii=True) + "\n").encode())
    dirs.sort()
print(manifest.hexdigest())
```

### Commands

Cargo used the pinned Rust 1.88.0 toolchain, the offline registry at
`/home/lab/.cargo`, and the checkout's `target/`. Logs combine stdout and stderr.

```sh
/usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
bash /tmp/af-1377-repair.UWIupv/owned-root.sh \
    /usr/bin/bwrap --unshare-all --unshare-user --disable-userns --ro-bind / / -- /usr/bin/true
env AF_REQUIRE_OVERLAY_CONFINEMENT=1 cargo test --locked --offline --no-fail-fast \
    -p af --bin af -- --exact --nocapture --test-threads=1 \
    lang::lifecycle::tests::effects::subrun_cases::installed_subrun_ambiguity_survives_cleanup_and_reconciliation
cargo test --locked --offline --no-fail-fast -p afl-engine --lib \
    subrun::local::tests::replay_ -- --nocapture
python3 -I scripts/contract-inventory.py
cargo test --locked --offline --no-fail-fast -p af --bin af -- \
    --exact --nocapture --test-threads=1 lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
bash /tmp/af-1377-repair.UWIupv/owned-root.sh target/debug/deps/af-d909a65d1049e1df \
    --exact --nocapture --test-threads=1 \
    lang::lifecycle::tests::pinned_subrun_executes_and_replays_through_the_cli
```

The private-root wrapper uses `unshare --user --map-root-user --mount` with
read-only bind mounts for `/usr`, `/etc/alternatives`, `/proc`, `/dev`, and the
checkout. It creates an owned scratch directory as `TMPDIR` and executes the supplied
command after `chroot`. The confinement probe uses the same Bubblewrap arguments in
both environments.

### Receipts

| Check | UTC start | UTC end | Exit | Combined log SHA-256 |
| --- | --- | --- | --- | --- |
| Direct confinement probe | `2026-12-13T18:31:18.521311661Z` | `2026-12-13T18:31:18.534148385Z` | 1 | `31c2cb0dffdeb9049fa2269e24af62df15e4161d4f752a648faf9630259725fe` |
| Private-root confinement probe | `2026-12-13T18:34:14.399555963Z` | `2026-12-13T18:34:14.453242667Z` | 1 | `0cbac915c0ef2eecb93813c165d1a26c50c871d181752e5e55460df7989febef` |
| Exact installed ambiguity | `2026-12-13T18:31:18.522060109Z` | `2026-12-13T18:38:59.252722531Z` | 101 | `7d71d5d3d430eda45722542b9c309b9ca7e7183d4420bd8eb82f2d7d9adff083` |
| Focused coordinator replay | `2026-12-13T18:31:56.525292872Z` | `2026-12-13T18:41:10.215188813Z` | 0 | `ba63613a47a4d08c90cc4766c63ee68da1592b46af24b7539cbc19b521eebe7e` |
| Contract inventory | `2026-12-13T18:31:18.521677218Z` | `2026-12-13T18:31:44.156172212Z` | 0 | `834dc78df26bbdc521b32531d25e2e71666e687cc13565572d5f4e81f650b268` |
| Exact pinned CLI replay | `2026-12-13T18:31:56.525685022Z` | `2026-12-13T18:41:10.432297799Z` | 101 | `f631785c8f3ac3a0673e7466e35d417b2ae90283ae31afd7a9b40cf2a6725aa2` |
| Private-root exact pinned CLI replay | `2026-12-13T18:41:12.975880008Z` | `2026-12-13T18:41:13.651999601Z` | 0 | `0ce75856fae8a1813cf67528aba557ba891fe99490a8bbc60e19e1dba083451d` |

```text
Direct confinement probe
bwrap: loopback: Failed to create NETLINK_ROUTE socket: Operation not permitted

Private-root confinement probe
bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces. See <https://deb.li/bubblewrap> or <file:///usr/share/doc/bubblewrap/README.Debian.gz>.

Exact installed ambiguity
assertion failed: available || std::env::var_os("AF_REQUIRE_OVERLAY_CONFINEMENT").is_none()
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 924 filtered out; finished in 0.00s

Focused coordinator replay
test subrun::local::tests::replay_reconciled_leaf_fresh_coordinator ... ok
test subrun::local::tests::replay_reconciled_leaf_same_coordinator ... ok
test subrun::local::tests::replay_settled_child_fresh_coordinator ... ok
test subrun::local::tests::replay_settled_child_same_coordinator ... ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 60 filtered out; finished in 0.03s

Contract inventory
contract inventory: 858 schemas, 35 families; ownership and references valid

Exact pinned CLI replay
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 924 filtered out; finished in 0.14s

Private-root exact pinned CLI replay
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 924 filtered out; finished in 0.64s
```

The four coordinator regressions passed. They verified rejection of inconsistent
completion and refusal to settle a leaf while its read was unresolved. Contract
inventory validated 858 schemas in 35 families. The direct pinned CLI replay failed
the private Store ownership check in this Worker's root. The same test executable
passed the exact case once, with zero ignored,
inside the private root and with the production ownership checks in force.

The mandatory installed case failed at the confinement assertion before exercising any
of the eight variants. Both Bubblewrap probes failed at namespace setup. This
infrastructure failure leaves the required one-pass, eight-variant proof open on this
source.
