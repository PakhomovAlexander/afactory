# AFL offline compiler

Use a directory for each workflow and its lock. The review quickstart can be
scaffolded and checked without a Provider, Store, or network connection.

```sh
af lang init quick_pr_check.afl --from @af/review/quick_pr_check
af lang validate --opt=none quick_pr_check.afl
af lang test quick_pr_check.afl.sim.json
af lang dev quick_pr_check.afl
```

`init` writes the workflow, its strict simulation fixture, `afl.lock`, and the
policy, environment, and illustrative trust templates. `test` verifies the source
and runs with the fixture's mocks. `dev` runs the neighboring suite at seed 1.
These commands work in an empty directory with no AF Store or Provider.

Run `af help lang --json` for the generated command reference and file effects.
Run `af lang help` for the seven offline verifier gates and feature availability.
`af lang help hook --json` lists hook events and filters with their availability in the
[help contract](../../schemas/afl-help-v1.json).
`af lang explain E0506 --json` describes an authority diagnostic using the
[explanation contract](../../schemas/afl-explain-v1.json).

```sh
af lang compile quick_pr_check.afl > quick_pr_check.ir.json
af lang check --json quick_pr_check.ir.json
af lang validate quick_pr_check.ir.json
```

`check` and `validate` accept `.afl` source or the complete `.ir.json`
document written by `compile`. For a compiled document, they check the IR and
source digests, resolve the bound package closure, rerun the same static
verifier on the embedded source, and compare the complete lowered IR and
source spans. With built-in packages, the document can be checked by itself
from a fresh directory, including for `on_tick` and `on_diff` monitors.
For local packages, carry the original relative package
tree alongside the document. The original source file, lock file, and AF Store
are unnecessary for this check. All three commands accept flags on either side
of the input path. The optimizer defaults to `none`.
Deferred optimizer modes, bundle validation, pool fit and validation writes
report `E0901`. `check` has no `--write` option.

You can initialize an existing directory. If any of the six output paths
already exists, initialization refuses before writing. Each staged file is
published without overwriting a concurrent destination. A concurrent conflict
or I/O failure during publication can leave earlier files in place.

## Workflow hooks and time bounds

Workflow hooks support `on_step_start`, `on_step_complete`, `on_error`,
`on_decision_requested`, `on_budget_threshold`, and `on_exhaust`. A declaration registers
when execution reaches it and stays active within the containing block. A
hook uses the values in scope at registration.
The first four events accept an empty filter, a Boolean expression, or
`target: NAME`. A decision target identifies a unique decision.
A budget hook accepts a Boolean expression over the reserved and settled
percentage, such as `percent >= 90`. With an empty filter it uses the
configured budget threshold or the cost ceiling by default. Each budget hook
fires at most once. An `on_exhaust` hook runs when a monitor exhausts its bound.
It accepts an empty filter, a Boolean expression, or `target: NAME` naming a monitor.
Hooks do not trigger other hooks.

Gate 6 accounts for hook calls and agent attempts. It conservatively charges
step hooks for every possible step, including steps in bounded loops and
parallel arms. A hook targeting a decision outside loops contributes at most
one invocation.
Hook bodies cannot wait for a decision. Workflows with zero verified time
and agent attempts may omit `limits`. `on_drain` and `on_timeout` remain
deferred with diagnostic `E0901`.

## Locks and local packages

`pkg lock` rebuilds the workflow's adjacent `afl.lock` atomically after
resolving the inputs. The [lock schema](../../schemas/afl-lock-v1.json) records
the exact source digest, import bindings, and resolved packages. It includes
the installed compiler catalog, which supplies explicit package signatures and
implicit types and agent operations. Built-in selectors are
`@af/calendar@1`, `@af/git@1`, `@af/github@2`, `@af/ledger@1`, `@af/media@1`,
`@af/podcast@1`, `@af/release@1`, `@af/review@1`, `@ext/issue_sync_ref@1`,
`@std/agent@1`, `@std/exec@1`, `@std/notify@1`, and `@std/types@1`.

Use `import "./vendor/sample/afl-package.toml" as sample` for a file import,
or `import "@ext/sample@1" as sample` to select the exact version at
`packages/sample/1/afl-package.toml`. This is an example of a local
[package descriptor](../../schemas/afl-package-v2.json) for a workflow that
selects `tool_contract "afl.tools/1"`.

```toml
schema = "afl-package/2"
package = "@ext/sample@1"
tool_contract = "afl.tools/1"
imports = ["@std/types@1", "./nested/afl-package.toml"]
```

Every local descriptor in the import closure must match the workflow's
tool contract. A workflow without a selector uses
[package descriptors at version 1](../../schemas/afl-package-v1.json), which
omit `tool_contract`. Its agent calls have zero callable tools.

