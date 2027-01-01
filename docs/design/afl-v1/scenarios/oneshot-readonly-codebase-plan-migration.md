# Read-only planning tool migration preview

This source comparison covers the two expanded calls in the
[planning workflow](oneshot-readonly-codebase-plan.afl). The
[legacy source fixture](../../../../crates/afl-ir/tests/fixtures/legacy-readonly-codebase-plan.afl)
recreates the two legacy authority declarations and call sites described in the migration
requirements. It is a fixture for inspection and compiler refusal.

## Legacy source comparison

The legacy merge applied defaults, a resolved template, the agent declaration, then call-site
properties. A call-site tool list replaced the earlier value. Omission retained it and
`tools: []` cleared it. Both legacy sites omitted the list. Neither site had agent defaults, a
template, or another override, so each effective list came entirely from its own agent.
The operations below describe source intent under that merge.

| Site and source span | Agent, provider and template | Effective operations and origin |
| --- | --- | --- |
| `draft`, legacy fixture lines 59–63 | `planner`, `env.agy_neon`, no template | `workspace.list_files`, `workspace.read_file`, `workspace.search` from `planner.tools` |
| `audit`, legacy fixture lines 65–70 | `evaluator`, `env.codex_astra`, no template | `workspace.list_files`, `workspace.read_file`, `workspace.search` from `evaluator.tools` |

At both sites, `workspace_access: readonly` referred to the admitted repository. Neither
declared explicit filesystem mounts or memory. The source requested mediated inspection with
targets relative to the repository. It declared no provider-native commands, patch capability,
or execution check. The planner's `verification_command` is plan text. The evaluator consumes
that text through `input: draft` and performs no declared check operation.

## Proposed site authority

Both ceilings name `workspace.list_files@1`, `workspace.read_file@1`, and
`workspace.search@1` from `@af/workspace@1`. The selector binds the contract and each
`agent.run` selects its own bindings.

| Site and source span | Explicit list binding and target | Explicit read binding and target | Explicit search binding and target |
| --- | --- | --- | --- |
| [`draft`, lines 71–76](oneshot-readonly-codebase-plan.afl#L71-L76) | `draft_list` at `crates/afl-ir` | `draft_read` at `crates/afl-ir/README.md` | `draft_search` at `crates/afl-ir` |
| [`audit`, lines 78–84](oneshot-readonly-codebase-plan.afl#L78-L84) | `audit_list` at `crates/af` | `audit_read` at `crates/af/Cargo.toml` | `audit_search` at `crates/af` |

The provider aliases, agent identities, read-only workspace mode, timeouts, and absence of
explicit mounts, checks and memory carry through to both sites. Each exact list or search path
limits where the bounded walk starts. Each exact read path permits one file. Omitting or
emptying either choice now removes all operations from that site alone. Each listed choice
excludes the other site's targets. Provider and host admission still apply.
Shell and provider-native filesystem operations are excluded, along with writes, mutations,
memory, and additional mounts. Host-managed patch and the constrained task check remain separate
implementer operations and are absent from both planning sites.

## Released compiler baseline and open questions

The pinned Linux `af 0.16.0` baseline, checked offline against the legacy fixture with
`af lang check oneshot-readonly-codebase-plan.afl --json`, exits 1 before tool resolution.
It emits `E0101` at the first schema, line 5 column 1, bytes 46–52, with the message
`expected a top-level declaration, found "schema"`. This is a released compiler diagnostic.
The source comparison above describes how the legacy properties would merge.

- Installed Linux executable SHA-256 `44e117404e6cd03734c97079df12883e19a50316da457cbd6bed7bce724af95e`
- Baseline fixture SHA-256 `f285d8e83cef493326ad48e95b65c517a2cac363bc3f6536117ffbf37a703a39`

The migration narrows repository-wide target selection to compiler and CLI paths. Repository
layout and whether those paths cover a consumer's planning goal remain open questions.
Direct consumer feedback is outstanding. Offline fake turns exercise the two migrated sites
and establish the exact-path denial and empty-choice behavior. Live equivalence remains unverified.
