# ADR-2026-12-04-isolate-telemetry-from-new-crates: Share credential redaction without expanding telemetry

**Status:** proposed (2026-12-04).

## Context

[ADR-0153](0153-record-telemetry-in-its-own-store-and-never-let-it-steer.md)
placed credential detection in Telemetry when the legacy runners were its
consumers. M0.2 puts credential detection and bounded diagnostic text
redaction in `af-redact`. New crates need those rules without pulling in
Telemetry's recorder, storage, or readers.

## Considered options

- Keep the shared rules in `af-telemetry`. This would make redaction users
  depend on Telemetry and widen its reverse dependency graph.
- Copy the rules into new crates. Copies could diverge in what they withhold.
- Share the rules through a dependency-free crate and pin Telemetry's
  existing dependency boundary. This keeps one implementation while allowing
  consumers to use redaction independently.

## Decision

This updates ADR-0153's placement of the shared redaction rules in clause 6.
`af-telemetry` declares exactly two path dependencies, the workspace
`af-provider-api` and `af-redact` packages, and resolves exactly those two local
packages. `af-provider-api` keeps its existing separation from local packages.
`af-redact` declares and resolves zero dependencies of any kind. The existing
redaction entry points and Telemetry's typed and JSON rules retain their behavior.

The source-graph test checks declared paths and resolves the locked Cargo
graph with all features and without target filtering. It follows package
IDs through renamed dependencies, patches and nonmembers. The workspace
reverse graph of `af-telemetry` is pinned to commit `4c66a994d`:

- Direct consumers are the composition root `af`, plus `af-check`,
  `af-runtime`, `af-store`, `af-sandbox`, `af-source-git`, `af-runner`,
  `af-runner-antigravity`, `af-runner-claude` and `af-runner-codex`.
- Transitive-only consumers are `af-pipeline-config`, `af-project`,
  `af-runner-kimi-cli`, `af-runner-pi`, `af-scenario` and `af-source-issue`.
  Each already has a path through `af-store`. The Pi and Kimi CLI runners
  also reach Telemetry through `af-runner`.

## Consequences

New workspace crates, including every `afl-*` crate and `af-connector`, must
have no direct or transitive path to `af-telemetry`. They can use `af-redact`
on its own. ADR-0153's reader and Worker-input boundaries and
[ADR-0026](0026-share-process-supervision-through-a-leaf-crate.md)'s
`af-process` separation continue to apply.