A workflow anchors file imports at its containing directory. A descriptor
anchors its relative imports and artifacts at its own directory. Direct and
transitive exact `@ext` selectors resolve from the workflow directory.
This includes `@ext/issue_sync_ref@1`, whose operation signatures are known to
the compiler. Its descriptor and declared files supply the package lock identity. Paths may
descend into regular directories. Absolute paths, parent traversal, and
symlinks below the workflow directory are refused. Imports resolve on both
macOS and Linux through directory descriptors. Local packages declare closure
inputs and supply no executable operations in this CLI.

`[[artifacts]]` entries bind a descriptor-relative `path` and a
`sha256:<lowercase-hex>` digest. Tagged `[[targets]]` entries bind Python,
Rust, or WASI artifact digests. Target CAS objects live beside the descriptor
under `cas/<hex>`. The loader verifies the bytes of every required artifact,
including targets for other platforms. Changing the working directory or
relocating the entire workflow directory preserves lock identity. Changing
source bytes or moving a package within the directory invalidates the lock.

The closure digest is SHA-256 over `afl-lock/1`, an LF, and the compact JSON
serialization of `closure` in writer field order. Imports and dependencies
are sorted lexically. Packages are sorted by selector. Artifacts are sorted
by path and targets by their tagged platform identity. Source file names and
absolute host paths are excluded. Generate the lock again after an intentional
source or package change. Changes to the compiler's bundled catalog, step
signatures, or agent tool definitions also invalidate the bundled package
digests. Use the compiler that will check the workflow to regenerate its
adjacent lock with `af lang pkg lock workflow.afl`. Source with built-in imports
alone can be checked without a lock. Local imports require one. When one exists, `check`,
`validate`, `compile`, `test`, and `dev` verify it. Pin consumers can use the same loader
with a required closure digest from authenticated Pin data.

## Policy and environment

`check`, `validate`, and `compile` use the same static verifier. They
leave workflow references symbolic and accept optional configuration for
offline validation. For recognized Stage 1 deferrals, the commands skip
local package lookup when no lock exists. After validating any existing
lock and supplied configuration, the static verifier reports `E0901`.
Supported workflows with local imports require their packages and a matching lock.

```sh
af lang check quick_pr_check.afl \
  --policy afl-policy.example.toml \
  --env afl.env.example.toml
```

The frozen language design at `1c524b83f` assigns the first policy wire identity
`afl/policy@9`. The AF v0.15.3 release commit
`b8e1b92a56ffb6e3a066fb3934c55b58c0d5647a` predates the
[policy schema](../../schemas/afl-policy-v9.json). The version-9 shape in
the RC1 worktree is the initial policy contract. The schema checks the
document shape and integer representation. The verifier requires each integer
key to name a bounded integer declared by the workflow, with a value inside its
declared range.

The generated quickstart accepts the full `afl-policy.example.toml`. For
the reference workflows, make two copies of that file and keep the shared
allowlists. In `issue-policy.toml`, keep `max_dev_rounds = 3` and delete
`max_research_experiments`. In `research-policy.toml`, keep
`max_research_experiments = 6` and delete `max_dev_rounds`.

```sh
af lang validate af-dev-issue.afl --policy issue-policy.toml
af lang compile af-dev-issue.afl --policy issue-policy.toml > af-dev-issue.ir.json
af lang validate af-dev-issue.ir.json --policy issue-policy.toml
af lang validate autoresearch.afl --policy research-policy.toml
```

Each reference workflow refuses the other workflow's integer. The issue
workflow also refuses `max_dev_rounds = 4`, and the research workflow
refuses `max_research_experiments = 12`. With the scoped value of 6, the full
research blueprint passes policy admission and reaches `E0901` for deferred
language features. The same declaration can be checked in portable IR when
used in an RC1 workflow.

The [environment](../../schemas/afl-env-v1.json) describes operational
bindings without resolving credentials. Clock slew and pool lane limits are
unsigned 32-bit integers, and the pool shared-memory limit is an unsigned
64-bit integer. Pool fingerprints, individual placement labels, and supplied
target overrides must be nonempty. CAS roots use slash-separated relative
paths with nonempty components and disallow `.`, `..`, backslashes, colons,
and NUL characters. Owners and package constraints
remain symbolic until supplied through an authenticated `afl-trust/1`
document.

