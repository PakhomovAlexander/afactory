# AFL offline compiler

`af lang check` and `af lang compile` parse an AFL 1 source file and run the same
static checks. The [quickstart fixture](../afl-lang/tests/fixtures/quickstart.afl)
uses the same program as the language specification.

```sh
af lang check --json crates/afl-lang/tests/fixtures/quickstart.afl
af lang compile --opt=none crates/afl-lang/tests/fixtures/quickstart.afl
```

| Exit | Meaning |
| --- | --- |
| 0 | Source verified |
| 1 | Source could not be read or failed a static check |
| 2 | Invalid command-line usage |
| 3 | Reserved by AFL for failed Pin and signed configuration admission |

Compile writes one JSON object to standard output with `ir` and `source_map`.
The [IR schema](../../schemas/afl-ir-v1.json) defines the program envelope.
An opcode carries a structural path and operands. Named operations retain
their names, parallel arms append the lane name, and lowered approvals use
`<step>/approval`. Control operations carry their ordered blocks or lanes as
operands. Edges order consecutive statements in a block. The identity mode
preserves effect order. The compiler hashes the compact serialized IR with its
digest field set to the empty string. Source paths and offsets are absent from
that hash. The [source map](../../schemas/afl-sourcemap-v1.json) records both
digests and the half-open UTF-8 byte range for each lowered opcode.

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

## Runtime interface

The compiler reads one workflow per source file against a closed, bundled signature catalog. It
lowers symbolic provider and policy references, result schemas and the
harness ABI, call timing and resource bounds, and a decision's predicate
and exact typed consumer argument expressions. The library's
`compile_with_owners` entry point can also reject infeasible distinct
signer assignments against a caller-authenticated owner directory. The CLI
runs symbolically, so owner membership is a later admission requirement.

A runtime must verify the signed trust root, lock and environment, evaluate
refinements and URI prefixes, and enforce the recorded wall and attempt
ceilings, including cancellation and reconciliation. It must resolve
actual owner membership and exclusions before requesting signatures. It
must evaluate bound values, encode their disjoint type wrappers into
canonical JCS and authenticate the signed decision before consuming the
receipt. The compiler does not perform those runtime checks or open a Store.
Extension manifests, local source import closures and runtime configuration
flags are outside this source-only entry point.

The verifier uses conservative serial bounds for parallel lanes and the
lowest trust for repeatable loop back edges. The compiler currently supports
the bundled operations and source forms exercised by the RC1 design
blueprints. Recognized post-RC1 forms report `E0901`. Unresolved names and
forms without lowering semantics fail closed.
