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
`af lang help hook --json` lists hook events and their stages in the
[help contract](../../schemas/afl-help-v1.json).
`af lang explain E0506 --json` describes an authority diagnostic using the
[explanation contract](../../schemas/afl-explain-v1.json).

```sh
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
af lang compile quick_pr_check.afl --json > compile.json
jq '.ir' compile.json > quick_pr_check.ir.json
af lang check --json quick_pr_check.ir.json
```

`check` and `validate` accept `.afl` source or the standalone
`afl/ir@1` identity document extracted as above. On IR input they inspect the
closed transport and verify its digest. Source input goes through package
resolution and the static verifier. `compile` takes `.afl` and emits the
IR and source map. These three commands read their inputs and accept flags
on either side of the input path. The optimizer defaults to `none`.
=======
af lang compile quick_pr_check.afl > quick_pr_check.ir.json
af lang check --json quick_pr_check.ir.json
af lang validate quick_pr_check.ir.json
```

`check` and `validate` accept `.afl` source or the complete `.ir.json`
document written by `compile`. For a compiled document, they check the IR and
source digests, resolve the bound package closure, rerun the same static
verifier on the embedded source, and compare the complete lowered IR and
source spans. With built-in packages, the document can be checked by itself
from a fresh directory. For local packages, carry the original relative package
tree alongside the document. The original source file, lock file, and AF Store
are unnecessary for this check. All three commands accept flags on either side
of the input path. The optimizer defaults to `none`.
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
Deferred optimizer modes, bundle validation, pool fit and validation writes
report `E0901`. `check` has no `--write` option.

You can initialize an existing directory. If any of the six output paths
already exists, initialization refuses before writing. Each staged file is
published without overwriting a concurrent destination. A concurrent conflict
or I/O failure during publication can leave earlier files in place.

## Locks and local packages

`pkg lock` rebuilds the workflow's adjacent `afl.lock` atomically after
resolving the inputs. The [lock schema](../../schemas/afl-lock-v1.json) records
the exact source digest, import bindings, and resolved packages. It includes
the installed compiler catalog, which supplies explicit package signatures and
implicit types and agent operations. Built-in selectors are
`@std/types@1`, `@std/agent@1`, `@std/exec@1`, `@std/notify@1`,
`@af/git@1`, `@af/github@2`, and `@af/review@1`.

Use `import "./vendor/sample/afl-package.toml" as sample` for a file import,
or `import "@ext/sample@1" as sample` to select the exact version at
`packages/sample/1/afl-package.toml`. This is an example of a local
[package descriptor](../../schemas/afl-package-v1.json).

```toml
schema = "afl-package/1"
package = "@ext/sample@1"
imports = ["@std/types@1", "./nested/afl-package.toml"]
```

A workflow anchors file imports at its containing directory. A descriptor
anchors its relative imports and artifacts at its own directory. Exact
`@ext` selectors are always anchored at the workflow directory. Paths may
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
source or package change. Source with built-in imports alone can be checked
without a lock. Local imports require one. When one exists, `check`,
`validate`, `compile`, `test`, and `dev` verify it. Pin consumers can use the same loader
with a required closure digest from authenticated Pin data.

## Policy and environment

`check`, `validate`, and `compile` use the same static verifier. They
leave workflow references symbolic and accept optional configuration for
offline validation.

```sh
af lang check quick_pr_check.afl \
  --policy afl-policy.example.toml \
  --env afl.env.example.toml
```

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
The starter [policy](../../schemas/afl-policy-v9.json) declares allowlists
and bounds. It sets `max_dev_rounds = 3` and `max_research_experiments = 6`.
The [environment](../../schemas/afl-env-v1.json) describes operational
bindings without resolving credentials. Neither file establishes owner
groups, signing keys, or host admission permissions. A CLI `--trust` file
is refused until a machine-controlled admission layer can authenticate it.
=======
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
bindings without resolving credentials. Owners and package constraints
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
Supply the trust, policy and environment arguments again when checking
compiled IR under those constraints.
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea

| Exit | Meaning |
| --- | --- |
| 0 | Command succeeded |
| 1 | Source, scaffold, or static verification error |
| 2 | Invalid command-line usage, simulation fixture, mock, or assertion |
| 3 | Package, lock, or configuration admission failed |

## Compiler output

<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
Compile writes one JSON object with `ir` and `source_map`. The
[IR schema](../../schemas/afl-ir-v1.json) defines the program envelope.
=======
Compile writes an [`afl/compilation@2` document](../../schemas/afl-compilation-v2.json)
with `ir`, `source_map`, exact `source` text, the package `closure` and its
`closure_digest`, and base64-encoded `package_files`. The package files contain
the exact transitive descriptors and referenced artifacts. Check and validate
verify the embedded closure and recompile from those bytes without an adjacent
lock or package directory. The compiled file is limited to 128 MiB and its
decoded package files to 32 MiB total.
The [IR schema](../../schemas/afl-ir-v1.json) defines the program envelope.
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea
An opcode carries a structural path and operands. Named operations retain
their names, parallel arms append the lane name, and lowered approvals use
`<step>/approval`. Control operations carry their ordered blocks or lanes as
operands. Edges order consecutive statements in a block. The identity mode
preserves effect order. The compiler hashes the compact serialized IR with its
digest field set to the empty string. Source paths and offsets are absent from
that hash. The [source map](../../schemas/afl-sourcemap-v1.json) records both
digests and the half-open UTF-8 byte range for each lowered opcode.

The verifier uses conservative serial bounds for parallel lanes and the
lowest trust for repeatable loop back edges. Recognized post-RC1 forms report
`E0901`. Unresolved names and forms without lowering semantics fail closed.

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
<<<<<<< 42eba87a757a3432db738570edf95348c96c29c7
directory already authenticated by the caller. CLI compilation runs
symbolically.
=======
directory already authenticated by the caller. CLI compilation uses symbolic
owner groups when invoked without `--trust`.
>>>>>>> 2c589da62c3f088e12130c9b4b8176bce9e315ea

A runtime must authenticate trust, verify the pinned lock and environment,
evaluate refinements and URI prefixes, and enforce wall and attempt ceilings,
including cancellation and reconciliation. It must resolve owner membership
and exclusions before requesting signatures. It must evaluate bound values,
encode their disjoint type wrappers into canonical JCS, and authenticate the
signed decision before consuming its receipt.

The verifier uses conservative serial bounds for parallel lanes and the
lowest trust for repeatable loop back edges. The compiler currently supports
the bundled operations and source forms exercised by the RC1 design
blueprints. Recognized post-RC1 forms report `E0901`. Unresolved names and
forms without lowering semantics fail closed.

[RC1 simulation](../afl-sim/README.md) runs the identity IR offline with
fixtures and provides a separate assertion exit code.