Pass `--trust FILE` to any of the three commands to apply concrete trust. A
root-controlled `/etc/af/host-admission.toml` can supply the `[anchor]` with
`minimum_serial`, `roots` and `policy_admins` key quorums, plus optional
`revoked_principals`. Without a machine anchor, a caller can supply an
owner-provisioned admission file using `--trust-anchor FILE` and its
independently obtained `--trust-anchor-digest sha256:HEX`. The trust document
requires both independent signature quorums over the canonical body, a current
expiry and a serial at or above the anchor floor. The compiler checks signed
owner groups and distinct signers, workflow operation scope, and package
operation and effect ceilings. A signed package must grant `observation` in
`allowed_attestations` to promote observation fields or completion trust.
Literal repository arguments must be in the signed workflow's repository set.
A repository input can use a runtime refinement against `policy.allowed_repos`
when the supplied policy allowlist is wholly contained in the signed set.
For PR creation and merge, the compiler embeds the union of signed workflow
and package protected-path patterns in each applicable call's operands. The
sink must independently recompute cumulative paths for the receipt's bound
repository, base, head and diff digest before dispatch. A match requires the
protected owner's group as a required signer group alongside the existing
quorum and required groups. For package-only policy the default group is
`ci_owners`. An ordinary diff can use the signed ordinary quorum, including
one eligible owner where policy allows it. A mutation that cannot bind a
cumulative diff is refused when path policy applies. Signed offline simulation
checks the exact repository, base, head and digest against content-addressed
fixture trees and verifies approvals with the authenticated owner keys.
Supply the trust, policy and environment arguments again when checking
compiled IR under those constraints.

| Exit | Meaning |
| --- | --- |
| 0 | Command succeeded |
| 1 | Source, scaffold, or static verification error |
| 2 | Invalid command-line usage, simulation fixture, mock, or assertion |
| 3 | Package, lock, or configuration admission failed |

## Compiler output

Compile writes an [`afl/compilation@8` document](../../schemas/afl-compilation-v8.json)
with `ir`, `source_map`, exact `source` text, the package `closure` and its
`closure_digest`, and base64-encoded `package_files`. The package files contain
the exact transitive descriptors and referenced artifacts. Check and validate
verify the embedded closure and recompile from those bytes without an adjacent
lock or package directory. The compiled file is limited to 128 MiB and its
decoded package files to 32 MiB total.
The [`afl/ir@7` schema](../../schemas/afl-ir-v7.json) defines the program envelope,
including the monitor opcode. Recompile earlier documents from AFL source.
An opcode carries a structural path and operands. Named operations retain
their names, parallel arms append the lane name, and lowered approvals use
`<step>/approval`. Control operations carry their ordered blocks or lanes as
operands. Edges order consecutive statements in a block. The identity mode
preserves effect order. The compiler hashes the compact serialized IR with its
digest field set to the empty string. Source paths and offsets are absent from
that hash. The [source map](../../schemas/afl-sourcemap-v1.json) records both
digests and the half-open UTF-8 byte range for each lowered opcode.

The verifier uses conservative serial bounds for parallel lanes. For a
repeatable loop it meets the entry control label with the continuation
labels on reachable back edges until the label stabilizes. A carried state
or accumulator also meets the trust of the initial value and each value
carried along a back edge. At zero or one iteration there is no feedback
into the body. Recognized post-RC1 forms report `E0901`. Unresolved names
and forms without lowering semantics fail closed.

## Apply an E0506 fix

The [tag workflow](tests/fixtures/missing-consumer-binding.afl) proves the
approved choice before calling `git.tag@1`. Its decision binds `in.repo`
and omits the call's `in.target_sha` argument. Copy it to a scratch directory,
then check it and capture the digest-bound edit.

```sh
cp crates/afl-ir/tests/fixtures/missing-consumer-binding.afl /path/to/scratch/tag.afl
cd /path/to/scratch
af lang validate tag.afl --json > diagnostics.json
af lang explain E0506
```

Validation exits 1. The diagnostic points at `[in.repo]` and proposes
replacing its closing bracket with `, in.target_sha]`. Apply only the edit
whose digest matches the bytes on disk, then compile the result.

```sh
python3 - <<'PYFIX'
import hashlib
import json
from pathlib import Path

report = json.loads(Path("diagnostics.json").read_bytes())
diagnostic, = report["diagnostics"]
assert diagnostic["code"] == "E0506"
fix, = diagnostic["fixes"]
assert fix["applicability"] == "machine_applicable"
edit, = fix["edits"]
assert edit["file"] == "tag.afl"
path = Path(edit["file"])
source = path.read_bytes()
assert fix["requires_source_digest"] == "sha256:" + hashlib.sha256(source).hexdigest()
start, end = edit["byte_start"], edit["byte_end"]
assert source[start:end] == b"]"
path.write_bytes(source[:start] + edit["replacement"].encode("utf-8") + source[end:])
PYFIX
af lang compile --json tag.afl
```

The [missing-choice fixture](tests/fixtures/missing-authorized-choices.afl)
also demonstrates a digest-bound edit, for a decision that offers one choice
and leaves `authorized_choices` unspecified.

