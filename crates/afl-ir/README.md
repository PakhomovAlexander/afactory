# AFL offline compiler

Use a directory for each workflow and its lock. The review quickstart can be
scaffolded and checked without a Provider, Store, or network connection.

```sh
af lang init quick_pr_check.afl --from @af/review/quick_pr_check
af lang pkg lock quick_pr_check.afl
af lang validate --opt=none quick_pr_check.afl
af lang compile quick_pr_check.afl --json
```

`init` writes the workflow, its strict simulation fixture, `afl.lock`, and
the policy, environment, and illustrative trust templates. The current CLI reads
and compiles source. Simulation execution and authenticated Pin commands are
outside this release's CLI. The trust template is documentation only.

Run `af help lang --json` for the generated command reference. All AFL commands
run offline without opening an operational Store or calling a model. `init`
writes the quickstart files and `pkg lock` writes the adjacent `afl.lock`.
`check`, `validate`, and `compile` only read their inputs. Use `--json` for
structured diagnostics and results on stdout. A successful `compile` always
prints IR and its source map as JSON on stdout.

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
`validate`, and `compile` verify it. Pin consumers can use the same loader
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

The starter [policy](../../schemas/afl-policy-v9.json) declares allowlists
and bounds. It sets `max_dev_rounds = 3` and `max_research_experiments = 6`.
The [environment](../../schemas/afl-env-v1.json) describes operational
bindings without resolving credentials. Neither file establishes owner
groups, signing keys, or host admission permissions. A CLI `--trust` file
is refused until a machine-controlled admission layer can authenticate it.

| Exit | Meaning |
| --- | --- |
| 0 | Command succeeded |
| 1 | Source, scaffold, or static verification error |
| 2 | Invalid command-line usage |
| 3 | Package, lock, or configuration admission failed |

## Compiler output

Compile writes one JSON object with `ir` and `source_map`. The
[IR schema](../../schemas/afl-ir-v1.json) defines the program envelope.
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

## Diagnostic fixture

The [complete E0506 fixture](tests/fixtures/missing-authorized-choices.afl)
uses LF separators and ends directly after its closing brace. Its source
digest is `sha256:e9985fe2b648424e31ca0376a3d804070c4f908a68358d59463c3f03c5cf7731`.
Run the same checks used by the compiler with

```sh
af lang check --json crates/afl-ir/tests/fixtures/missing-authorized-choices.afl
```

The `afl/diagnostics@1` response reports `E0506` at line 14, column 33,
bytes `236..242`. The digest-bound fix inserts
`, authorized_choices: ["ok"]` at byte 242. This authorizes the fixture's
sole offered choice. The compiler test applies the byte edit and verifies
the resulting program.

## Runtime boundary

The library's `compile_with_owners` entry point and the loaded source
compiler can reject infeasible distinct signer assignments given an owner
directory already authenticated by the caller. CLI compilation runs
symbolically.

A runtime must authenticate trust, verify the pinned lock and environment,
evaluate refinements and URI prefixes, and enforce wall and attempt ceilings,
including cancellation and reconciliation. It must resolve owner membership
and exclusions before requesting signatures. It must evaluate bound values,
encode their disjoint type wrappers into canonical JCS, and authenticate the
signed decision before consuming its receipt.