## Runtime boundary

The library's `compile_with_owners` entry point and the loaded source
compiler can reject infeasible distinct signer assignments given an owner
directory already authenticated by the caller. CLI compilation uses symbolic
owner groups when invoked without `--trust`.

A runtime must authenticate trust, verify the pinned lock and environment,
evaluate refinements and URI prefixes, and enforce wall and attempt ceilings,
including cancellation and reconciliation. It must resolve owner membership
and exclusions before requesting signatures. It must evaluate bound values,
encode their disjoint type wrappers into canonical JCS, and authenticate the
signed decision before consuming its receipt.

Decision consumer arguments use the same type and expression descriptors
as the corresponding call. The signed-decision version 3 argument encoder
applies AFL type wrappers before RFC 8785 JSON canonicalization. Every
`Int` uses `{"$i64":"<decimal>"}`, including zero and both signed extrema.
`Duration`, `Timestamp`, `Bytes`, `Principal`, `Identifier`, `Digest`, `Uri`,
`ArtifactRef` and `ManifestRef` have separate wrappers. Structured values
encode their elements and fields recursively. Union encoding follows the
selected type, so an `Identifier` and `Text` with the same spelling have
different signed bytes. Generic JCS keeps JSON numbers numeric. Version 2
decision receipts retain their original bytes and Pins.

The read-only `decision_archive::verify_signature` API takes exact original
decision and Pin bytes, an independently obtained Pin digest and authenticated
trust. The caller obtains the original Pin and selects the applicable verifier
from authenticated release or archive provenance. The verifier hashes the
original Pin bytes before decoding it and checks the detached signature over
the original canonical decision. Pin paths are descriptive and are never
opened. This API provides signature verification for archive inspection.
The live path requires fresh version 3 signing for enhanced group or
self-approval authority.

The [offline decision Pin schema](../../schemas/afl-offline-decision-pin-v1.json)
binds the declared decision version and authenticates the trust body digest
and serial. The separate public lifecycle Pin, `afl/pin@1`, binds the signed
trust document bytes and its canonical body by digest and uses version 3
decision bytes. It carries no separate decision version. A verifier must
use the original public Pin digest without adding fields or serializing it
again.

The independently built, unmodified public writer at commit
`7cc9a0e6ece7e2dc606ca5c59e500f1685c9ad84` (binary SHA-256
`28961bc72ab8de0c35ff7d3232d7fd3c7a5acd8054a9a2f7ae407ef1ddfc88e1`)
produced a successful lifecycle run, `run-8c25d55e77519e6ea30d5e198443bf78`.
The [frozen writer record](tests/fixtures/decision-archive-public-writer.json)
preserves the original Pin with digest
`sha256:1add6edfd49d7e3f7fab8cc42851d1e87bc9d1bd984a20b2218ec2306d0ea0b1`,
the detached v3 decision preimage, signed trust document, public anchors,
signer and signature. The integration test
`archive_verifies_original_public_writer_decision` authenticates the signed
trust, checks that the root, policy admin, starter and approver keys are
distinct, and verifies the preserved bytes through the Rust archive API.

The independent reader observation
`s1-public-original-pin-7cc9a0e6ece7.distinct-roles.json` records reader commit
`9c27329beeca6e79d0923a31c760ec087c45c2e1`, Git tree
`9def57b43375e75504ca5f7908021365c5e4383e`, and reader library SHA-256
`a433727cc6384d0508365f9d7f5c35c19b27d53fd7949af528c44ac9524dcbe5`.
That reader exited 0 with stdout `verified` and empty stderr.

The earlier observation `review-pipeline-7cc9a0e6ece7.release-start-control.json`
supplied a separate Pin with digest
`sha256:3cb55fdc7ca5328e4c2700fd0957f24fd50ec3f5d1bd02bd147afcda0d8c7775`.
The `archive_checks_v3_public_pin_wire_format_under_test_trust` test exercises
a hand-rendered Pin with that observation's non-trust fields and the trust
digests of `TrustFixture`. It signs a v3 decision under the constructed Pin
digest and checks that the earlier observed Pin is refused under the test
trust document.

Section 4.2 of the supplied frozen specification
(`v1-review-r6/subject/LANGUAGE-SPEC.md` at
`07dd5eae95068fd4689eeb4cbc881b5115b1cef1`) specifies the v2 wire format.
The typed v2 and v3 archive fixtures exercise version-specific original-byte
verification. The v2 fixture covers the normative historical wire format
under test trust. A customer-issued historical v2 receipt with its original
Pin and verifier remains unavailable. The independently frozen 961-byte v3
preimage still checks the current encoder.

[RC1 simulation](../afl-sim/README.md) runs the identity IR offline with
fixtures and provides a separate assertion exit code.
