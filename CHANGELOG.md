# Changelog

Every release has a section here before it is tagged: `scripts/release.sh X.Y.Z --compat "…"`
writes it from the pull requests merged since the previous release, and the release workflow
publishes the section as the release notes. The **Authority compatibility** line is mandatory:
it says whether committed `.af/` policy keeps working as is, needs `af onboard --refresh-lock`,
or needs a documented hand edit.

This file includes the public alpha and recent release candidates. Earlier releases are described on their
[GitHub release pages](https://github.com/PakhomovAlexander/afactory/releases), and git history
keeps their sections. In short: `0.7.0` and `0.7.1` reviewed from a `.review/` directory;
`0.8.0` moved project authority to `.af/` and made a project pin the `af` release it runs; the
`0.9.0` release candidates brought the common Task runtime, Task files and the Worker warm
layers. `0.9.0-rc.5` was tagged but never published — its macOS check leg failed before the
publish step — so everything it carried shipped in `0.9.0-rc.6`.

## [Unreleased]

Changes since the last release are notes under [`changelog.d/`](changelog.d/), one file per
pull request; the release pull request collects them here.

## [0.16.1-rc.5] - 2027-01-02

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `9deea7ce5b880c9cde37d0bde53eb4b51921523d`; collected change notes follow.

- Native AFL Provider prompts can include journal source without masking its Rust token bindings.
  Credential and login-challenge screening remains in place.

- Run release PR validation on Linux and keep both Linux and macOS in the tagged release gate.
  Keep draft release events from cancelling ready PR checks and reuse class receipts when
  rerunning failed validation jobs.
  [ADR-0045](../docs/adr/0045-one-release-train-and-a-pin-that-binds-bytes.md)
- Let the release controller reuse the retained plan and passing jobs after a failed-jobs
  rerun. A cancelled or skipped rerun with a retained plan still blocks merge.

- Accept a verified signed AFL run report in the PR report gate without a duplicate legacy Task
  report. The gate still checks the PR description, lines added, and test quarantine.
  [Decision](../docs/adr/2026-07-07-accept-verified-afl-reports-in-the-pr-gate.md)

- Restore the five golden AFL workflows' offline simulations on v0.16.0 with
  `afl/sim-suite@2` fixtures and current Git checkout and snapshot references.

- Add an AFL V1 template and offline simulations for bounded targeted repair with separate
  bugs and correctness review and independent fix verification
  ([ADR-0054](docs/adr/0054-keep-targeted-repair-distinct-from-complete-review.md)).

- Read Task reports from one committed Store snapshot and count verified repairs for findings
  carried forward into the closed Round used by the repair.

- Add seven AFL V1 implementation and bugfix workflows with bounded targeted repair,
  independent verification, and offline simulation suites.

- Add locked AFL V1 workflows and deterministic simulations for both performance research routes,
  with measured acceptance, independent review, and one bounded experiment revision.

- Add a locked AFL V1 design workflow with required Terra and Kimi challenges, bounded revision,
  independent verification and maintainer acceptance. Its offline suite covers three outcomes.

- Add offline-tested AFL anomaly guardian and remediation workflows with ten deterministic receipt
  detectors, cross-epoch deduplication, and signed approval for checked repair candidates.

- Generalized `implementer::Configuration` admission and authorization to accept any host-admitted non-empty provider alias, model (removing the hardcoded `gpt-6.2-sol` and `codex_sol` restrictions on Codex subscription and HTTP implementers), and optional `check_profile` (`GAP-RC13-06`).
- Preserved bounded, redacted `git apply` stderr diagnostics across `af-extension` (`OverlayOutput.stderr_diagnostic`), `af-connector` (`Overlay::snapshot_diagnosed`), and `implementer::dispatch_turns` so corrective patch retry turns see the exact failing hunk/line instead of a blind rejection (`GAP-RC13-10`).
- Compacted pure new-file additions inside `local_git::implementer_source`'s `prior_diff` when the full file text is already provided verbatim in `source_tree.files`, preventing 2x prompt token duplication while keeping unified diffs for modified existing files (`GAP-RC13-10`).

- Fixed confined Codex CLI execution under `context.filesystem` (`GAP-RC13-01`): synthesized a zero-secret placeholder `id_token` JWT for sandboxed `auth.json`, forwarded `chatgpt-account-id` strictly on the host side via host-scoped `CredentialMediation.extra_upstream_headers` (while unconditionally stripping sandbox-supplied account headers), and configured Codex's `af_broker` provider to route directly to the local loopback credential-mediating broker via a dedicated bridge argument instead of opening a blocked `CONNECT chatgpt.com:443` tunnel.
- Extended `@af/workspace@1` read-only workspace support (`readonly_workspace.rs`) with host-controlled workspace verification and per-turn live grant revalidation to `claude_subscription`, added configurable `max_readonly_turns` (validated eagerly in `1..=32`) across `codex_subscription`, `antigravity`, `claude_subscription`, and `providers.d` profiles, and bumped persisted provider profiles from `af/provider-profile@1` to `af/provider-profile@2` per ADR-0145 (`GAP-RC13-01`).
- Brought `claude_subscription`, `kimi_cli`, and HTTP `provider.rs` (including generic HTTPS and remote worker routes) to full custom-schema parity (`GAP-RC13-02`) by deriving provider JSON Schemas from compiled AFL IR (`json_schema_from_ir_type`) when static `result_schema` is omitted.

- Add four pinned AFL V1 backlog triage workflows with strict offline simulations for
  agreement, stale issue revisions, disputes and escalation.

- AFL backlog triage seals author reports to the captured tree and checks repository citations
  before dispatching an independent verifier. Report verification retains the exact tree,
  sources, sealed report, check receipt, and independent evaluation.

- Resolve direct and transitive AFL extension imports through pinned package descriptors,
  including the reference issue connector. Pin the AFL triage rubric, validate captured issue
  and resolution evidence, and return a distinct duplicate verdict.

- Added `af lang status <run_id> --revise-state [--json]` and `afl_engine::reducer::inspect_revise_states` / `inspect_revise_states_with_ir` to inspect committed `revise` / `for` / `for_each` epoch-loop states, outcomes, step outputs, and `last_committed_state` strictly read-only from a single SQLite Store snapshot without checkpointing WAL files or weakening static `revise` iteration bounds; extended `schemas/afl-status-v1.json` in place with optional closed `revise_states` under `afl/status@1` (explicit owner exception to ADR-0145 clause 2).
- Added root-controlled `/etc/af/repositories.d/*.toml` (`af/repository-profile@1`) drop-in support merged into `[execution.local_repositories]` with fail-closed root-ownership, non-symlink ancestor/directory/file, strict `owner/repo` slug, and duplicate-slug checks so per-repository admission does not require monolithic `/etc/af/host-admission.toml` edits.

- Fixed `local_git::mount` to resolve run-scoped `RepoTree` and `text/x-patch` mounts by verified `ArtifactRef` media type instead of hardcoded mount names (`candidate_tree`, `diff_patch`, `candidate_diff`), preventing silent `af lang check` passes from failing at runtime with `MountUnavailable` (`GAP-RC13-08`).
- Added `af lang artifact list` and `af lang artifact export` to inspect and export digest-, size-, and media-type-verified sealed artifacts from a run's private Store without exposing internal storage filenames (`GAP-RC13-12`).

- Upgraded prompt-size and auth-material rejections in `codex_subscription`, `antigravity`, and `claude_subscription` from opaque `InvalidArguments` to typed `Error::AgentDiagnostic` codes (`[E_PROMPT_TOO_LARGE]`, `[E_REDACT_AUTH_MATERIAL]`), and brought `claude_subscription` reply errors to full typed diagnostic parity (`GAP-RC13-09`).
- Added static prompt pre-flight screening (`E0806` warning) in `af lang check` / `validate` so literal prompt text matching AF's auth-material filter is caught before runtime (`GAP-RC13-09`).
- Enriched `afl_engine::storage::Error::NotPrivate` with the exact failing ancestor path, uid, and octal mode without weakening `0700`/non-group-writable enforcement, improved `local_git` `dubious ownership` diagnostics, and added `af lang doctor` host/Store preflight checks (`GAP-RC13-11`).
- Clarified the `codex_subscription` refusal message when remote pool `placement` is requested (`GAP-RC13-03`).

- Retire Afactory's root TOML Task catalog and packages in favor of pinned workflows under
  `.af/afl/`. Native Task catalogs and packages remain supported and covered by repository fixtures.

- AFL agent calls now start with zero tool permissions. Select `afl.tools/1` to declare
  versioned agent ceilings and explicit tool choices at each call. The compiler and compiled
  input verifier enforce the contract, and provider admission still governs dispatch.
- Workspace list, read, and search choices require a named binding with an exact relative path
  checked before opening it. Agent declarations reject `tools`, including empty lists.
  New portable compilations use `afl/compilation@8` with `afl/ir@7`.

- Made AFL implementer retry feedback tests independent of the worker's home directory. The tests
  cover home path scrubbing and confirm that a credential-shaped full path is withheld.

- AFL tool migration previews compare exact operation IDs, so retained bare operations such as
  `git.apply_patch@1` stay out of the exclusion list.

- Inspect locked AFL agent operations with `af lang tools list --locked` and
  `af lang tools inspect`. Use `af lang tools plan` for a read-only view of each call's
  bindings, scope, budget, and route readiness before provider admission.
- Tool plans distinguish literal cost ceilings from compiled upper bounds that
  still require authenticated inputs. Workspace binding schemas describe the
  compiler's canonical relative-path rules and UTF-8 byte limit.
- Compare a legacy AFL source with a locked migration using
  `af lang tools plan PLAN.afl --migration-preview LEGACY.afl`. The preview explains inherited
  tool lists and call-site overrides without executing the workflow.
- Discover the three offline commands and their read-only effects through
  `af help lang tools --json`.
- Refresh shipped workflow locks to match the bundled AFL compiler and verify
  their bytes alongside offline workflow simulations.
- Report unsupported remote placement and incompatible implementer mounts or inputs
  as unavailable. Report implementer scopes that depend on unresolved runtime
  values as unknown.
- For Antigravity and Codex subscription read-only workspace routes, report mismatched
  models as unavailable and unresolved model expressions as unknown.

- AFL tool migration previews retain recognizable legacy operations and checks in mixed lists.
  The `afl/tools-plan@3` JSON output identifies unresolved expressions by source span.

- Limit the optional perf validation archives to the trace library and calibration integration
  test targets. Keep synthetic flake diagnostics out of the test-class runner's gate output.

- Check telemetry smoke artifact names and child-reaping policy early in Linux PR validation.
  Route the remaining production child reaps through shared process accounting and verify the CLI
  test binary before starting provider probe timers.

Run `make pr-preflight BODY=pr-body.md` to prepare and strictly validate a separate PR
description using local commits. Native AFL reference qualification now identifies the failed
target and evidence category, and both reconciler steps share the dedicated App configuration
check.

- Keep nested Nextest fixture diagnostics out of Task failure counts while retaining their
  transcripts. Complete the reviewed pin checker archive before extraction in `nobuild` CI.
- Exercise repository-profile ownership and ancestor refusals independently of the temporary
  directory's ownership and permissions.

## [0.16.0] - 2026-12-27

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `f43e95ea37d366239412acadda97db51a911b656`; collected change notes follow.

- Native Claude Code CLI provider adapter for AFL (`backend = "claude-subscription"`,
  `endpoint = "claude-cli"`, `[execution.claude_subscriptions.<alias>]`) for read-only roles and the
  bounded implementer role. It runs on the claude.ai login of a dedicated profile with every tool
  disabled, refuses a turn that another model, an API key or an MCP server took part in, and
  settles total input (cached included) and output tokens.

## [0.16.0-rc.13] - 2026-12-24

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `7c6fe7b4b96c233ac62b4a752ec300974dad8965`; collected change notes follow.

## [0.16.0-rc.12] - 2026-12-24 [YANKED]

Never tagged or published (`resolve-release.sh` rejected the merge commit due to `merge_source_conflict` after PR #1490 landed on `main`); superseded by `0.16.0-rc.13`.

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `7c81267d21cb85d2fed2ae80687062f367b4f908`; collected change notes follow.

## [0.16.0-rc.10] - 2026-12-22

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `ec03eaf5a513b9ed1a60b1394e8f3878a2643bfb`; collected change notes follow.

- Native Antigravity (`agy`) CLI provider adapter for AFL (`backend = "antigravity"`, `endpoint = "agy-cli"`, `[execution.antigravity.<alias>]`) supporting both read-only roles and the bounded implementer role with durability, credential screening, model-substitution detection, and transcript hardening parity with `codex-subscription`.

## [0.16.0-rc.9] - 2026-12-21

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `45f0e398d04b4e66d0b036a999848e39e8c0d907`; collected change notes follow.

## [0.16.0-rc.8] - 2026-12-21

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `0412bb4c1c6ef4d314e161bf762bce723eb8eeaa`; collected change notes follow.

- Add a read-only AFL route for Codex CLI signed in with ChatGPT, with exact-Pin host admission,
  offline trust signing bytes and bounded token reservations.
  [ADR-2026-12-20](../docs/adr/2026-12-20-admit-afl-codex-subscription-on-one-host.md)

## [0.16.0-rc.7] - 2026-12-19

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `d08486d07db9726c5c49bcde3af7ecb8d3b7ec2b`; collected change notes follow.

## [0.16.0-rc.6] - 2026-12-18

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `86bb2986f89b0cfb0aec6aea170ee7a1793b55b4`; collected change notes follow.

- Configured `.af/afl-pr-report/` public verification policy for the `#426` AFL GA run and
  added opt-in `publisher-mode = shared-maintainer` support to `scripts/check-afl-pr-report.py`
  so ordinary and `release/*` PRs opened by a shared maintainer account are not blocked while
  `af-publication/*` and AFL-claimed PRs remain strictly verified.

## [0.16.0-rc.5] - 2026-12-18

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `0d86ffa560b6f529b7cc09464263d47b7c0d7de2`; collected change notes follow.

- Refuse PR descriptions in `scripts/check-pr-report.py` whose `af task report` final round or Receipt reports a failed gate, non-passing outcome, or unresolved blocker/major findings (#1347).

- Add automatic bounded warm-cache reclamation when below `[storage] min_free_bytes`, run `storage::after_run()` after `af cluster worker run`, and enforce disk-floor reclamation before `af cluster worker advertise` and `af cluster worker run` (#1340).

- Implement Stage 4A durable linearizable `KeyValue<K, V>` and `EventLog<T>` Memory in
  `afl-engine` (`afl/store@20`), `afl-lang`, and `afl-ir`, including atomic `cas_put` with pre-CAS
  `E_idem` replay, deterministic `(join_barrier_epoch, canonical_frame_key, local_seq)` `EventLog`
  ordering, SHA-256 tenant scope keys, and conservative `E0407` verification across scopes.

- Pass `AF_CHECK_CHANGED_FILES` from `af-runtime` local check dispatch and skip Rust build/fmt/clippy/nextest in `scripts/verify-body.sh --profile task` when all changed files are non-Rust (fail-closed) (#1351).

- Add isolated async `crates/af-gateway` HTTP upload and webhook ingress daemon (Stage 5C) with
  bounded UTC clock width and contiguous window `W` validation, durable SQLite `H_redelivery`
  idempotent deduplication, `host_wait_token` early callback buffering, upfront header and payload
  size limits, and `crates/af-redact` credential scrubbing while keeping `crates/afl-*` and
  `crates/af-connector` free of any `af-gateway` or `af-telemetry` dependency.

- Implement Stage 5A two-phase `MonitorEpoch` in `afl-lang`, `afl-ir` (`afl/ir@3` /
  `afl/compilation@4`), and `afl-engine` (`afl/store@24`): mandatory `max_polls` validation on
  `mode: on_diff`, durable quiet-poll `(poll_count, last_poll_digest, next_poll_at)` checkpoints,
  atomic Phase-1 diff commit `(diff_epoch, Phase2Running, ev_payload_ref)`, external `until:`
  predicate evaluation, and NTP slew-aware clock + `err_remote` deadline accounting.

- Implement AFL Stage 7D: synchronous OTLP Span Links exporter in `crates/af` (preserving zero
  `af-telemetry` edges in `crates/afl-*` and `crates/af-connector`), read-only live TUI monitor
  `af lang watch <run-id>` (with deterministic `--once` and `--json` snapshot modes), read-only
  `Store::inspect_run` snapshot queries in `afl-engine`, and the full Appendix A CI parser-closure
  doctest suite in `crates/afl-lang/tests/appendix_a_doctests.rs`.

- Add the AFL Improvement Proposal registry at `docs/aflip/README.md` with offline discovery,
  validation, and records of design decisions and release availability. See the
  [governance ADR](
  https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-12-09-aflip-governance.md).

- Recover an installed AFL monitor watch from its original Connector receipt after a process
  exits before committing the watch outcome. Recovery keeps the original observation and known
  usage, preserves definitive failure backoff, and leaves attempts without valid evidence
  unresolved.

- Restore offline `af lang check` and `af lang validate` for compiled AFL documents
  containing `on_tick` or `on_diff` monitors.

- Keep AFL monitors on their original wall deadline across clock adjustment and reboot while
  preserving the UTC bounds for signed authority, poll cadence and remote retention.
  Persist consumed wall time and the highest signed-admission clock bound in `afl/store@29`
  so a restart cannot replenish time already spent or revive expired authority.

- Verify that an AFL run stays expired after a clock rollback, reboot, or Store reopen, and
  exercise pending approvals, budget refusal, and signer exclusion on a fresh run.

- Resume definitive AFL monitor watch failures with their original reservation, including when
  the Connector charges less or reports zero usage. Resume preserves the recorded backoff and
  charges each attempt once. The AFL Store format is now `afl/store@29`.

- AFL monitors admit explicitly declared read-only watches, persist retry backoff and observation
  timestamps across restarts, and skip missed polling slots. The signed CLI binds external
  settlement observations to repository-scoped host sources and reports unavailable sources.
- Apply the admitted slew bound to anchor-relative monitor deadlines after reboot and recover
  interrupted installed Connector watches from their original durable result or failure receipt.
  Store format 26 lets durably unsent watches dispatch once and leaves ambiguous attempts unresolved.

- Align signed AFL execution checks with the monitor execution schema and verify that frozen
  issue fetches are classified as read-only observations.

- Document the ordered Stage 5A regression runs and their candidate and verifier identities.
  See the [regression evidence](../docs/design/afl-v1/STAGE-5A-REGRESSION-EVIDENCE.md).

- AFL lifecycle commands can send timestamped Span Links to an opt-in OTLP/HTTP receiver after
  printing their result. The export uses one deadline and leaves no local telemetry file.
- AFL watch preserves terminal layout and shows barrier epochs by their recorded frame. Grant
  and monitor state appears only when supported by typed runtime records.

- Show AFL subruns and export their trace links only when a completed host spawn effect and
  the child header agree on the parent, child and spawn frame.
- Stop live AFL watch when a durable denial cancels the run, including before the terminal
  checkpoint is written.
- Report invalid denial receipts and decision checkpoints as errors in AFL status and watch.
- Run the AFL lifecycle and subrun regression in the offline gate, with a separate required
  OpenTelemetry decoder qualification for Stage 7D.

- Export AFL run spans when the run reaches a terminal state, using its recorded admission time
  across pauses and separate `start`, `resume` and `decide` invocations.
- Decode bounded OTLP collector responses and report partial rejection without changing the
  lifecycle exit status. Escape control characters in human-readable AFL output paths.

- Keep `af lang status` and `af lang watch` accurate across signed denials and resume. Structural
  denials report cancellation as soon as they commit. Effect-bound denials leave the run active
  while the workflow follows the selected branch.

- Keep AFL watch active after an effect-bound denial and report structural cancellation even
  when the decision checkpoint precedes the terminal checkpoint.

- Validate formatting, Task policy and contract inventory before the local Task build. Add focused configuration checks and bounded test execution evidence.
- Reject invalid review gates and reviewer roles in both project catalogs before build. Retain exact class commands and harness case names in bounded diagnostic chunks.
- Exercise AFL machine-anchor precedence on provisioned hosts and run owner-anchor tests in isolated fixtures.
- Validate installed and staged Task catalogs, package references and approved code policy
  before compilation and in `make check-config`.
- Check pinned Pipeline dependencies and the native Provider alias length limit in both catalogs.

- Add a direct AFL Kimi Code CLI broker and a bounded review loop with strict simulations
  for a clean candidate, one successful repair and exhaustion. The source route uses a
  host-pinned CLI profile and a network-denied harness. The review loop declares its
  timeouts and retry limits explicitly. Review and repair can share one provider
  while retaining their distinct result contracts. The broker verifies private
  OAuth file ownership and records supported standalone usage frames.
  Real-model validation is pending.
- Restore captured read-only AFL memory in provider turns, including direct
  Kimi CLI prompts, under the configured request byte ceiling.
- Admit read-only memory as the only provider context. Bound complete Codex and
  Pi requests by the reserved input allowance before signing, and retain
  observed usage from rejected model turns and direct Kimi CLI replies in `afl/store@29`.
- Retain measured provider usage when AFL rejects benchmark attestations or endorsed triage
  output. Reopening the Store preserves the observation and the original dispatch fence.
- The signed Kimi patch fixture checks that valid content passes in isolation and that incomplete
  check evidence rejects the patch on macOS.
- The signed Kimi review and patch fixtures pin a private Node copy with explicit executable
  permissions so the CI tool cache's file modes do not affect harness admission.
- The prior Linux acceptance reported successful focused catalog, direct adapter, and strict
  scenario runs. The implementation sandbox reported the following from `uname -a`.

  ```text
  Linux task-604 6.12.115+deb13.1-amd64 #1 SMP PREEMPT_DYNAMIC Debian 6.12.115-2 (2026-11-01) x86_64 GNU/Linux
  ```

  ```sh
  cargo nextest run --locked -p af --test it catalog_digest::
  cargo nextest run --locked -p af --bin af lang::lifecycle::tests::kimi_cli_cases
  cargo nextest run --locked -p af --test it kimi_cli_review_loop_simulates_one_bounded_repair_and_disposes_worktrees
  ```

  The sandbox rerun passed the catalog and strict scenario tests. Both direct adapter fixtures
  stopped at loopback socket setup with `Operation not permitted`.

- `make release VERSION=…` accepts an explicit RC on the immediately following minor line from
  published stable main. Implicit cuts still select the next patch line. See the
  [release decision](
  https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-12-14-cut-next-minor-rc.md).

- Refuse AFL benchmark evaluations when equal reports leave the candidate or retained winning
  trial ambiguous. Check source lineage against the uniquely identified signed trial.

- AFL benchmark patch attestations bind the measured tree reference, cumulative diff reference
  and digest, and changed paths carried forward to publication.

- AFL benchmark trials now measure a host-materialized candidate tree. The host verifies that
  the reported diff recreates that tree from the original base before attesting changed paths
  and protected-path status, including across stacked trials.
- AFL verifies that the benchmark evaluator returns the host-prepared commit for the measured
  tree and checks the commit again when a later trial reconstructs that predecessor.
- Patch evaluators measure the read-only candidate tree outside the candidate's writable
  scratch directory.

- Keep the current AFL benchmark baseline usable when a later iteration repeats the winning
  trial's signed report. Historical winner lookup checks producer chronology before uniqueness.

- Preserve an unrelated suite's AFL benchmark baseline when all signed producers of a
  rootless delta can be traced to another suite's prior winning baseline.

- Keep a suite's AFL benchmark baseline available when an ambiguous historical delta
  has only independently valid trial bindings to other suites' attested baselines.

- Verify staged baseline patch bytes before signing and require the canonical zero-byte patch
  reference and matching SHA-256 digest when the AFL engine admits a signed baseline receipt.

- AFL patch evaluators receive the read-only cumulative patch and its artifact reference so they
  can report stacked changes from the original base. The host still verifies the staged patch
  against the measured tree before attesting.

- Keep valid disjoint-suite baseline lookups working when a matching AFL benchmark trial
  was recorded in a later iteration of the same search loop, including repeats of an
  accepted winner in the baseline's ancestry.

- AFL benchmark trials retain a local Git snapshot for the measured commit and return the
  canonical cumulative patch and digest used by publication checks.

- AFL benchmark runs capture the selected Git snapshots within the existing pack limit,
  so deleted files in unrelated history no longer prevent measuring small snapshots.

- Refuse to skip an ambiguous rootless AFL benchmark delta if any possible producer used a
  superseded baseline, including at earlier links in the trial's ancestry.

- Measure AFL benchmark baselines from the resolved branch commit in a private read-only
  snapshot. Verify the evaluator's commit and canonical Git tree before attesting the result.
- Issue AFL publication decisions and reports with observed UTC. Recheck the conservative
  clock bound and live authority after preflight and before remote writes, and retain the
  exact signed report with its reservation for read-only recovery.

- Track the initial wall-budget clock sample for AFL publication preparation and dispatch
  so rollback at the start of preflight prevents approval or publication.

- Sign AFL publication reports with the host's observed dispatch time so they can be verified
  immediately. The calibrated upper bound still governs approval expiry and wall budgets.
- Refuse AFL publication when the dispatch clock rolls back or the dispatch sample grows stale
  before a write. Recheck the signed opening authority and live revocations before merge.

- AFL Git publication accepts typed SHA-1 commit IDs when opening and merging pull requests.
  Sealed snapshots and benchmark trials report changed paths in publication's canonical spelling,
  and benchmark trials retain the evaluator's exact verified cumulative patch reference and digest.
  The publication regression verifies the signed PR report from a public workflow Pin and checks
  that literal percent signs travel in exactly one canonical spelling.

- Implement AFL Stage 4B attested benchmarking (`@af/bench@1`: `run_suite@1`, `run_patch@1` with
  `attested_independent_of` backed by `harness_integrity_digest`, and `evaluate_delta@1`) and
  `@std/agent@1.triage_untrusted@1` canonical JCS promotion checks across `afl-ir`, `afl-engine`,
  and `afl-sim`, keeping `crates/afl-*` and `crates/af-connector` free of `af-telemetry`.
- Fix Linux benchmark launch when the caller holds multi-digit file descriptors. The launcher
  closes inherited descriptors above standard I/O before Bubblewrap starts. Benchmark failures
  identify the candidate operation and exit status. Evaluator frames and descriptor transfers
  use the same private Unix socket transport.
- Make the confined benchmark smoke fixture apply its one-line patch using only the mounted
  inputs and writable work directory. The test checks that the measured score and verified
  harness digest are recorded together.
- Record the verified evaluator executable digest in benchmark receipts and check the captured
  adapter binding independently. Refuse to resume runs captured with the previous benchmark
  binding. Clear Bubblewrap's injected working-directory variable before starting the confined
  benchmark so the workload receives an empty environment.
- Record the verified cumulative diff and protected-path status for stacked AFL benchmark trials,
  including changes inherited from earlier trials.

- AFL provider binding refusals identify the first mismatched field without exposing its values.

- Let confined AFL extension workers on macOS read the page size needed by Rust at startup.
  Seatbelt allows only the exact read-only `hw.pagesize_compat` query.

- Refuse a direct AFL grant charge retry when its persisted suspend wait has lost the matching
  charge, including at grant expiry.

- `af lang help hook` lists `on_exhaust` as available and shows its supported filter forms.

- Fix AFL grant-backed Git calls that use compiled SHA literals. Runtime bindings accept
  canonical SHA-1 and SHA-256 values and preserve the exact spelling in signed arguments.

- Add opt-in installed CLI coverage for AFL suspend-wait completion, authenticated callback
  recovery across process restarts, and timeout cleanup.

- Report `on_exhaust`, `on_drain`, and `on_timeout` and their filters as supported Stage 5 hooks
  in `af lang help hook --json`.

- Implement Stage 5B bounded `grant` ledger `(authority_instance_id, effect_id)` in `afl-lang`,
  `afl-ir`, and `afl-engine` (`afl/store@24`) with explicit `authority`, verified resource `scope`,
  `obligation`, `.settled` tracking, `on_exhaust`/`on_drain`/`on_timeout` hook dispatch, and
  two-phase `Initiating(deadline_anchor) -> Suspended(min(deadline_anchor, suspended_at + suspend_timeout))`
  `execution_mode = "suspend_wait"` RPC handshake with `reconcile_active_bound` Phase-2 accounting
  and crash-safe resumption.

- Recognize both benchmark root maps in AFL structural checkpoints so captured hooks pass schema
  validation after suspend waits.

- Stabilize AFL signed suspend and resume coverage across reboot, callback settlement, and
  timeout replay. Validate the Stage 1 deferral and hook examples against the current
  compilation schema.

- Restore the Stage 5B build with mounted synchronous connector calls and keep endorsed triage
  synchronous while supported operations retain `suspend_wait`.

- Require matching native Apple Silicon startup proof alongside installed issue-sync RPC and
  network evidence. Bind all four target receipts and bundles to an independently approved
  manifest and lock. Clear stale eligibility reports before verification and publish the
  replacement atomically after verification.
- Require delegated authority for simulated named grants and classify issue-sync writes as
  reconcilable mutations, preserving idempotent replay. Monitor IR uses `afl/ir@4` inside
  `afl/compilation@5` ([decision](../docs/adr/2026-12-13-version-afl-monitor-ir.md)).
- Enforce each simulated grant's issued send ceiling and bound resource. Require explicit host
  approval and same-session reconciliation for mutations in the confined issue-sync package.
- Bind issue-sync keys to their mutation arguments, preserve worker JSON-RPC errors, and enforce
  the probe input limit and exact JSON types in native qualification evidence.
- Simulate a silent diff baseline, quiet polls, distinct event epochs and bounded watch attempts.
  Correct the Windows confinement helper's process attribute cleanup declaration.

- Implement AFL Stage 5E domain packs (`@af/calendar@1`, `@af/media@1`, `@af/ledger@1`,
  `@af/podcast@1`, `@af/release@1`), non-SHM JSON-RPC reference extension
  `@ext/issue_sync_ref@1`, Windows AppContainer/WFP/JobObject/`win_ro_mapping` confinement
  modules (`unsafe_code = "forbid"`), `afl/ext-test-report@1` with `cross_os_claim_eligible`
  derivation, and 100-seed fault-injected simulation for `podcast-episode.afl`.

- Persist issue-sync revisions and idempotency keys across confined worker exchanges in a private
  host-selected scope. Reject empty platform confinement modes when building or verifying AFL
  extension test reports.

- Refuse issue-sync exchanges if a database switches to WAL during admission. Keep the rollback
  journal mode stable through commit so a later status exchange can read the new revision.

- Keep status-only issue-sync exchanges read-only and enforce the serialized status limit before
  publishing a new store or committing revisions and idempotency keys. Require the restart
  outcomes and transcripts in native issue-sync qualification receipts.

- Refuse WAL-mode issue-sync databases before opening them for approved writes, preserving the
  database, sidecars, revision and idempotency keys on refusal.

- Keep simulated AFL tick monitors on their original cadence after watches and handlers.
- Require verified grant scope expressions and control context when AFL monitors issue grants.

- Package the AFL issue-sync reference executable and its operation schemas for Linux GNU,
  Linux musl, macOS arm64, and Windows x86_64. CI qualifies each installed offline bundle
  with native confinement and aggregates evidence from all four targets for the same revision.
  The functional gate checks bundle and receipt admission. The reference host uses the confined
  extension transport for bounded, supervised request and response batches.
- Forward issue-sync mutation errors only after a same-session lookup confirms the effect is
  absent. Withhold replies when that lookup fails to settle the mutation.
- Fix the Windows native reference build by compiling the Unix connector implementation only
  on Unix.

- Restore the Stage 5E podcast simulation by using the promoted episode slug in the stalled
  escalation and comparing typed triage values against the exact decision endorsement.

- Verify AFL extension test reports against the admitted extension identity, manifest and complete
  locked artifact set. Reclaim the Windows AppContainer profile and staged worker image when
  the host terminates the launcher.

- Classify the AFL issue-sync reference verifier binary in the functional test inventory.

- Check live AFL suspend-wait adapter declarations against the signed operation pin before
  preparation, polling, dispatch, and reconciliation.
- Preserve each nested AFL drain hook and its captured bindings when replaying a completed frame.
  Account for its loop epochs in the compiled execution limits.
- Reject same-boot UTC rollback across Store reopen while preserving conservative wait and run
  deadlines. The AFL Store now uses `afl/store@29` and structural checkpoints use
  `afl/structural-checkpoint@5`.

- Persist AFL suspend-wait reconciliation attempts and their active allowances in
  `afl/store@31`. An adapter error or restart consumes the reservation. Initiation
  and timeout reconciliation share the compiled limit, with one attempt held
  for timeout reconciliation after an uncertain initiation.

- Keep AFL callback registration and replay available to the CLI through the durable SQLite handoff
  with the independent gateway daemon.
- Preserve signed AFL trust pins when grants are absent or empty and include every populated grant
  delegation in the signed trust body.

- Validate a grant-backed AFL suspend wait before recording grant expiry or firing its timeout
  hook. Recovery refuses mismatched wait identities, missing or mismatched grant charges, and
  suspended waits or spent probes without a recorded launch.

- Refuse AFL suspend-wait recovery when a spent reconciliation probe has no recorded operation
  launch, preventing a second mutation after an interrupted initiation.

- Run AFL `suspend_wait` calls through admitted subprocess connectors. Persist the wait identity
  before sending, and resume from signed gateway callbacks or the compiled wait deadline.

- Require signed delegation or an exact signed decision to issue an AFL grant. Commit issuance,
  receipt consumption and the workflow checkpoint together, and enforce expiry when claiming a
  first send. Claimed operations retain their original paid key for reconciliation.
  AFL opens the new run-store format `afl/store@25` and refuses older stores.

- Resume authenticated AFL waits across host reboots within their original run and wait
  deadlines. Settle each loop obligation independently and replay pending cleanup after a restart.

- The issue-sync reference host forwards a worker rejection when the matching lookup confirms
  absence. A refused mutation leaves its key available for retry, and subsequent reads see the
  last successful issue revision.

- Keep the issue-sync reference manifest and schemas byte-identical across Git checkouts so the
  aggregate verifier can compare Windows bundle contents with the pinned release inputs.

- The Windows issue-sync reference host uses native launcher pipe supervision with the existing
  AppContainer, network denial and JobObject confinement.

- Reject positional arrays in AFL structural checkpoints during replay and live cutover.

- Require the internal AFL journal worker to verify the committed Etcd journal head against
  the run's admitted cluster and live fence through projection or recovery. The Etcd transport
  accepts root-controlled curl installations in `/usr/bin` and `/usr/local/bin`.

- AFL cluster journal recovery preserves pending writes when Etcd returns an inconsistent
  single-key response. The private CLI journal worker checks the run's recorded Etcd binding
  against protected host configuration before opening its SQLite writer.

- Bind Stage 7A cluster batch receipts to the admitted shard inventory and error code
  domain. Reject substituted receipt content before recovering or compacting a batch.
- Guard every validated live HTTP Etcd receipt against concurrent deletion or replacement
  before publishing a new owner fence or batch progress. Reserve a receipt credit for the
  missing batch at the cursor so the bounded transaction can always drain a healthy window.
- Reserve durable receipt credits before dispatch so out-of-order work can always
  record its outcome. Guard incoming receipt CAS content and the empty receipt prefix
  before committing or completing a batch.
- Refuse Stage 7A batch initialization if a receipt appears for that batch before
  its claim, window and owner fence can commit.

- Require AFL structural checkpoint version 5 for replay. Captured state includes
  the required decision-hook field under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).
- Validate completed ordinary call checkpoints against their source effects and
  typed results before publishing an AFL live migration target.

- Refuse inconsistent Etcd quota and lock ranges before admitting Stage 7A writes. Report
  post-commit revision drift and document the dedicated Etcd cluster required for the revision
  floor.

- AFL binds eligible reads delegated to explicitly pinned child workflows even when the root does
  not call them. Installed status and resume accept the returned child ID through its parent
  handoffs.
- AFL reconstructs the root's remaining active allowance across nested suspension and restart
  while enforcing its total wall deadline.

- Resume a local AFL subrun with the same coordinator after an interruption between child
  settlement and parent wake. A suspended child keeps its reserved return slot while replay
  follows its existing handoff to a reconciled descendant.

- Run pinned AFL child workflows through the local `af lang start` and `af lang resume` lifecycle,
  with deterministic child identities and durable return values.

- Fix AFL restart replay for a signed `git.open_pr` backed by a sealed local snapshot.

- Bind placed connector and provider calls to their durable invocation identity and require
  matching completion evidence from the pinned authority during recovery.
- Recover a Linux worker volume after the kernel confirms that the previous connector's PID
  namespace has terminated.
- Fence local placed connectors and providers on the worker volume across client exit.
  Verify namespace termination after a possible launch, including timeouts before hello.
- Restart a crashed AFL worker on its original Unix socket while preserving invocation recovery
  and excluding competing starters on the same endpoint.
- On Linux, publish the worker endpoint after recording ownership so a crash during listener
  startup also permits safe restart while preserving unrelated socket paths.

- AFL restart replays completed decision hooks under their original frames after verifying
  the registered hook, triggering decision and call binding in the committed prefix.

- AFL live migration always verifies the committed prefix before cutover.
  Restart reuses settled Git publication receipts and restores a missing
  workflow checkpoint without sending the publication again.

- Replay pinned source bindings when validating completed AFL decision-hook and review
  verification calls during live migration. A mismatch in the original consumer keeps the
  source fenced even when the journal already contains the call checkpoint.

- Validate completed AFL decision-hook calls against the source execution binding and durable
  result during restart. Preserve review publication evidence under the original hook frame
  and keep the source fenced when effect replay evidence is invalid.

- AFL restart can infer a named binding before a later call or the outputs
  immediately after the last completed call. It reconstructs missing call
  checkpoints from durable results and verifies the committed prefix before
  admitting the target run.

- AFL restart resumes recorded cutovers after interruption and reconciles admitted
  effect receipts before handing ownership to the target pin. Unknown outcomes
  keep the source fenced and are reported on retry. A missing source run returns
  exit code 3 with an `af/error@2` document under `--json`.

- Give Linux placed workers a bounded grace period to confirm namespace teardown before releasing
  their launch fence. Preserve the exact observed cost and token counts of connector replies.

- Bind AFL cluster batch admission to the ordered shard inventory and permitted error codes.
  Reject oversized receipt contracts before dispatch and resume partial windows with the same
  contract under the successor owner fence.

- Implement Stage 4C `afl-env/1` homelab worker pool dispatch and placement admission in
  `afl-engine` (`launch.lock`, worker readiness, hardware fingerprint/label/capacity checks, and
  minimum disk-floor refusal), and enable `memory`, `@af/bench@1`, and `env.bench_pool` placement
  so `autoresearch.afl` compiles and passes `af lang test --faults --seed 1..100`.
- Load host-admitted worker adapters before serving pool requests. Coordinate local placement
  and daemon dispatch on the worker volume, journal invocations and signed outcomes, and keep
  the worker lease until a cancelled handler stops.
- Record each client's run before reserving effects in the pool cancellation regression test.
  Check that the worker journals the original run and idempotency key before reconciliation.
- Record the sealed Stage 4C executable's read-only placed call and 500 passing autoresearch
  fault-simulation case-seed combinations in the
  [Stage 4C validation receipt](../docs/design/afl-v1/STAGE-4C-VALIDATION.md).
- Reserve control capacity for worker lease release, retry interrupted release exchanges, and
  fence local and remote placement when a worker crashes with an unconfirmed adapter exit.
  Preserve pending invocations when the original adapter cannot confirm an outcome.
- Record the installed provider harness namespace under the worker launch lock so interrupted
  calls can recover their original completion after termination is verified. Settle successful
  placed Connector calls with their signed usage when the worker supplies it.
- Write portable compilations as `afl/compilation@4` with `afl/ir@3`. Require candidate-bound
  contributor exclusions for issue-free PR approvals in autoresearch.

- Implement AFL Stage 7B (`@std/control@1.spawn_subrun@1`) in `afl-ir` and `afl-engine`, enforcing
  `max_subrun_depth <= 4` statically and at runtime, deterministic idempotent `child_run_id`
  derivation recorded atomically under the parent fence before child dispatch, deadline and
  cancellation propagation, deadlock-free reserved return slot capacity on `SubrunSuspended`,
  atomic per-depth slot/byte/worker fit checks, orphaned child cleanup, and Gate 6 (`E0701`)
  loop-multiplicity parent reacquisition, child admission wait, and split active vs suspended
  child wall accounting. Nested subruns check the original requester identity while retaining
  each child's deterministic execution ID for durable replay. Each child stays within the depth
  delegated at its spawn, and recovery checks the recorded start against its admission window.
  Resuming a run with a revoked requester or starter cancels its pending descendant subruns.

- AFL restart validates both pinned programs and the target run admission
  before fencing the source. Publication checkpoints require replay of the
  original call and endorsement, including calls in decision hooks.
- Restart can settle an interrupted Git publication through a lookup of the
  original dispatch. An unknown outcome leaves the migration fenced and pending.

- **AFL Stage 7C Live Migration Cutover & Paid-Key COW Index (`afl-engine`, `af`)**:
  - Implemented the durable 4-state live migration cutover state machine (`CutoverPending -> Reconciling -> Committed | AbortedUnfenced`) with `verify_migration()` (pin/workflow/input compatibility, fence ownership, committed-prefix IR/arg equivalence, structural checkpoint lineage, and zero un-reconciled in-flight effects) and crash recovery at every transition boundary in `crates/afl-engine/src/migration/` backed by `afl/store@24`.
  - Implemented the durable Paid-Key Copy-on-Write (COW) index (`paid_key_cow_lineage` and `paid_key_cow_overlay`) so migrated runs inherit committed paid/idempotent keys read-only without copying historical payloads while writing new mutations into a local overlay and failing closed on double-spend attempts.
  - Wired `af lang restart --pin <pin> --from <run-id>` (also supporting `<run-id> --pin <pin> --from <step>`, `--store`, `--dry-run`, and `--json`) in `crates/af/src/lang.rs` and updated `crates/af/src/command_catalog.rs`.
  - Restart safely releases the source fence for proven unlaunched reservations and restores
    missing call checkpoints from durable results. Cutover requires completed-effect checkpoint
    replay, and new calls account for cost and tokens across the committed run lineage.
  - With no explicit step, restart accounts for completed effects as it installs the source fence.
    Ordinary remote mutations recover through their pinned adapters, and a target verification
    failure retains the fence while a potentially launched source effect is unresolved.

- AFL subrun cleanup preserves the handoff chain to a durable ambiguous effect even when the
  Store has no operation attempt for it. Safe branches can still settle.

- Preserve a nested AFL subrun's active allowance during suspension, including across restart, while
  enforcing its total wall deadline. Resume settles revoked subrun trees with the current trusted
  time even after the pinned trust expires.
- Check requester authority and cancellation before committing a child result, including after
  its last frame has completed.
- Keep unresolved AFL child effects reachable for reconciliation when cancellation races dispatch
  and across repeated recovery after cancellation, expiry, or requester revocation.

- Verify installed AFL subrun cleanup against the original ambiguous request with and without
  launch bookkeeping. The CLI regression checks connector receipts and reuses the capacity
  probe that was rejected while the original execution held the Store lease.
  The engine regression retains one constrained coordinator through cancellation, expiry,
  and revocation for both launch histories. A local retry reuses its original admission
  and child expiry releases the settled descendant slots on that same coordinator.

- Restore AFL child status for pending local subruns and subruns cancelled before admission.

- Added the Stage 7A Cluster Etcd v2 slot coordinator (`afl_engine::cluster`) with fenced
  `/af/v2/runs/<id>/slots/<slot_id>` (`< 1 KiB`), `/af/v2/runs/<id>/header` (`<= 192 KiB`),
  window-anchored `/af/v2/runs/<id>/receipts/<for_batch_id>/<batch_idx>` (`sub_receipts[] < 48 KiB`)
  with atomic `<= 64`-key `last_compacted_cursor` folding and deletion Txns, Etcd v3 MVCC
  compaction and headroom budget enforcement, depth-partitioned `0..=4` slot quotas, and a
  deterministic fault-injecting in-memory Etcd backend.
- Keep Stage 7A Etcd transaction guards and bitmap chunks wire-bounded as receipt and
  Merkle keys accumulate. Define the per-shard metadata allowance for receipt arrays smaller than 48 KiB
  and acquire fenced root slots for host-admitted AFL starts and resumes.
- Recover Stage 7A receipt windows using bounded Etcd key pages pinned to a single revision.
- Detect external writes that leave a newer live key with one Etcd range comparison.
- Encode Stage 7A sub-receipts below 48 KiB for batches of 256 shards with 128-byte shard
  IDs and up to three bytes of error code per shard. Apply the same allowance on write and replay.
- Register the Stage 7A batch receipt schema in the contract inventory and reject decoded
  sub-receipts that exceed the per-entry allowance.
- Let installed AFL root owners hand short clustered SQLite transactions to an independent
  local process, so takeover can proceed while the old owner is stopped. Bind completion
  replay to the owner fence and allocate concurrent EventLog sequences during projection.

- Route `af-gateway` clock-probe subprocess reaps through `af_process::reap::output` and keep
  `every_child_reap_outside_af_process_is_locked` green across `af`, `af-extension`, and
  `af-gateway`.
- Fix macOS full-profile release CI compatibility for `minisign` 2.x (`-E` / `-x SHA256SUMS.minisig`),
  Homebrew dynamically linked `@rpath/libnode` detection in `kimi_cli_cases::confined_node`,
  `AF_REQUIRE_OVERLAY_CONFINEMENT` guarding in `bench_harness_adapter_*` tests, and deterministic
  Windows MSVC `/Brepro` linking for `afl-native-reference`.
- Prevent duplicate `opened` + `labeled` CI runs and cancelled-run macOS aggregator deadlocks on
  `--profile full` release PRs by creating full-profile release PRs as draft, attaching
  `release:full`, then marking ready (`ready_for_review`), skipping draft `release/*` runs in
  `ci.yml`, guarding `validate.yml` `lint`/`check` gates with `always() && !cancelled()`, and
  omitting `-E` from `minisign -S -s` fixture signing calls for minisign 2.x compatibility.

## [0.15.4] - 2026-12-09

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `080d1e2f5f5bb2a1baf751ebe6c8e93c91ce315a`; collected change notes follow.

- The PR report check requires visible prose in the What and Why sections of pull request
  descriptions.

- Run `scripts/test-release-contract.py` under AF-sandbox conditions (`umask 077`, `.git`-less copied tree) in CI `validation / base` via `scripts/run-sandbox-release-contract.py` (#1348).

- Enforce non-group-writable `umask` (`0022`/`0077`) readiness checks in `af cluster worker advertise` and `af cluster worker run`, refusing hosts left on Debian/Ubuntu's `0002` default with PAM/`UMask=0077` remediation guidance (#1350).

- Drop the directory listing descriptor before recursing in `af-sandbox` partial-removal byte measurement and storage walks so deep trees do not exhaust macOS's 256-FD soft limit (`EMFILE`).
- Cap `classes` matrix parallelism during release validation in `.github/workflows/validate.yml` so concurrent `macos-latest` runners stay within GitHub Actions' concurrency limit.

## [0.15.4-rc.1] - 2026-12-08

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `c6a72a05db3d976c5c23e152c09649fd5e3890b0`; collected change notes follow.

- Add the public `afl/store@20` SQLite Store for AFL run headers, checkpoints, effect replay,
  reconciliation, and atomic single-use decision receipt consumption.
- Admit the original Stage 0 layout and attach signed runtime state atomically in place.

- Open and create private AFL Stores through the standard macOS `/var` and `/tmp` aliases.

- Add the local AFL connector library with bounded agent frames, protocol
  negotiation, network-denied launch and one-use host HTTPS read permits.

- Add durable signed AFL decisions and requester challenges to the single-host Rust API.
  The `afl/store@20` Store records signature evidence and reserves an approved effect
  once after checking the exact consumer and current signed workflow authority.

- Validate file ownership, privacy and identity before admitting an AFL Store or opening its
  SQLite companion files. Keep Store access bound to the admitted directory across a rename on
  Linux and macOS.

- Checkpoint structural AFL IR evaluation and bind replay to the same compiled program,
  package closure and input values.
- Share the canonical JSON encoder between the Review Kernel Store and AFL approvals
  without pulling telemetry into the AFL engine.

- Add the public `af-connector` library with a private `--rpc-fd` Unix socket for confined AFL
  calls and read-only mounts via `SCM_RIGHTS`. Resolve extension fixtures from
  `AF_WORKSPACE_ROOT` when a warm Task gate reuses relocated test binaries.

- Add host-side AFL Git publication reservation and recovery, plus offline
  tooling for verifying signed PR reports against the approved Git diff and Pin.

- Admit AFL Stores through directory-anchored SQLite opens on macOS and Linux. Validate existing
  WAL framing and recover committed rows for admission without copying the Store or WAL to disk.

- Add signed pins, requester challenges, structural run replay and signed
  decisions to `af lang`. The CLI checks current machine admission and revocations
  and uses the public `afl/store@20` format.
- Emit `afl/status@1` and `afl/decision@3` for signed lifecycle commands,
  including choice-specific preimages and durable cancellation after a signed denial.
- Admit the macOS dyld cache for confined AFL workers and overlay tools. Run overlay
  subprocesses through the bounded extension transport.

- Run compiled AFL calls and signed decisions through the structural reducer. The
  `afl/store@20` Store reserves attempt ceilings and records an exclusive launch
  claim so resumed runs can reconcile the original effect identity.

- List the offline AFL commands in `af help --json`, including which commands write files
  ([ADR-0247](../docs/adr/0247-generate-a-machine-readable-command-catalog.md)).
- Integrate offline AFL package resolution and strict simulation. Add `af lang dev`,
  `help`, and `explain`, identity IR inspection, and digest-bound decision binding fixes.
- Keep the first-run commands at the top of `af --help` and document the AFL arguments in
  command help and the generated reference.

- Add the AFL 1 lexer and parser library with byte-spanned syntax, diagnostics, and conformance
  coverage for the quickstart and all five workflow blueprints.

- Add offline AFL source checks and deterministic IR compilation with `af lang check`
  and `af lang compile`.

- Add the offline AFL review quickstart and reproducible package locks. The source verifier checks
  package and artifact digests through a descriptor-relative loader on macOS and Linux.

- Add offline `af lang test` for compiled AFL workflows, with strict simulation fixtures,
  deterministic fault seeds, and a structured report. Ship both RC1 blueprint suites.

- Reject AFL `@std/agent.run@1` at the local connector boundary with a diagnostic about the
  required pinned harness and signed inference broker.

- Add confined AFL connector tools for checking disposable trees, staging Git patches
  and sealing cumulative changes against a pinned base with approval-ready path and diff evidence.

- Scope AFL Store directory handles to their Linux mounts and refuse writable Store opens
  through read-only bind aliases.

- Keep weekly-sweep completion claims disavowed as wrong or untrue in private owner review,
  with no public label or comment, while preserving affirmative completion evidence.

- Kimi Code CLI Workers with the source-only effect can propose confined text edits that AF
  applies and seals in the Task workspace. Kimi accepts a single JSON-fenced Worker reply and
  stops format recovery when usage is unknown.
  [ADR](../docs/adr/2026-12-05-mediate-kimi-prompt-source-edits.md)

- Source-only Kimi Workers can make small edits deep inside larger UTF-8 files
  using bounded excerpts selected from the Task requirements. AF verifies the
  full preimage and preserves the bytes surrounding the edit.
  [ADR](../docs/adr/2026-12-05-project-bounded-kimi-source-spans.md)

- AFL offline checks now accept the compiler's complete JSON output and verify
  it by recompiling the bound source and resolving the package closure. The
  portable compilation schema is included in the compiler contract inventory.
- AFL offline commands authenticate explicit signed trust and enforce its
  distinct-owner and package limits. Concrete policy integers follow their
  workflow declarations.

- Kimi source Workers require an explicit path or a quoted source match in the
  presented context when the source scan is incomplete. AF rejects proposals
  containing only identical replacements before writing the candidate.

- Honor AFL simulator retries and virtual time limits, and reconcile uncertain mutation outcomes
  against the simulated remote ledger before dispatching again.
- Apply bounded reconciliation to simulated PR merges. Validate successful mock responses
  when observed and preserve timeout errors after confirmed cancellation exhausts retries.

- Kimi source Workers use explicit file directives or distinctive existing text to select
  edit targets when the source scan reaches a limit. Either Worker instructions or Task
  requirements can supply the selector. Read-first guidance and contextual quotes alone
  leave the source Worker unstarted.

- Kimi source Workers can locate existing wording from a current-state observation followed by a
  replacement instruction in issue text. Incomplete scans honor explicit file scope and count
  only complete text matches. With a complete scan, replacement instructions can prioritize the
  target while keeping related files available for paired changes.

- Require unique, presentable preimages for every explicit replacement when a Kimi source scan
  reaches its limits. The adapter checks the eligible Snapshot files before sending any prompt.
- Keep related small files eligible when contextual quotes rank a complete Kimi source scan.
  On incomplete scans, present every explicitly requested file or refuse before launch. Count
  exact token-boundary matches consistently when projecting and applying excerpt edits.
- Allow one format repair under the common recovery policy when a trusted adapter certifies a
  per-invocation ceiling and the Task Store can charge both ceilings in advance. Provider usage
  remains unknown or incomplete as reported. See the
  [format repair decision](../docs/adr/2026-12-05-charge-certified-ceilings-before-format-repair.md).
- Parse complete Kimi edit target lists, including quoted paths with spaces or literal percent
  signs, and follow-up directives such as `Also edit`. Refuse ambiguous targets, including
  wrapped file lists, from incomplete projections before starting the Worker.
- Bound certified Provider calls by the smaller of the invocation ceiling and remaining
  reservation, including transient retries and metered format repairs. Keep exact known charges.
- Enforce single-envelope Kimi replies through the signed Provider wrapper. Certified repair
  records use the current Task event, inspection and journal contracts.
- Start fresh Stores for the current journal format. Earlier layouts are refused without
  migration. Read retained history with the release that wrote it.
- Use one JSON Lines schema for Task events and their terminal record, and identify the terminal
  record as the one that carries Task state in `af help json`.

- AFL compiler artifacts embed the verified transitive package closure for detached checks.
  Signed trust constrains observation attestations and repository scope. Standalone policy
  integers follow workflow declarations.
- AFL simulations reserve configured provider costs before every paid attempt and escalate
  unknown mutation outcomes when reconciliation is unavailable.

- Add one-shot, signed inference to the AFL Unix descriptor broker, with bounded model requests,
  host-owned authentication and a public transport interface for Provider adapters.

- Apply or reconcile signed AFL GitHub merges with `af lang merge`. The host compares the full
  approved base and head OIDs in one GitHub ref transaction and confirms the exact PR outcome
  before recording a merge receipt.

- Verify detached signed AFL run reports in hosted PR validation with the
  author Store offline. The separate read-only check uses public trust from
  the exact reviewed base and preserves native PR report checks.
  [ADR](../docs/adr/2026-12-05-verify-signed-afl-reports-in-hosted-pr-checks.md)

- Integrate signed AFL inference over the private connector socket with the native launcher
  and local Git overlay. Fix native Git overlay initialization on macOS and use a kernel
  access check compatible with musl for private AFL Stores on Linux.

- Distinguish symbolic AFL mocks from offline verification of explicit provider
  ceilings. Report exact settled and outstanding ceilings in
  `afl/sim-test-report@2` and expose `--require-verified-budget`.
- Preserve timeout recovery for dispatched mutations in optional AFL arms
  and document how to scope the initial `afl/policy@9` starter per workflow.

- Require a completed read-only AFL verdict in the existing required PR report
  check. The hosted verifier and GitHub merge command share signed report
  verification, including the optional exact head ref supplied by the host.

- Integrate the signed AFL lifecycle with portable hosted report verification and run
  declared native checks in a separate worktree with the configured read-only vendor input.

- Use the reviewed AFL compiler, policy v9 validation and simulator v2 from the same
  `af lang` CLI as signed runs and offline publication report verification.
- Wrap the usage for `af lang merge` and `af lang run-report verify` and document
  their evidence inputs.

- Use bundled SQLite WAL connections for the single-host AFL Store and isolate WAL
  admission checks from the original Store files.

- Register both retained AFL simulator report schemas in the contract inventory.

- Simulate zero-bound workflows without a limits block and account for RC1 hook invocations
  in the workflow's active time and agent attempt bounds.
- List RC1 hook events and filters in machine help, and compile the E0305 and E0702
  counterexamples to their advertised diagnostics.
- Bind signed workflow and package protected-path patterns to PR mutation calls. Verify
  each mutation's required decision groups and require a verified cumulative diff at dispatch.
- Preserve mutation receipts when an optional result goes missing after dispatch. Reconcile
  against the fake remote or report ambiguity when a confirmed response is unavailable.

- Resolve AFL Provider aliases from the pinned environment and owner groups from signed
  trust. Run host-admitted local connectors and signed inference harnesses through the
  public AFL lifecycle with durable attempt reservations and effect replay.

- Verify AFL Store integrity after renaming its directory through either spelling of the macOS user
  temporary path, and record the Linux bind-mount probe's live-container requirement.

- Return values from pure AFL dispatch and parameterized subflows, and accept
  integer byte inputs and literals through TiB for `Size`.
- Apply optional parallel deadlines to approval and nested work while preserving
  dispatched mutations, receipts and reconciliation.
- Preserve union alternatives in canonical decision bindings and propagate
  verified continuation trust across bounded loop back edges.

- Validate signed AFL CLI execution plans against their published schema when saving and
  reopening them. Retain both simulator report schemas and validate the v2 paid-budget evidence.
- Give Linux AFL Git overlay operations access to the temporary-file entropy device inside
  their existing network-denied sandbox.

- AFL simulation handles full-range budget percentages and dispatches matching zero-percent hooks.
- AFL preserves union arm identity in comparisons and signed decision arguments, evaluates nested
  pure value expressions, and escalates dispatched mutations whose outcomes remain unknown.
- Signed AFL simulation verifies cumulative diff fixtures and detached decision proofs before
  applying ordinary or protected path policy.

- AFL value-expression arms require a trailing `emit` preceded only by `let` bindings.
  Statement branches and matches remain available in workflow statement blocks.
- Offline compilation reports the Stage 1 boundary for the deferred Parquet workflow.
  The simulator suite schema accepts the frozen Arrow fixture maps.
- Signed offline decisions verify the canonical `afl/signed-decision@3` preimage.
  Cumulative path policy verifies Git commit, tree and blob bytes before classifying changes.

- Release preflight now checks for the current `review.kernel/RunEvent@7` identity and
  continues to require `TaskGateDecided@1`.

Signed AFL runs preserve canonical ArtifactRefs returned by read-only connectors
and bind them separately from Digests in decisions and Git publication.

- Bind signed AFL simulation mutations to an independently authenticated repository
  capture and verify archived v2 and v3 decision signatures under their original Pins.

- Fix Linux AFL checked overlays so Git can import the pinned base pack and check and seal
  cumulative source edits. Register the Linux AFL Store bind-mount regression in the test catalog.

- Verify detached AFL v3 decisions under the exact public Pin bytes and authenticated
  original trust document, with regression coverage from a preserved public writer run.
  Register the offline decision Pin and simulator repository capture schemas in the
  contract inventory.

- Run registered Codex Responses calls through the signed AFL lifecycle and
  network-denied harness. Settle confirmed token usage and cost in the Store
  while retaining the full reservation for uncertain calls.

- Add `af lang open-pr` for signed GitHub publication and restart reconciliation.
  The host resolves issue sponsors, creates the leased head and records the
  verified PR identity for the existing merge path.

- Fix confirmed Codex Responses turns in signed AFL workflows by forwarding the structured
  result separately from token metadata, so the run settles usage once and can resume.

- Restore the `af` build for signed GitHub PR opening and reconciliation.

- Route signed AFL `env.pi_kimi` reviewers through the confined inference broker, with
  typed review results, observed Kimi usage settlement and retained reservations on interruption.

- Ship the standalone AFL compiler and fault simulator alongside signed Codex execution
  and signed pull request opening and reconciliation in `af lang`.

- AFL compilation and offline simulation agree on Git object ID defaults, tagged
  membership and URI input refinements. Source accepts both signed Int extrema
  and the four Appendix A Size units.
- Gate 6 validates budget pause authority and charges the full allowed decision
  wait. Optional parallel arms honor bounded retries and backoff within grace.
- Signed repository tree proofs use `afl/sim-suite@2`. Ordinary and Arrow
  fixtures retain the closed `afl/sim-suite@1` format.

- The Rust contract inventory checks both active AFL simulation suite versions. The quickstart
  uses v1, and suites with repository proofs require v2.

- Restore AFL builds with mandatory package locks for signed workflow admission and
  show the required `af lang open-pr` arguments in wrapped terminal help.

- Run signed AFL checkout, seal, check and release operations against owner-mapped local
  repositories. Replay settled operations from the run journal and retain immutable snapshots
  across resume.

- Run local Git checkout and release, panel summary, development gate, and goal verification
  under the original signed AFL package ceilings. Limit snapshot sealing to content-addressed
  outputs and retain verified publication evidence for the exact candidate and evaluator verdict.

- Integrate AFL compiler and simulator schema ownership with signed local Git. Pinning checks
  the signed package ceiling for local Git and repository checks, and dispatch still verifies it.

- Allow signed AFL Pi reviewers to build their prompt from declared mounts, role or input when
  the workflow supplies no explicit text.

- Signed AFL hosts can explicitly admit the Codex issue implementer to apply a model patch and
  run the registered task check in an isolated overlay before returning the patch for sealing.

- Signed read-only AFL Codex calls now receive their declared role, input, text
  and verified artifact mounts in one tool-free turn. Operators can register an
  immutable external text artifact directory per reader.
- The signed Codex issue implementer checks both tool operations against the
  signed workflow and package permissions. Its staged writer fixture builds on Linux.

- Run signed AFL decision-requested hooks with scoped notification connectors and retain
  the same pending decision and notification receipts on resume.
  [Decision notification authority](../docs/adr/2026-12-06-scope-afl-decision-notifications.md).
- Escalate decisions with an insufficient distinct signer quorum before sending notifications.

- Bind signed AFL issue and review workflows to explicitly registered GitHub
  publication accounts and branches. Prepare human decisions from the exact
  Git subject and admitted review evidence, and recover confirmed publication
  through the existing Git sink.

- Cover the signed AFL notification and issue-to-review handoff with a
  confined native PR reader and local verification of the signed run report.

- Enable signed AFL execution on configured macOS hosts with a sleep-aware clock and boot-session
  UUID.

- Allow confined Kimi Workers that require a change note to create one Task-bound note alongside
  their existing-file edits, including when the source projection is partial.

- Refuse incomplete Kimi source projections when any applicable request clause falls outside
  the supported edit or guidance grammar. Account for each coordinated path or file location
  before launching the Worker.

- Kimi source projection finds explicit targets across Task requirements and Worker instructions,
  including follow-up clauses and descriptive edits that name a file. A partial scan refuses the
  request before launch if any explicit target cannot be presented.

- Require incomplete Kimi source scans to present every requested file or refuse before launch,
  including files named in location phrases and coordinated edit instructions.

- Restore Kimi source edits when the Worker names an existing file and describes the edit,
  and the Task supplies a generic goal and acceptance criteria.

- Kimi source Workers can edit existing files named in a captured package and create its
  assigned change note in the same reply. Location descriptions support mixed case.

- Preserve authority, signature, budget, and other simulator refusal diagnostics when aggregating
  optional AFL parallel arms.

- Apply offline policy values in `af lang test` and report conflicting suite values before cases
  run. Align AFL environment validation and its published schema on bounds and string constraints.

- Preserve terminal AFL simulator diagnostics when parallel arms also report ordinary connector
  failures or inherited optional expiry.

- Kimi source Workers recognize quoted replacements alongside captured test-classification
  instructions and report when requested text is missing, ambiguous, or cannot fit in an excerpt.

- Kimi source edits accept captured package guidance that cites a test classification policy and
  describes ignored-test reasons. Explicit edits in the same paragraph still select source files.

- Preserve explicit file updates and register entries alongside Kimi package test instructions.
  Kimi can still consult classification guides while preparing an ordinary source edit.

- Align AFL `check`, `validate`, and `compile` diagnostics for deferred workflows
  with local imports, and preserve simulator diagnostics when cleanup encounters
  a lower-priority error.

- Recognize descriptive test-class lists in Kimi package guidance while preserving explicit
  edits to named documents.

- Preserve the first highest-priority AFL simulator outcome across error hooks,
  cleanup blocks, and final limit checks. Align Stage 1 diagnostics across
  source verification commands while validating explicit locks and configuration.

- Keep descriptive test-class lists out of Kimi source projection and require the files named by
  separate edit instructions, including those inside parentheses.

- Keep Kimi document edits in test guidance, including parenthetical and coordinated
  instructions, while accepting ordinary descriptive test-class lists.

- Keep completion bullets introduced by `The reviewer notes:` in private owner review instead
  of publishing sweep labels or comments. Replay remains write-free, and independent status
  completions with reviewer-notes explanations stay eligible (#603).

- Preserve edits to explicitly labeled files in Kimi test guidance, including lowercase
  filenames in coordinated or parenthetical instructions.

- Keep trailing commas and periods outside identifier code spans in canonical reports.
  Documents now use rendering version `af.document/3`. Task inspection rejects retired renderings.
  See [the Document rendering decision](../docs/adr/2026-12-04-version-canonical-document-punctuation.md).

- Fix AFL `revise` exhaustion so it can emit state, cancel, or escalate. Allow steps-only
  `for_each` bodies and honor the declared concurrency limit in offline simulation while
  preserving input order for yielded values.

- Fix Kimi document edits with explicit file labels, including lowercase filenames followed by
  a supported purpose and direct record instructions during a partial source scan.

- Simulate bounded AFL `for_each` items in event-time order so in-flight siblings
  join on failure and paid completions trigger budget hooks at the correct time.

- Parse Kimi's labeled file lists, coordinated directives and sentence-ending punctuation
  consistently across source scans. Verb-named files such as `record` stay in the requested list.
  Labeled targets also work after modifiers such as `Carefully` and alongside unlabeled edit
  directives.

- Release-contract checks now pass with group-writable caller umasks by creating disposable
  Git checkouts, preflight worktrees and retained signed pin evidence with private write
  permissions.
  The release-contract suite exercises both checkout paths in isolated processes under
  umasks 0002 and 0077 and checks that fixture setup restores the caller's mask.
- Installed Kimi implementers now direct new test classifications to DevRec fragments.
  Catalog tests verify the exact Worker bindings for the product and operator profiles.

- Recognize extensionless targets such as `README` before terminal punctuation in coordinated
  Kimi edit directives in complete and partial source scans.

- Keep the Performance publication integration fixture's temporary files in its private directory
  when the Python child runs with a cleared environment.

- Restore AFL Store opening and recovery with standard SQLite WAL admission while preserving
  Stage 0 extension, signed decisions, requester challenges, and durable attempt accounting.

## [0.15.3] - 2026-12-04

<!-- af-release-targets:v1 aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl -->

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 12, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 24 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `7427de833631f0018af3dface0208a9fa7d0b150`; collected change notes follow.

- Validate combined DevRec performance records in sealed feature Tasks and check release
  tags against the same metadata paths used by release preparation and validation.
- Keep the Scenario result JSON example aligned with the shipped schema selected by DevRec.

- Integrate DevRec record projections with the current cluster, report collection and release
  contracts. Retain the published release contract and bind the adoption harness to the exact
  reviewed main commit. Carry over main's exact e2e assignments, compiler cache setup and
  optimized build profiles. Retain fast release test dispatch, the reviewed target matrix
  and signed predecessor pins.

- Allow release-target records to merge independently while the repository still pins the
  current publication. Release preparation records the combined target inventory for the new
  version. Pin refresh verifies its signed checksums against that inventory, and hosted
  `nobuild` continues to use the reviewed base without compiling DevRec.
- Rehearse DevRec release preparation and retry with the published pin's complete target
  digests and retained signed evidence where required.

- Use development harness preflight for the perf class in sealed Task gates and keep release
  validation bound to prepared release evidence.
- Report release-preflight comparison medians for the required feature count in the reviewed
  policy.
- Fetch the release commit's first parent in hosted class jobs so the selected perf preflight
  can verify the exact release paths from a shallow checkout.

- Store release, performance, shipped-schema, help, contract ownership and test classification
  declarations as independent DevRec records. AF projects the combined checkout into its
  existing validation, packaging and release entry points, including release build targets and
  reviewed validation inputs. Both projection paths read compacted DevRec history with pending
  revisions and refuse unfinished transactions until DevRec recovers them. The Python
  projections build the pinned host CLI from verified copies for offline, sealed checks.
  Packaged performance launchers read the shared wire-version table from their verified inputs.
  The protected Cargo build script emits the commit identity, so a change to its Git logic
  invalidates the guarded performance fingerprint.
  Task-state and Scenario help use current wire IDs from the shipped schema declarations.
  The standalone Scenario guide explains how to discover these IDs and sign exact decision bytes.
- Render guarded measure units from the protected suite and require both staged harness
  files to match the combined checkout. Release preparation re-pins both files after
  changing the workspace version.

- Validate independent DevRec changes against a scratch projection of the combined
  performance harness in local and CI checks. Prepared and integrated releases verify
  the exact staged pair, release contract and binding. Release preparation re-pins the
  tracked pair and binding for the new version.
- Check every reviewed AF pin digest on `nobuild` pull requests without building DevRec.

- Use each target's matching runner when smoking and packaging release binaries. Refuse
  incompatible release target, runner and build mode combinations during matrix admission.

- Restore the performance harness refusal text for changes outside approved release metadata.

- Write the current Task engine record in performance probe seeds so the AF CLI can replay
  Task history and wait on live fixture Tasks.
- Route the Provider CLI and Git fixture captures through the shared child reaper.

- Keep hosted release validation passing when feature branches add supported targets through
  DevRec by giving the release-pin merge test its own starting inventory.

- Require both harness validation commands to prove release source and capabilities when exact
  release validation is requested. During development, check the staged harness against current
  protected inputs while carrying the reviewed release capability fingerprint forward.
- Verify that prepared, merged and sealed releases change only release metadata in their
  committed trees. Preserve index and working-tree checks and keep the adoption rehearsal's
  Git diagnostics read-only.

- Verify sealed release harness artifacts against an externally selected prepared release
  commit and recompute capabilities at the release boundary. Let the release controller
  manage deadlines during local release rehearsal and retry. In Git, require the selected
  commit to identify the prepared checkout or the prepared parent and exact tree of the
  authorized release merge.
- Exercise the release harness regression from both the adoption checkout and a prepared
  successor, including sealed checks with missing or incorrect release authority.

- Direct Kimi and Pi implementer packages to independent DevRec records for test classes
  and reviewed ignore reasons.

- Bind guarded performance policy exports to the exact DevRec fragment and compacted baseline
  bytes in the protected harness inventory. Refuse exports when local Git exclusions hide
  records from the inventory.

- Retain original signed checksum manifests in new AF pin PRs and authenticate every
  digest during offline release validation. Hosted no-build validation requires a
  pin and checksum evidence already reviewed at the PR base.

- Restore manual fast and full release validation proof on development branches. Proof still runs
  on Linux and macOS, and resolved releases still require frozen harness provenance.

- Retry signed release pin refreshes after an interruption or before committing a manual pin.

- Runner diagnostics and Telemetry now share credential detection and bounded diagnostic text
  redaction through the dependency-free `af-redact` crate.

- Reduce end-to-end fixture setup by reusing signed offline placements and compiled test helpers.
  Run independent issue workflow and account isolation cases concurrently, and exercise the
  missing-SDK cleanup regression below the CI disk headroom threshold.

- Enforce the two local Telemetry dependencies and keep new crates outside
  Telemetry's historical reverse dependency graph.
  [Dependency decision](../docs/adr/2026-12-04-isolate-telemetry-from-new-crates.md)

- Fix direct cluster Task bundle unpack and recovery to attach the compiled Provider catalog (`with_provider_catalog`), unblocking remote model-backed (`codex`/`claude`/`kimi`/`pi`) Workers on distributed clusters.
- Enable direct cluster placement and execution for single-Gate `ReviewedImplementation` pipelines (`onboard/implementation-reviewed`, `bugfix/*`, `impl/*`), including cross-host Gate execution, post-Gate independent reviewers, fail-closed Gate rejection (`gate_rejected`), and graph-structural `ComputeBefore` downstream guarding even when a Gate is suppressed.
- Raise the direct cluster artifact and bundle ceiling from `45 MiB` raw / `64 MiB` encoded to `180 MiB` raw / `256 MiB` encoded across the runtime and published cluster JSON schemas (`af/cluster-direct-bundle@4`, `af/cluster-artifacts@5`, `af/cluster-metadata@4`, `af/cluster-task-status@7`, `af/cluster-task-inputs@1`, `af/cluster-mac-assignment@1`) so `afactory`-sized repositories transfer cleanly over the replica plane.
- Handle bounded cross-host NTP clock skew (up to 30 seconds) monotonically on cleanly-released cluster Task lease handoffs (`take_cluster_task_lease` and monotonic `renew_task_lease`) while refusing excessive lag and preserving active-lease takeover fencing.
- Add the fast hermetic `e2e-distributed` integration suite (`make e2e-distributed`, `crates/af/tests/it/e2e_distributed.rs`) covering model-backed distributed Tasks, reviewed implementation accept/reject flows, concurrent replica locking, large-repo bundle transfer, and cross-host clock skew.

## [0.15.3-rc.9] - 2026-12-03

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `38ed26f7459a302854b58a220d34852b29545d9d`; collected change notes follow.

- For GitHub issue #1215, the `af task show`, `af task findings`, `af task report`, and
  `af review ledger` outputs now use the status label `finished/verified` when a verification
  Task has finished and verified its subject, rather than placing verification downstream.

- Fix GitHub issue #1212: show completed Tasks with inconclusive goal evidence as unaccepted, not budget exhausted.

- Keep the Pi wake recording tests within their macOS deadline by modeling fsync boundaries in
  high-volume recording loops without physical disk flushes, while preserving real post-flush crash
  coverage and every durability, crash-consistency and no-resend assertion.

- Fix cluster artifact replica lock contention under parallel Tasks by using shared read locks for `Fetch` and bounded waits for exclusive `Store`/`Delete` locks instead of immediate non-blocking failures.
- Allow the repository owner `User` as the sole `pull_request` bypass actor on `main` ruleset checks in `scripts/dev-release.py`.
- Replace deprecated Perl `syscall()` in `install.sh` macOS registry repair with `/bin/chmod -h` so installation works on macOS 26.

## [0.15.3-rc.8] - 2026-12-02

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `4c66a994d5624219d5922102cc0258dc8807bbcf` (supersedes yanked `0.15.3-rc.5`, `0.15.3-rc.6`, and `0.15.3-rc.7`, which were never published); collected change notes follow.

- Batch required-feature reads from fetched main during release preflight and hash the validated
  contents for the plan receipt.

## [0.15.3-rc.7] - 2026-12-01 [YANKED]

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `e8fb187d5a4bbf30047e2f1b6b79aafebbfd7105` (supersedes yanked `0.15.3-rc.5` and `0.15.3-rc.6`, which were never published); collected change notes follow.

- Use `statvfs.f_frsize` (fundamental filesystem block size) rather than `max(f_bsize, f_frsize)`
  when sizing direct Task candidate checkpoint storage reservations, preventing 1 MiB APFS preferred
  I/O sizes on macOS from over-reserving 6 MiB per checkpoint.

## [0.15.3-rc.6] - 2026-12-01 [YANKED]

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `e173fd0b0d991a1755c101af80aa98b89cc01534`; collected change notes follow.

- Register Kimi Code CLI (`kimi`) for Provider discovery, setup, status, model listing and
  prompt-only Task Workers. Workers use bounded private profiles with tools disabled and
  report unknown usage when prompt mode supplies no confirmed billing counters.
  See the [staging ADR](../docs/adr/2026-11-30-stage-kimi-code-cli-profiles-per-attempt.md).
- Recognize configured Kimi API keys and bind Kimi Tasks to the selected model route and
  credential method. Refuse route changes before sending a prompt.
- Deliver typed Kimi Worker requests up to 120 KiB with their output schemas and a fixed
  instruction requiring arrays for output ports, including ports with a single payload.
- Let Kimi rotate tokens directly in the verified OAuth directory while keeping session and log
  files in the disposable profile. Report rejected grants with a redacted authentication diagnostic.
- Lock the Kimi OAuth directory through prompts and model discovery. Use the verified OAuth
  pathname on macOS and Linux, and refuse launch if the source profile or its OAuth directory
  has been replaced or turned into a symlink.
- Fix Kimi Task Store replay in the Provider smoke test so it can verify recorded usage.

## [0.15.3-rc.5] - 2026-12-01 [YANKED]

Tagged but never published: the release workflow was cancelled on main before publication; its changes ship in `0.15.3-rc.6`.

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Direct cluster Task confirmations use version 3 and execution status uses version 7, execution version 3 and bundles version 4. Cluster Scenario Runs and child bindings use version 1. The RunEvent version 6 journal records the exact Gate Decision. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive. Mac host offer receipts use version 2. Mac lifecycle, journal and worker contracts use version 1. Mac supervisor requests use version 2 and bind native Task execution to guest boot proof. Placed Tasks capture separate run authority version 2.

### Changes

- Release of reviewed source `e13edfacefded5939154da5f12db5062a7d91c6e`; collected change notes follow.

- Add read-only fleet visibility through `af infra` and `af cluster`. Pinned management contexts
  show host headroom and allocation state. Text and JSON distinguish unknown storage pool
  inventory from a known empty inventory. Obsolete cache records are ignored during broker
  outages. Independently authorized Project readers show waiting Tasks and their pending Decisions.
  [Fleet visibility decision](../docs/adr/2026-11-25-observe-fleet-and-project-origins-with-pinned-readers.md)
- Exercise Fleet SSH authentication on macOS with disposable loopback endpoints that support
  Apple's audit-session setup.
- Read Project origins with read-only Store permissions after clean shutdown and while
  committed Task events remain in the WAL, without creating sidecars in the Stores.
- Keep fleet observation snapshots private to the origin reader, including the copied
  database and WAL, even under a permissive umask.
- Show reported disk charges for stopped VMs, preserve unknown broker values, and let each
  management read finish independently under the shared deadline.
- Count retained infrastructure observations against the machine storage budget and reclaim
  expired caches and abandoned private origin snapshots.
- Preserve the standalone wake account lookup and identity mismatch diagnostics when sharing
  OS account resolution with Project origin readers.
- Require the pinned OpenSSH fixture in fleet acceptance.

- Fleet connect checks both pinned management capabilities concurrently within one 30-second
  deadline. Infrastructure briefings keep their 20-second deadline and report when a management
  reader times out while retaining any fresh sibling observation.

- Fleet connect reports every failed management capability. Infrastructure and Project briefings
  identify each command timeout alongside sibling outcomes and the highest-priority next action.
  JSON briefings use `af/fleet-briefing@3` with a per-reading `timed_out` flag.

- Project-origin readers include retained machine storage and live observations in the shared
  Storage Budget before copying SQLite snapshots. Readers coordinate across temporary roots and
  refuse to copy when overlapping telemetry cannot be measured. Admission reserves destination
  allocation for the database, WAL and rebuilt index, and counts telemetry inside owned entries
  of registered external Task Stores once.

- Project origin reads bound SQLite snapshot allocation on the destination before copying,
  including ext4 filesystems with allocation clusters larger than their filesystem blocks.
  On the ext filesystem family, the reservation includes possible indirect and extent-tree
  blocks for the database, WAL and rebuilt WAL index.
  Destinations where the reader cannot establish a bound fail closed.

- Fleet Project origins now read private, bounded SQLite images in memory, preserving live and
  cold WAL commits without allocating snapshot files on macOS or Linux.

- Fleet Project origins now respect SQLite's live WAL commit boundary, keeping unpublished
  Task decisions out of the inbox until SQLite publishes them or recovers the cold WAL.

- Fix macOS builds of the Project-origin reader by comparing SQLite WAL lock types using the
  native `flock` field type on macOS and Linux.

- Count committed and interrupted fleet cache writes across registered state roots and retained
  warm keys across cache roots. Exclude Task Store writes while staging a fleet observation.
  Keep serving live and last-known-good observations when a refresh cannot safely be cached.

- Persist first-use fleet observations on macOS APFS within the machine storage budget, so
  a later authenticated temporary refusal can return the original observation with its age.

- Standalone AF commands can coordinate storage writes under restrictive umasks. They recover
  inaccessible owner-private producer registries in place, preserving the account-wide lock.
- The standalone installer refuses a storage registry replaced with a symlink during permission
  repair and leaves the symlink target's permissions intact.

- Restore ordinary AF commands on macOS after a restrictive umask leaves unreadable storage
  registration links. Writers repair their registration links in place. Storage inventory and
  prune previews report unreadable registrations without changing their permissions.

- Fix the provider setup terminal test to check the auth lock in its own isolated state directory
  while verifying directory and file permissions under a restrictive umask.

- Keep integration-test homes in private scratch so AF storage registry links cannot invalidate
  a reusable Cargo target, including when the test executable runs from a relocated target.
  Keep standalone homes available to surviving children and independent AF clients after the
  test parent exits. Reclaim interrupted executable staging from reusable Cargo targets.
- Preserve startup for ordinary homes with test-fixture-shaped names, including symlinks and
  homes under `TMPDIR`. Keep marked test homes leased when clients reach them through a symlink,
  and refuse startup through either path while a claimed test home is being removed.
- Check the missing-goal diagnostic in isolation and alongside the real stale-sandbox cleanup
  notice, including when the diagnostic is returned as JSON.
- Exercise the exact gate-retry refusal both with and without an abandoned sandbox, and report
  exit status and both output streams when the registered Store or Git setup fixture fails.

- Keep standalone test-home cleanup claims effective through Linux HOME aliases with exactly
  40 symlink hops. Ordinary startup still works once cleanup finishes.

- Fleet briefings preserve live readings and timeout diagnostics when optional cache access
  stalls. OpenSSH connection timeouts use the same diagnostics as the command deadline.
- Project origin readers hold at most 64 MiB of database and WAL snapshot buffers across
  Project and Task replay.

- Fleet connect and JSON briefings report macOS OpenSSH `Operation timed out` connection
  errors as timeouts.

- Keep fleet cache recall and refresh responsive when a sibling management reader stalls, and
  measure independent storage trees concurrently during cache admission.
  [Fleet observation decision](../docs/adr/2026-11-25-observe-fleet-and-project-origins-with-pinned-readers.md)

- Count warm cache keys reached through a Project Store alias once during fleet cache admission.

- Infrastructure reads can save observations on ext4 under smaller storage budgets. Cache
  admission counts warm Workspaces and releases in registered XDG roots and refuses writes
  when an install receipt cannot be read.

- Count releases installed by bootstrap and by storage-command dispatch across XDG data homes.
  On ext4, small fleet observations can be saved and recalled with a sub-GiB storage budget
  when the staging directory starts inline.

- The bootstrap installer restores owner access to private storage registries left with mode
  `000` by a restrictive umask, so installation can proceed without replacing the lock inode.

- Add opt-in Proxmox setup, allocation and release through a pinned management controller.
- Reserve release consent capacity for each allocation, verify observed footprints and hold
  disk admission until retained charges are known. Accept YAML setup manifests and expose
  lifecycle recovery in linked status and allocation views.
  Recover interrupted operations from a second client and inspect shutdown and retained disk
  evidence independently of cluster enrollment. Keep quota reserved when the broker reports
  `needs-review`, even if it reports that the VM is running.
- List the six public infrastructure lifecycle commands and their effects in `af help --json`.
- Describe every lifecycle argument in CLI help and the command catalog, including management
  credentials, exact plan IDs, GiB inputs and disk retention on release.

- The native Review replay fixture records separate Task engine and Review policy identities
  and validates CLI replay against the current compiled graph contract.

- Provider commands share one registration table for `--kind` validation, help and completion.
  Adapters declare their CLI or SDK transport, discovery rules and supported login paths.
- Provider registration rechecks the directory it authenticated before writing the registry.
  Search-only auth directories remain eligible for `provider add` and `provider detect --apply`.
- Provider discovery applies registrations in bounded batches so large scans can register logins
  under a low open-file limit
  ([ADR-0206](docs/adr/0206-detect-provider-logins-and-register-them-through-add.md)).
- `provider detect --apply` reports `skipped_cli_off_path` and exits 4 if an authenticated
  login's registry entry was removed during the scan and its CLI is off `PATH`.

- Add reviewed Provider capability, discovery, planning and settlement conformance tests, plus
  an opt-in [live smoke](../docs/test-classes.md#live-provider-smoke) for dedicated test profiles.
  The conformance tests verify that piped setup refuses native login launches and discovery
  retains absent profile rows. The smoke fixture isolates Linux wake Store inventory.

- CLI Workers share process supervision and native stream decoders with Telemetry. Dropped
  Telemetry frames do not affect replies, billing, model substitution refusals, or transcript
  cleanup. Task planning uses Provider capabilities to preflight strict reply schemas.
- The Telemetry dependency guard checks Cargo's resolved package IDs, including patched packages,
  to enforce the `af-provider-api` leaf boundary.

- Provider kind identifiers use one wire grammar. The compiled catalog determines which drivers
  can register and execute, and Task model bindings carry closed, tagged authority proofs.
- Provider registry v6 and the current Task plan, graph, engine and readiness contracts form a
  coordinated cutover. Keep the pinned previous release with its Store for historical access
  and recreate Provider registrations through the current CLI.
- Provider discovery reports marker basenames and counts regular marker files by name.
- Task dispatch checks the compiled Provider kind before looking up the machine-local registration.
- Planning preserves binding-specific model diagnostics and checks the registration kind before
  querying its model catalog.
- The readiness context schema matches the fixed capability probe recorded by the runtime.
- A test-only fifth Provider exercises discovery, registration, strict Task planning, execution
  and replay through the compiled catalog.
- The shared wire version inventory selects current Provider and Task cutover schemas for
  `af schema show`, Rust schema parity checks and Python tools.
- Durability load trials match identical suite files across staging directory names and pin
  the adjacent Provider wire inventory.

- Show lifecycle recovery in ordinary infrastructure status and allocation views when the
  context identity can read the journal. Guide inventory-only clients to an authorized read.
- Save broker footprint mismatches before follow-up verification and allow an exact release
  plan for a verified VM while its oversized create remains pending.

- Keep valid Proxmox footprint evidence from successful create replies with malformed VM
  identity fields or duplicate resource fields, so quota on replay accounts for the largest
  valid positive value seen for each dimension, even when another occurrence is smaller, zero
  or malformed.

- Report incomplete cluster metadata qualification when an outage sample or a required voter
  readback is missing and all available evidence passes. Reject any history with a demonstrated
  violation, even if some evidence is missing.

- Add opt-in attachment to a pinned three-voter etcd metadata service, with separate cluster
  metadata readiness from the pinned voter list and a linearizable read, fenced slot and budget
  claims, durable dispatch readback and same-ID retry.
  See the [cluster metadata runbook](docs/cluster-metadata.md).

- Recognize `.af/cluster-task-inputs.json` as versioned project authority in `af help config`
  and in the layout checks used by Task delivery.

- Run cluster Work and required Gate checks with freshly verified artifact inputs. Admission
  retries recheck the committed version and read lease in the same transaction as the receipt.

- Default the standalone native cluster artifact fixture to checkout scratch when no scratch
  directory is configured, so a small system temp volume does not prevent Work and Gate tests.

- Wrap the Task artifact input schema entry in `af help json` to fit a 100-column terminal.

- Fix the cluster artifact qualification driver so it can plan Work and Gate Tasks from a
  read-only check Snapshot.

- Bind cluster artifact dispatches to recorded Task Work and Gate nodes. The native Task runner
  verifies the declared replica bytes before launching either operation and records Gate results
  through Task acceptance. Exact retry reconciles a lost acknowledgement and reuses settled
  Task results.

- Add opt-in cluster artifact publication and verified fetch through pinned filesystem replicas
  and the etcd metadata adapter, with repair, read leases and version-specific collection.
- Check the artifact release contract and run the independent receipt judge in the functional
  durability fixture, including exact cold downloads and reconciliation after a lost reply.
- Ship version 2 cluster artifact and metadata responses, including version 2 dispatch records.
- Bind cluster Work and Gate dispatches to exact artifact versions. Claims and acknowledgements
  require a fresh verified replica read, and executors receive the verified bytes at handoff.
- Describe the version and local file arguments in `af cluster artifacts` subcommand help.

- Plan identical Proxmox VMs with `af infra plan --count N`. Approval binds the whole reservation
  and its child operation IDs. Inspect child recovery, quota and per-VM release independently.
- Inspect authenticated v1 Proxmox trial receipts with their original approved values. Current
  reservations appear separately. An unverifiable historical receipt causes a journal error.
  Retained disks continue to reserve quota rounded up to GiB after verified shutdown.

Direct cluster Tasks queue and fence native compute and cold Gate execution, retain the sealed
candidate across worker loss, and accept one owner Decision against the exact Gate receipt.

- Read a confirmed direct cluster Task by its original ID from an authorized client with its own
  TLS credential paths. `af help json` lists the version 2 cluster Task status schema.

- Record confirmation of an exact native Task plan in its attached cluster namespace.
  Read the pending confirmation by the original Task ID from a reconnected client.

- Plan, confirm and inspect Tasks against a named cluster artifact context. The Task preview
  shows the captured artifact digests and assigned worker epochs.

- Capture opt-in cluster placement and required Worker or Gate host selectors in a native
  implementation Task plan. Show the captured source, limits and placement on inspection.
  Refuse local execution of these plans while direct cluster dispatch is unavailable.

Cluster Task show reports the required host selectors with no eligible worker. Trusted
operators can advertise worker availability under a short lease bound to the current
worker epoch.

- Keep diskless origin reads available while a distributed Task checkpoint waits for active
  storage producers.

- Keep other AF storage producers from consuming a direct Task checkpoint's admitted disk
  headroom while the compute worker writes and verifies the checkpoint.

- Direct cluster Tasks can recover completed compute from the worker's native journal if the
  process stops before the candidate checkpoint is saved, preserving the original token
  reservation and continuing to the Gate.

- Direct Tasks recover a committed candidate after compute loss before the Gate is
  queued. An accepted Gate Decision resumes the native Task and retains its final result
  and run report. Required Mac placement has a separate live qualification mode.

- Resume direct Task candidate publication from the compute worker's saved checkpoint after a
  process loss or replica outage. Retry pre-provider finishing in the same worker epoch and
  retain the original spend reservation when a post-Gate model reply is lost.
- Version the closed native journal as `review.kernel/RunEvent@6` and its direct Task replica
  bundles as `af/cluster-direct-bundle@4` for the typed Gate Decision.

- Add offline `af report record` and private Project Report collection. A pinned native Scenario
  keeps per-origin progress and supports recurring Ant runs. Collection and backlog intake
  acknowledge independently, and recovered analysis retains its frozen cutoff, budget and every
  source's provenance. Grant expansion sends newly authorized projections with separate receipts,
  and a completed manual Run replays its recorded coverage. Report Collection uses Scenario and
  bundle version 12. Scenario definitions and bundles from version 11 are refused.
- Run the Report Collection quorum qualification with scratch space outside the read-only check
  Snapshot. Resume interrupted analysis on the original Scenario Action intent and dispatch.

- Add disabled cluster Ant registration and inspection for the pinned Report Collection Scenario,
  including the reviewed schedule, grant and spending limits.

- Enable scheduled Report Collection on an attached cluster profile. Cluster Ants retain
  occurrence reservations across controller replacement, fence collection on acknowledged
  pause, and record owner-confirmed schedule cutovers. Cluster Ant registration version 2
  supersedes version 1.
  The JSON command catalog lists `af ant cancel-active` as a token-free cluster state write.
  See [cluster Ant admission](../docs/adr/2026-12-01-admit-cluster-report-collection-ants.md).

- Route pinned direct-Task Scenarios through an explicit cluster context. Recover the original
  child after controller loss, answer its Gate Decision through the cluster inbox, and fence
  further child effects when the parent is cancelled.
- Run the controller recovery and cancellation durability cases with a valid Scenario bundle
  and an evaluator pin that matches the cancellation fixture. Validate both terminal records
  and their child bindings against the shipped schemas.

- Bind each Mac assignment to its intended Task through the dispatcher grant before claim
  admission. Verify signed, access-controlled Mac worker epochs against cluster capacity.
- Wrap the `af cluster artifacts bind-assignment` usage at 100 columns.

- Recheck the enrolled Mac allocation and supervisor session before every placed Task dispatch
  and retry. Require a guest-only execution SSH grant for placed Tasks and their Cluster
  artifact claims.

- Reuse a released Mac guest slot while preserving exact release replay and the fixed backing
  image charge. Check a native Task's physical Mac placement with `af task eligibility`.

- Native Task files can require a physical Mac host and macOS guest. Planning pins the enrolled
  worker and supervisor session. Running the Task requires a fresh supervisor observation of the
  executing guest's boot identity and the pinned AF runtime. Cluster artifact claims also check
  the captured worker and session. Upgrade the controller and Mac supervisor together.

- Require live guest proof to register or advance a reserved Mac worker epoch. Bind claims and
  acknowledgements to the authenticated enrollment and captured Task placement.

- Journal exact Apple silicon host allocation and release plans through the fleet lifecycle.
  Verify the bounded guest and retained disk through its local supervisor, and enroll compute
  workers with a separate macOS arm64 supervisor-session grant. The schema listing names the
  Mac allocation lifecycle and worker readiness documents.

- Add read-only macOS host offer preflight through a pinned fleet context. The receipt
  compares the exact CPU, RAM and storage request with owner budgets and local restore-image
  requirements, and reports unavailable allocation enforcement.

## [0.15.3-rc.4] - 2026-11-28

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `8df8568290b5f4be25eafbb7d613bcb0e3a3c991`; collected change notes follow.

- Tighten `scripts/pin-release.sh` with `umask go-w` so `git checkout` under an inherited `0002`
  umask never creates group-writable lock files, and create owned release-pin test fixtures under
  a non-group-writable umask in `scripts/test-af-pin.py` with a `umask 002` regression test.

- Record the merge-first [Worker session continuation decision](
  ../docs/adr/2026-11-28-admit-worker-session-continuation-by-reservation.md).
  Worker Attempts still start fresh. The decision defines the admission and verification
  required before enabling continuation.

- `scripts/issue-workflows.py compose` accepts stage templates whose `af.task-bindings/1`
  carries the canonical empty `slots: {}` and `packages: {}` tables the runtime writes, and
  still refuses non-empty slot or package overrides, unknown keys and non-personal accounts
  (#1206).

- `af scenario show` and `af scenario list` use the validated journal snapshot from opening
  the Store, avoiding a second full journal read.

- Allow `strict_required_status_checks_policy: false` on the active `main` ruleset in
  `scripts/dev-release.py` while continuing to require an active repository-owned
  `required_status_checks` ruleset with no bypass actors, unchanged `main` preflight, and
  tightened post-merge tree and exact first-parent verification matching
  `scripts/resolve-release.sh`.

- Configure the local Task gate through `.config/task-gate.json` (`af.task-gate/1`) and
  `scripts/verify.sh --profile task`, with CLI overrides for class labels and `release-check`
  steps, and exclude `e2e` and `dev-release-tests` from local Task gates while keeping them in
  pull request CI, `make check-fast` and `make check`
  ([ADR-2026-11-27-configure-the-local-task-gate-profile](docs/adr/2026-11-27-configure-the-local-task-gate-profile.md)).

## [0.15.3-rc.3] - 2026-11-27

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `3fa653da8294f2cf994de5b7b8d325cf8ae855fb`; collected change notes follow.

- Keep the quarantine catalog intact and clean up newly published issue bodies if
  `test-quarantine.py apply --write` fails during publication. Rollback restores bodies replaced
  by independent writers during cleanup. If a new claim blocks restoration, apply keeps the
  replacement in staging, reports its recovery path, and removes the failed apply's staged bodies.
  Applies that share an issue directory serialize publication and rollback across catalogs.
  Concurrent writes to the same catalog are also serialized. A staging cleanup warning after
  publication leaves the apply successful and its issue commands available.

- Isolate the quoted numeric-colon path parser regression from Git fixture setup, covering absolute
  and `../` prefixes without subprocesses while retaining Git-backed integration coverage.

- Added Antigravity (`agy`) as a supported model provider (`--kind antigravity`) via the new `af-runner-antigravity` crate, with token-free `agy acp --stdio` capability, authentication, and model catalog probes (`af provider detect`, `setup`, `add`, `status`, `models`, `doctor`) and `stream-json` Task Worker execution with adapter-owned `--sandbox` and `--settings` confinement.
- Bumped machine-local provider and task contract schemas under ADR-0145: `provider-registry` v4→v5, `provider-status` v6→v7, `provider-models` v4→v5, `provider-detect` v4→v5, `provider-setup` v2→v3, `task-contracts` v4→v5, `execution-plan` v4→v5, `task-provider-admission` v4→v5, and `task-inspection` v22→v23.

- Open fast release PRs without a redundant profile label and recover passing exact-source CI
  evidence when a duplicate run was canceled before retaining its validation plan.
- Retry changing GitHub release inventory reads during publication while preserving the signed
  release bundle.
  [Release recovery decision](../docs/adr/2026-11-27-recover-release-ci-duplicates-and-inventory-reads.md).

## [0.15.3-rc.1] - 2026-11-26

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `80a2721fff22f779ddad5294d414d8ae181cc1b4`; collected change notes follow.

- The GitHub Scenario adapter now observes required Actions checks from multiple workflows at
  the approved head. It waits for the current run and attempt of each producing workflow.
  Tokens used to observe Actions checks need Actions read access.
  [Decision](../docs/adr/2026-11-25-resolve-required-checks-by-workflow.md).

- Reduced Pi validation test startup overhead by running mutation matrices against the production
  verifier in-process while retaining representative real CLI output, stderr and exit coverage.

- Version prepared Task opening output as `af/task-inspection@22`, `af/task-event@4` and
  `review.kernel/RunEvent@5`. New journals use SQLite layout 5. Earlier layouts must be read
  with their pinned Afactory releases.

- A Scenario preparing a fresh Task now waits for space when its Task artifact Store returns
  ENOSPC. Resume keeps the prepared intent, Task ID, budget reservation and deadline and retains
  the original storage diagnostic.

- Scenario recovery respects an operator's durable cancellation of the bound child Task run.
  Cancellation recorded before settlement takes precedence over a result already read by the
  coordinator or a failure at a step deadline or driver reservation limit. Recovery records the
  exact cancelling run and writer epoch. The original intent ends without acceptance and retains
  its accounting.
  Ordinary lost-writer recovery and direct Task resume remain available.
  A missing Task in a readable Store settles its admission failure. An unavailable Store
  or a permission-denied read of a required Task artifact keeps the original intent and
  unresolved charges visible while blocking dispatch and acceptance. Deadlines, driver
  reservation limits and Scenario cancellation still settle.

- Fresh Scenario Tasks accept a durable logical step start ahead of the host clock. Their
  execution deadline is the first native plan admission plus the captured wall duration.
  Retries preserve the plan identity and the Scenario intent deadline.

- A replay waiting for a fresh Scenario Task's opening lease can reuse the exact plan the
  opening writer proposed before releasing its lease, even after the original Task has
  taken its execution lease. The original Scenario intent and deadline carry through to
  normal Task admission.

- Keep a fresh Scenario Task's exact plan and referenced objects reachable from its opening
  through Task Store collection. Resume verifies and proposes the plan under a newer lease.
  Native Task journal capacity failures leave the same Scenario intent waiting within its
  original deadline. Task lifecycle transitions now use `TaskTransition@7`.

- Failed Scenario Runs durably settle unfinished steps, including enclosing child Scenario
  invocations, while retaining earlier receipts and unresolved effect and charge records.

- Select end-to-end validation from the resolved release tag. RCs skip e2e and its Linux container
  probes. Stable releases require e2e on Linux and macOS and require the Linux probes, including
  with `release:fast`. Release PRs continue to select checks from their labels on Linux and macOS.
  The tagged validation plan, check summary and release notes record the e2e decision.
  See the [decision](../docs/adr/2026-11-25-select-tagged-release-e2e-by-version.md).

- Normalize only macOS's `/var` compatibility prefix before the no-follow
  occurrence-directory walk, keeping all later symlink components refused.

- Align current Sol 6.2 and Astra 6.2 Worker bindings, catalog digests, model observations and
  size-S guidance, restoring the catalog and issue-workflow regression suites.
- Update the Providers pane regression to expect nine exact IDs from the recorded Codex model list.
- Document the November 23 Codex observation files and capture command. Validate each dated
  projection and reject version 0 of its provenance schema on the ports that carry it.
- Repair the product-profile Worker audit so both generations of Sol and Astra table IDs resolve to
  the selected profile's exact IDs and are checked against its dated Codex observation.
- Check the backlog triage author's fixed pin for each source baseline and exercise the complete
  installed Worker audit against the product profile's November 7 observation.
- Run both generations of model mapping assertions on product main without the November 23
  files. The operator port also checks the mapped 6.2 IDs against its November 23 observation.

- Accept DocumentDraft@3 output schemas for native design Tasks constrained by Codex: infer
  `string` for the draft's untyped schema constant in the strict provider projection instead of
  emitting a schema Codex rejects.

- Count each confirmed functional quarantine load spawn once, even during shutdown. Require the
  supervisor to acknowledge revoked launches. Missing status, launch failures and cleanup
  failures prevent a report. Bounded macOS signal retries leave time for reaping and group
  disappearance.

- Keep disposable release CLI repositories free of automatic Git maintenance during
  teardown, preventing multi-pack-index writes from racing fixture cleanup.

- Use Codex Sol 6.2 for new performance Scenario implementation plans and in the current
  native catalog, Report, and self-optimizer Worker packages that select Sol.
  The maintenance CI-health diagnosis Worker and the daily Project backlog author
  also pin Sol 6.2 at medium effort.

## [0.15.2] - 2026-11-25

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `119942e4e7c7edc65dc0f48ae2f6bf9eba01e89b`; collected change notes follow.

## [0.15.2-rc.3] - 2026-11-25

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `7c98fbe091d5cb7f997a274441040540db1150e7`; collected change notes follow.

## [0.15.2-rc.2] - 2026-11-25

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 11, policy 8, pins/runs/list 12, Store 18 with retained driver 2 and typed bounded preflight waits; Ant definition 12, pin/tick 13, state/list 14, inspection 9; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Builtin backlog Actions settle native verified Documents and dispatch to receiver-owned native, GitHub, Markdown or Jira destinations. Markdown configuration and configured publication observations use version 2. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority. CI Health Phase 1 retains typed accepted/refused diagnosis, exact-head evidence and report-only remedies. Its watchdog remains inactive.

### Changes

- Release of reviewed source `ae9773af20714fd8d0c1b5601bc2ba188494da9b`; collected change notes follow.

- Withhold authentication-sensitive saved stderr excerpts and CLI repair hints in Claude and
  Codex Worker failure diagnostics, including mixed authentication/schema rejections. Preserve
  deterministic classification, reported usage and ordinary network evidence.

- Fix const/enum type inference for strict Worker provider schemas, including nullable custom
  triage fields. Preflight invalid schemas and stop automatic retries of native schema rejections
  while preserving original kernel validation, evidence and usage accounting.
- Add an offline inventory-backed `make contract-check` covering public and shipped Worker
  contracts, whole-request projection, parity and current Store refusal boundaries. See the
  [decision](docs/adr/2026-11-17-preflight-provider-schemas-and-inventory-contracts.md)
  and [gate documentation](docs/contract-gate.md).
- Refresh the reviewed release validation catalog pin for the added functional contract coverage;
  retain exact-source refusal checks for workflow, resolver and catalog drift.
- Preserve native authentication redaction before and after deterministic schema rejection,
  while retaining parsed usage and suppressing same-schema retries.
- Match the kernel's JSON Schema numeric equality when checking const/enum contradictions,
  including nested literal data and distinct large integers. Make the Linux measurement argv
  contract test explicitly simulate Linux on other hosts while retaining its account assertions.
- Refresh the staged protected-harness digest and inventory for the portable argv test;
  preserve historical receipts and installed authority.
- Preserve enclosing union constraints and legal nulls during strict reply normalization;
  keep pattern-property maps explicitly unsupported. Give native stderr and unframed schema
  rejections deterministic priority while retaining rejection evidence after privacy filtering.
- Canonicalize the Wake recorder fixture path on macOS and assert unsupported-platform
  admission refuses without creating provenance; retain Linux private-key lifecycle coverage.
- Inspect local reference targets under shared schema bounds, decoding URI fragments before
  pointer unescaping. Preserve impossible alternatives and optional omissions with kernel-only
  projection, require explicit object closure, and redact combined authentication/schema failures.
- Align inventory URI fragment decoding with the kernel and retain legal nullable values
  declared only within union alternatives, including nested arrays and reversed branch order.
- Preserve original native evidence for transport failures during OAuth refresh; explicit
  authentication signals remain redacted alongside network and deterministic schema failures.
- Keep untyped object/array constraints, including nested union branches, in explicit kernel-only
  mode. Preserve authentication sensitivity independently of retry classification across Claude
  native envelopes, unframed output, stderr and shared telemetry capture.
- Keep unions with sibling object/array types in whole-request kernel-only mode to avoid
  conflicting required/nullable rewrites; preserve standalone typed unions and scalar projection.

- Align the contract inventory with current Scenario, Ant, workspace, worker storage and
  fixture benchmark schema versions after rebasing the schema hardening changes. Include
  implementation startup/publication and Scenario driver contracts with their source owners
  and existing validation evidence. Retired schema entries continue to fail closed.
- Add regression coverage requiring a schema replacement to update both inventory membership
  and canonical Worker port mappings; stale output copies still fail validation.

- Allow quarantine confirmation and application to recover expired input entries on fresh
  evidence, while keeping normal expiry checks and strict validation of the full written catalog.
  Clean cross-platform evidence keeps original dates and cannot renew expired entries.
  Apply refuses reports more than 14 days old or predating an entry’s current window, including
  clean and always-failing results. Flaky renewal dates follow the confirmation report date,
  so delayed or repeated application cannot extend the evidence’s 14-day window.

- Cover release-note boundaries after the move to `./dev release`, preserving new change notes even in the previous release second.

- Add a [manual durability runbook](../scripts/durability-e2e/README.md) for AF Scenarios and Ants,
  with a sanitized baseline for matched comparison of witnessed recovery and policy outcomes.

- Honor the manual `nobuild` label on pull requests with no source, pipeline, build input or test
  changes. Hosted CI reports builds, tests, smoke and performance work as skipped and still checks
  the AF pin and PR report. A PR changing only `.af/af.lock` qualifies.
  [ADR-2026-11-20](../docs/adr/2026-11-20-honor-the-manual-nobuild-pr-label.md)

- Refuse release planning and resume early when GitHub CLI cannot read required checks as JSON,
  with a bounded local probe and an upgrade diagnostic before authorization or release effects.

- Run a [manual durability load cohort](../scripts/durability-e2e/README.md#bounded-load-on-existing-af-workers)
  on existing AF workers and compare pinned trials with observed concurrency and native fault evidence.

- CI-health Phase 1 findings now retain every deterministic diagnosis and its first matching
  report-only remedy, with exact occurrence identities, within the existing request and Scenario
  bounds. Only the first unresolved occurrence reserves a diagnosis Task. Notifications use
  `af.ci-health-notification/3`; versions 1 and 2 fail closed.

- Classify all CI health occurrences before selecting the bounded diagnosis Task, so pinned
  transient and infrastructure signatures leave the reservation available for unresolved failures.
- Bound production CI health capture against its complete serialized adapter response before
  committing state. Escaped or Unicode evidence that exceeds the bound yields an incomplete
  snapshot with a named omission, retained findings and release alerts.

- Keep Scenario help within 100 columns and verify every shipped CI-health and watchdog schema
  against the JSON help catalog.

- Integrate inactive CI Health Phase 1 with current native Scenario scheduling, retention,
  publication and Task contracts. Preserve exact failed-head diagnosis, typed refusals and
  report-only remedies. Scenario definitions/bundles use version 11, pins/runs/list 12, Store 18,
  Ant definitions 12, pin/tick 13, state/list 14 and inspection 9; earlier shapes fail closed.

- Preserve exact CI health snapshots across repeated observations of several failing attempts
  with one signature. Journal metadata version 2 atomically records the latest capture; changed
  evidence still refuses the Scenario Wait before recurrence updates. Version 1 state is refused
  on upgrade ([ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)).
- Select the lexical first failing test from the combined bounded annotations and available job
  log, retaining annotation fallback when logs are unavailable.

- Correct the hermetic CI health diagnosis fixture to reserve the mandatory Provider admission
  and one diagnosis Attempt: 5,096 tokens and two Attempts, with matching Scenario token caps.
  Keep the evidence contracts, refusal checks and report-only Phase 1 authority unchanged.

- Admit complete CI-health observations through the existing 100-failure and 64-KiB bounds:
  reserve 20,000 tokens for diagnosis and 24,096 for the two-Attempt Task, including mandatory
  Provider admission. Keep native context limits and refuse plans one token or Attempt short;
  test exact maximum-size snapshot delivery and diagnosis acceptance with a fake Provider.

- Keep CI health findings, diagnosis, remedy and outcome requests within the adapter bound for
  large repository scopes by binding repository identity once in the native subject. Durable
  notifications retain exact repository identity; notification version 4 rejects versions 1–3.

- Add the hermetic CI health Phase 1 evidence contracts, restricted native diagnosis field
  projections, report-only maintenance Scenario and independent bounded watchdog with durable
  notification deduplication. No live Ant, GitHub mutation, rerun, publication or quarantine
  authority is enabled. See the [operator guide](../docs/ci-health-maintenance.md).

- Retain completed CI failures with absent, null or invalid completion timing and mark their
  observations incomplete, including when no green sibling exposes the missing evidence.
  Production normalization and the service fold independently record bounded omissions, so
  direct service input and replay cannot authorize diagnosis or a remedy beyond alert-only.
  Explicit timing in complete synthetic fixtures preserves their snapshot identities; current
  schemas, completion watermarks, retention and owner approval rules are unchanged.

- Repair the hermetic CI health diagnosis Worker's snapshot input contract and fit its rendered
  context within the existing token reservation. Preserve exact evidence refusal, first-remedy
  precedence and notification-before-Watch checks, and distinguish setup failures in native tests.

- CI health refused-diagnosis reporting now retains native Attempt IDs instead of requiring
  artifact digests, allowing deterministic unknown findings, alert-only remedy and outcome
  notifications to complete while preserving the refused Task receipt and skipping Watch.
- Native diagnosis settlement records now use `af/scenario-ci-diagnosis@2`; version 1 fails closed.

- Complete large-scope CI health diagnosis, remedy and outcome notifications within the existing
  64 KiB adapter request bound. Versioned notification evidence retains the full native settlement
  while carrying the exact repository once in the request subject; journal inputs stay exact.

- Preserve release failures across reruns and unfinished sibling checks and workflows. Green
  closure is per signature and uses exact attempt completion timestamps, never run-ID or API
  order; older or ambiguous successes cannot erase any unresolved failure or recurrence.
  Unfinished checks and runs become bounded omissions while independently completed failures
  and release alerts are retained. Version
  signature state to `af.ci-signature-state/2` with exact completion evidence, and reduce
  duplicated native refusal lifecycles in favor of table-driven validator coverage.

- Create custom Task integration fixtures under the harness's private test HOME so sandboxed
  CI health tests do not depend on permission to write to the ambient temporary directory.

- CI health production observations bind the Scenario’s exact snapshot before diagnosis or
  notifications, including changed job evidence at unchanged main. Owner-only daily selector
  documents let one pinned adapter observe successive windows, nightly receipts and release PRs.
- Bounded GitHub job-log downloads follow one scoped signed HTTPS location without forwarding
  credentials. Explicit failing-test identities take precedence over generic error lines.

- CI health remedy precedence now binds a diagnosis to the selected failure's head, so a pinned
  transient or infrastructure failure on a distinct release head reports the release alert.
- Phase 1 CI health gains an explicitly selected, bounded GET-only GitHub and nightly-receipt
  reader and self-contained adapter staging. Reviewed independent watchdog service/timer
  definitions remain inactive; no live activation, rerun or publication authority is installed.

- Keep native CI diagnosis, alert-only remedy and outcome requests within the existing 64 KiB
  adapter bound, including near-maximum repository names and maximum refusal diagnostics. Version 2
  notification evidence retains exact settlement, receipt, output and diagnostic references with
  explicit omissions; notification version 5 references previously delivered findings details and
  preserves the full repository and provenance in durable reports. Earlier shapes fail closed.

- CI health Scenarios now record refused diagnosis output as a separate deterministic unknown,
  retaining the original Task receipt, exact source identities and bounded refusal evidence.
  Findings, alert-only remedy and outcome are notified without a remedy effect or Watch.
- Scenario definitions and their enclosing documents now use version 6 and the journal uses
  version 7; earlier shapes fail closed. Machine policy and adapter protocol are unchanged.

- Keep release-head CI diagnosis requests within the existing Worker token reservation by
  compacting the pinned instructions. Selection, diagnosis and evidence still bind the exact
  failed head; main-head and foreign evidence remain refused.

- CI health diagnoses and their evidence bind to the selected failed job's exact head, including
  release PR heads that differ from main. Captured Task Selection Requirements use that revision;
  main is refused for a different release occurrence.
- CI health findings immediately report every observed failure with its identity, platform,
  conclusion, head, evidence references and release-blocking status. Explicit release alerts are
  sent before diagnosis even when that failure is unselected or diagnosis capacity is exhausted.
  Notifications use version 2 and bounded batches; version 1 fails closed under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).

- Resolve the CI-health Scenario lifecycle regression's fixtures through `AF_WORKSPACE_ROOT`
  so reused test binaries read the current sandbox's exact fixture bytes.

- Keep overdue watchdog alerts observable inside a finite pinned timezone horizon while refusing
  actual due dates that need unpinned rules.
- Retain allowlisted diagnosis output for accepted fresh Task outcomes and project it by the exact
  accepted receipt after Task collection, preserving refusal and artifact identity checks.

- Keep CI Health unknown timing within its exact live workflow/job/platform/head scope, and
  preserve the latest actual known failure completion when an earlier unknown occurrence recovers.
  Older green jobs retain unresolved release blockers; unknown timing on another head no longer
  prevents valid closure. Capture time never becomes completion evidence. Signature state uses
  `af.ci-signature-state/5`; earlier versions are refused without migration under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).

- Keep CI health test snapshots writable when copied from a read-only Task check source, while
  preserving the captured bytes and sealed source permissions.

- Fix CI-health diagnosis after a preceding deterministic classification by fitting the complete
  two-occurrence context within the existing Worker reservation, preserving exact evidence,
  native reply constraints and Task accounting.

- Correct the CI health lifecycle test to count both resumed merge observations while retaining
  its checks that Watch reuses one durable Wait intent without repeating diagnosis or notifications.

- Strengthen the CI-health lifecycle regression to check final Watch notification ordering,
  unchanged diagnosis and remedy progress, and reuse of the durable Wait intent. Clarify that
  each resumed merge observation consumes the existing Scenario dispatch allowance.

- Resolve native scheduler and watchdog occurrences within pinned timezone intervals so an unused
  historical offset at or beyond the horizon cannot block a due alert. Keep the exclusive horizon,
  earliest fold occurrence and snap-forward handling of proven gaps; refuse occurrences missing
  pinned rules. Shared pinned-date fixtures keep native due times and watchdog resolution in
  agreement.

- Align issue workflow test catalogs, model expectations and size-S guidance with the selected
  fixture profile.
- Audit exact installed Codex model and effort pairs against the recorded catalog for the
  selected profile.

- `af task show --checks` reports `elapsed timing unavailable` for local checks with execution
  evidence and no recorded duration, including recorded runs whose accounts have no steps or
  whose accounts are absent or refused.

- Ship private Project backlog processing and report-only daily CI health maintenance together.
  Scenario adapter requests keep backlog settlement and dispatch restricted to the builtin host.

- Daily backlog assessment can use policy-approved private report facts and verified local items.
  The audit carries excess intake and capped publications into later occurrences, and duplicate
  outcomes retain the exact matched item and revision.

- Add a [read-only GitHub open issue index](docs/issue-triage-runner.md#read-only-open-issue-index)
  for Project backlog collection and duplicate verification, with a private, bounded JSON result.

- Prepare portable local report Scenarios with pinned packages and named inputs, including issue
  triage. Each receiver uses its own Task Store, Provider bindings and exact Scenario approval.
  The command catalog marks preparation as a token-free Task Store write.
  Preparation rejects local package and slot bindings before inspecting any referenced package.
  [ADR-2026-11-19](../docs/adr/2026-11-19-prepare-portable-scenario-artifacts.md)

- Prepare a portable private backlog assessment from an exact Project batch reference and run
  it through native Report checks and independent verification. The assessment refers only to
  frozen members and policy-permitted evidence IDs.
  [ADR](../docs/adr/2026-11-20-prepare-private-daily-backlog-assessments.md)

- AF-managed development now directs defects and gaps to durable private Project backlog
  Reports. Shell-capable Task Workers start without ambient GitHub CLI configuration or Git
  credential helpers. The backlog runbook covers offline receipt recovery, separate publisher
  credentials and an offline daily Ant demonstration with GitHub issue reconciliation.

- Admit and inspect restartable Project backlog batches with `af backlog batch`. Daily
  occurrences reuse the Ant calendar and budget rules. The private audit records a frozen
  authority cutoff, dispositions, deferred work and local publication reservations.
  [ADR](../docs/adr/2026-11-20-freeze-project-backlog-at-authority-cutoff.md)

Daily Project backlog batches fit the Report citation and encoded Task input budgets, and
deferred members get a turn under sustained intake. A truncated tracked-item view holds new
publication proposals. Policy changes between batches record a reverification outcome for
pending deliveries.
[Decision](../docs/adr/2026-11-20-bound-backlog-assessment-and-repin-between-batches.md)

- Publish independently verified Project backlog items to a configured Markdown document or
  Jira project. Preserve surrounding Markdown prose and recover uncertain writes through
  read-only reconciliation. Markdown publication preserves nanosecond timestamp checks on
  Linux and macOS.
  [Publication decision](../docs/adr/2026-11-21-bind-markdown-and-jira-backlog-destinations.md)

- Ship the receiver's standalone Python GitHub Issues adapter for daily backlog Scenarios.
  Recover an interrupted create through the same Project/item marker and reconcile later verified
  revisions against the mapped issue while preserving human edits and closure.

- Append later independently verified Markdown revisions under the same Project backlog item
  identity. Preserve surrounding prose and keep delivery pending when the file conflicts with the
  journal or does not contain the exact revision after an uncertain write. Recover a lost
  receipt at the attempt cap, reconcile an operator-restored revision, and rotate full Markdown
  volumes while retaining their receipted history.
- Write the closed `review.kernel/RunEvent@4` envelope for native backlog and existing events.
  SQLite validates the envelope on open and replay. The `@3` envelope is retired. Finish or discard earlier-release state before upgrading.

- The portable daily Project backlog Scenario can use a private, pinned GitHub open issue
  observation. Independently verified exact matches settle as already tracked without a
  publication intent. [Decision](../docs/adr/2026-11-20-bind-private-provider-observations-to-backlog-assessment.md)

- Let the daily Project backlog Scenario coordinate a pinned GitHub Issues adapter. The receiver
  records write intents before dispatch, reconciles uncertain creates by exact issue identity, and
  preserves human edits and closure across verified revisions. The native verified view stays local.

- Recurring GitHub backlog enrollment can opt in to a receiver-local Issues-read observer.
  Each frozen batch retains its own checked observation before assessment. Failed reads leave
  work private for retry, and independently verified matches to existing issues settle without
  publication. [Operator setup](../docs/project-backlog.md#opt-in-to-recurring-github-issue-indexing)
- The GitHub observer refuses inconsistent page walks even when an issue closure leaves the
  page count unchanged. Enrolled Projects can pause to admit a manual batch and finish it with
  its own Scenario and index pin after enrollment resumes.
  [Manual mode](../docs/project-backlog.md#optional-manual-mode)

- Recurring Project backlog enrollment can follow a confirmed reviewed Git ref. Each daily batch
  freezes its exact source and enrollment alongside membership, so preparation and verification
  recover on the same snapshot across later checkout advances. Use the writing release to settle
  older backlog enrollments and journals before upgrading to the new formats.

- Enroll a receiving Project once with `af ant backlog` to process successive private daily
  batches through the normal AF scheduler. Each batch gets its own frozen membership,
  independently verified assessment and delivery receipts.
  Use `af help ant backlog` to discover the commands and add `--json` to inspect their effects.
  [Recurring schedule decision](../docs/adr/2026-11-21-enroll-recurring-project-backlog-processing.md)

The portable daily backlog Scenario settles independently verified assessments in the
receiving Project Store and dispatches eligible revisions to a bounded synthetic local sink.
Local delivery intents resume idempotently. Backlog intake and batch arguments now include
command-line help.

- Recover GitHub and Jira backlog publication receipts after attempt 16. Resuming the original
  Scenario can confirm the existing ticket within its remaining time and dispatch limits,
  preserving human edits and closure.

- Capture observed facts and bounded text evidence offline with `af backlog record`. Workspaces
  share a private Project inbox, and verified items have a separate read surface. Transfer
  pending Reports to an enrolled Project authority through signed files and recover lost
  acknowledgments by retrying. Private Report inspection includes recorded dispositions.
  [ADR](../docs/adr/2026-11-20-store-project-backlog-reports-privately.md)

- Fixed opening an initialized event Store during a concurrent write. Wake polling can observe
  committed state while a recorder holds the writer lock. Store opens validate the required
  tables, indexes and wake triggers even when the database declares the current version.

- Preserve a strict reply payload unchanged when optional-null cleanup reaches its depth limit.

- RC cuts and stable promotions confirm branch ownership using Git's durable new-branch
  result. Recovery can continue after a lost controller acknowledgement when that result
  and the remote head match the sealed run. An up-to-date push reports a branch collision.

- Start the next patch line with `make release` after a stable release, then use `NEW=1` for
  another RC. Set `VERSION=X.Y.Z` explicitly to promote its matching published and pinned RC
  through a separate validated, signed release.

## [0.15.1] - 2026-11-18

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 10, policy 8, pins/runs/list 11, Store 17 with retained driver 2 and typed bounded preflight waits; Ant definition 11, pin/tick 12, state/list 13, inspection 8; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority.

### Changes

- Stable release of reviewed source `7240053e20cee5e6b27a8b7b4b550d505ad69e12`, promoting signed
  v0.15.1-rc.8. Earlier release-candidate sections document the release train changes.

## [0.15.1-rc.8] - 2026-11-18

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 10, policy 8, pins/runs/list 11, Store 17 with retained driver 2 and typed bounded preflight waits; Ant definition 11, pin/tick 12, state/list 13, inspection 8; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority.

### Changes

- Release of reviewed source `805380ea1fb6d57cacaa7104cac8395dfc2aaf21`; collected change notes follow.

Load Ubuntu's packaged Bubblewrap AppArmor profile on the disposable Linux release
runner, preserving system-wide namespace restrictions and child capability denial.
Prove the real unprivileged private-account namespace before compilation and in a
focused Ubuntu24.04 pull-request check. Keep binary smoke and publication guards.

## [0.15.1-rc.7] - 2026-11-18 [YANKED]

Tagged but never published: required Linux private-account smoke failed setting up
Bubblewrap's UID map on Ubuntu24.04
([release run44241446126](https://github.com/PakhomovAlexander/afactory/actions/runs/44241446126)).
The tag and failed publication evidence remain unchanged; the next cut uses a fresh version.

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 10, policy 8, pins/runs/list 11, Store 17 with retained driver 2 and typed bounded preflight waits; Ant definition 11, pin/tick 12, state/list 13, inspection 8; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority.

### Changes

- Release of reviewed source `2476aa38edcc60bb8d387b3965bf0c67bda17137`; collected change notes follow.

- Install Bubblewrap for both Linux release build targets before their packaged-binary
  smoke. Keep the ARM QEMU dependency and the required private OS-account namespace,
  validation, signature and publication checks unchanged.

## [0.15.1-rc.6] - 2026-11-17 [YANKED]

Tagged but never published: the Linux release binary built successfully, but its required
private-account smoke failed because Bubblewrap was absent from the Ubuntu24.04 build
runner ([release run44213599397](https://github.com/PakhomovAlexander/afactory/actions/runs/44213599397)).
The tag and failed publication evidence remain unchanged; the next cut uses a fresh version.

### Authority compatibility

Breaking combined Scenario/Ant and publication shapes: Scenario definitions/bundles 10, policy 8, pins/runs/list 11, Store 17 with retained driver 2 and typed bounded preflight waits; Ant definition 11, pin/tick 12, state/list 13, inspection 8; adapter request 8/response 3, workspace config 3/state 6 and GitHub journal 9, native Git candidate request/export 2. Nightly config/publish 2 and native nightly service/job/completion 1 retain separate release scope and external signing permission. Implementation startup scope 2 retains exact native scoped publication, finite progress and bounded repairs. Generic signed and performance authority stay separate. Finish or discard prior-release state; no migration or replay of retired shapes. Review and commit authority and refresh its lock before adoption. Performance executor 5, history 2, equivalence 2 and schedule 3 remain required. Native Task kernel failures are execution_failed/kernel_execution (exit 8); Task state/status/findings 3, inspection 21 and report/checks 4 replace their earlier public formats. Scenario terminal outcome 2 carries that failure without repair or publication authority.

### Changes

- Release of reviewed source `d1883eec4bd9c82d505d9a8b2f1901121d6d7e98`; collected change notes follow.

- Honor `executor preflight --output PATH` for ready and refused receipts, preserving readiness
  exit codes and stdout output when the option is omitted. Output write errors refuse the command.

- Preserve current Task catalog bytes during signed release pin refreshes, so comments and
  formatting no longer block the pin PR. Actual package pin changes still require separate
  review; pin-only publication and signed digest reconciliation remain enforced (#803).

- Resolve the Gate history test fixture from the runtime workspace root so reused native Gate
  test binaries read the current sandbox's fixture.

- Reduce repeated Task wait work with bounded, byte-verified artifact reuse, streaming canonical
  identity checks, indexed Gate history and unchanged Task observations. Artifact corruption and
  lease changes remain checked; status and timeout semantics are unchanged. Extend the full CLI
  benchmark across artifact, event and historical Task sizes, reporting total CPU, wall and RSS.
  See the [decision](../docs/adr/2026-11-10-reuse-validated-artifacts-for-task-observation.md).

- Pi now retains a bounded, sanitized terminal SDK diagnostic, including assistant errors after a
  completed tool call. A failed Attempt with finalized native usage and non-aborted SDK settlement
  retains complete accounting and its exact AF charge, without a misleading incomplete-billing or
  malformed-reply failure. Successful final replies still require successful settlement. The host
  protocol is now `af.pi-host/7`; version 6 and earlier fail closed.
- Pi classifies original terminal errors before withholding private diagnostic text, preserving
  quota, authentication and network failures. Bounded structured error `type` and `code` fields
  preserve rate-limit and unavailable-model classifications even with neutral messages; these
  fields stay out of diagnostic text. Diagnostics also withhold configured header values named
  `type` and secrets from captured credential files. Real-host regressions cover selected OAuth
  credentials and linked credential files as terminal errors, checking operator output, retained
  artifacts and failure categories alongside the structured-error cases.

- Pi withholds configured Bearer and Basic credentials when terminal errors echo their private
  components without the authorization scheme. Unsupported or compound authorization values and
  unrepresentable Basic credentials withhold all diagnostic text. Complete native charge and
  failure categories remain available when the diagnostic is withheld.

- Pi withholds short credential-source URL query secrets when provider errors echo only their
  decoded values, including repeated parameters; unrepresentable secrets withhold all diagnostics.
- Failed native Attempts retain a versioned, context-bound `af/NativeFailureEvidence@1` artifact.
  Task reports use the final validated category independently of diagnostic text and complete
  accounting: a rate-limit error mentioning `model_unavailable` reports `provider_capacity` while
  preserving its safe diagnostic and exact charge.

- Create integration-test homes and Cargo's test temp directory with private permissions even
  when a Scenario fixture starts with a permissive umask, keeping Provider gate checks reliable.

- In the Task inspector, `h` now follows Escape: back out of an artifact or detail/activity view,
  then return to the focused home sidebar with the same Task selected. Left-arrow still navigates
  to a parent or collapses a step.

- Improve Task inspector navigation with latest-Attempt selection, page keys, BackTab and artifact
  opening from the Artifacts and History views.

- Open a Task in a two-pane inspector with navigation through its recorded steps and Attempts.
  The inspector explains when live output is unavailable; see
  [the decision](../docs/adr/2026-11-10-inspect-task-attempts.md).

- The Task inspector shows live Codex command, file-change and tool activity as bounded metadata,
  with Worker identity, activity age and explicit missing, stale or truncated observations. Enter
  follows an Attempt's activity, scrolling pauses with a new-notification count, and `G` resumes
  at the bottom. Focus, page movement and artifact navigation remain available at 80x24; raw
  Provider content retains its existing credential gate. Other runners explicitly report activity
  unavailable. See the [activity decision](../docs/adr/2026-11-10-publish-safe-task-activity.md).

- The TUI starts with visible, focused left navigation at every supported terminal size,
  including 80x24. Explicitly hiding the sidebar survives resize. Tasks open with their state
  navigation focused; Enter/l expand steps and Attempts, and Tab/h/Esc return from activity.
  Scrolling help preserves the previous focus, and background Store regrouping preserves a
  sidebar selection browsing elsewhere.

- Validate the complete Task wait status observation before timeout and settled returns,
  including newly built views and final Gate-history reads. Reconstruct changed observations
  before choosing an exit code, retaining the oldest display stream prefixes across reads.
  Deterministic source-built CLI regressions complete Tasks during initial/refreshed view
  construction and actual final history reads with an expired timeout, and cover settled
  returns. The 250 ms polling interval and historical performance claims remain unchanged.
  [Decision](../docs/adr/2026-11-11-bracket-native-task-display-observations.md).

Task wait now checks indexed Gate-history discovery across final document construction and
artifact verification, detecting new winning checks on other Tasks even when they previously
had no matching history or could not win. A bounded connection-local SQLite observation also
detects collection and row changes without adding history scans to unchanged polling. Exact
artifact checks, native Task semantics and public formats are preserved. See the proposed
[observation decision](../docs/adr/2026-11-11-bracket-native-task-display-observations.md).

Restore the original 10,000-event/9,997-renewal CLI and projection fixtures alongside all six
waiter fixtures, using bounded clock-eligibility coordination before one protected renewal write.
Restore the persistence diagnostic's 100 renewals and four-event prefix; `persistence_fs_v3`
explicitly measures clock coordination and is not timing-comparable with v1. Separate the original
waiter writer from the renewal seed, regenerate the golden evidence and protected harness inventory,
and preserve production lease rules, budgets and exact output oracles. See the
[decision](../docs/adr/2026-11-11-preserve-renewal-performance-workloads.md).

Stage seven issue-oriented operator Pipeline selections with exact personal model roles, native
accepted diagnosis/design composition, measured performance acceptance and shared read-only
verification. Add a catalog launcher, migration inventory, cumulative pilot reconciliation and
native planning fixtures. Installation is a reviewed authority change after verification; no
historical Task, remote reference or credential is changed. See
[the decision](../docs/adr/2026-11-11-issue-oriented-operator-pipelines.md).

Repair installed-catalog integration with an exact 13-Worker role/model/effort/personal-account
audit, current staged triage rubrics and pins, and generic digest/schema tests independent of
retired installed directories, preserving generic Pi, verification and performance contracts as
explicit fixtures. Document the versioned local plan/validation/confirmation recipe;
activation remains a separate root operation. No live quality or performance savings are claimed.

- Supply the required `standard` fact in the known-fix, research-fix and verification Task
  examples. Native planning tests now read all five shipped Task examples, retain missing-fact
  and accepted-research refusals, and preserve Pipeline roles, gates and budgets.

- Keep the private issue-workflow test catalog writable when its sealed source fixture is
  read-only, without changing the source fixture's bytes or permissions.

- Fix Pi setup and status refusing a machine-local SDK or Node installation beneath the invocation
  directory when it is outside any Git repository. Repository-owned installations remain refused
  before execution. Repository discovery uses an admitted system Git, never an executable from
  PATH, and runs once per setup or probe operation.

- Restore three-field native Task planning with the staged `bugfix/default-codex` default,
  preserving its four personal-account roles, limits and mandatory local gates. Isolate generic
  remote twin planning fixtures from retired installed catalog choices.

- Bind issue workflow verification to the original goal and structured acceptance, and reconcile
  pilot costs only from checked native source, continuation and research stage provenance.

- Bind diagnosis and design to the exact implementation issue goal and structured acceptance
  through native Requirements. Composition and reconciliation refuse missing or substituted
  issue contracts, while report acceptance remains separate from implementation acceptance.

- Bind issue workflow roles to their exact declared Workers and pin approved local code and report
  policies across installation, template composition, native plan inspection and reconciliation.
  Correct the default known-fix inspection recipe and add authority substitution regressions.

- Bind issue workflow inspection plans and graphs to checked native artifacts and Task revisions;
  refuse installed or captured settings drift, including retired default selectors.
- Correct active Task help and operator examples, and show performance research before baseline,
  internal code Review and measurement acceptance before final whole-change verification.

- Correct the installed Pipelines’ required and optional research-report input documentation.
- Resolve the operator-selection help fixture from `AF_WORKSPACE_ROOT` before the compile-time
  workspace so cached gate binaries can use the current source tree.

- Bind pilot issue URLs to original native structured requirements and refuse PR links to another
  repository. Reconciliation output version 2 explicitly marks declared PR associations unverified
  and records that no remote lookup occurred; local unlinked Tasks remain available.

- Reject issue workflow plans and reconciliation with altered captured catalogs or Review
  acceptance policy, including a weakened severity gate. Preserve native report-only authority.

- Create af-owned runtime roots and missing warm-cache parents privately under group-write
  umasks. Make Provider and triage permission fixtures explicit and prove clean-host doctor
  discovery ignores host Provider launchers, preserving all directory safety refusals
  ([decision](../docs/adr/2026-11-11-create-private-runtime-directories-and-explicit-permission-fixtures.md)).

- Refresh staged operator authority to nine public routes with Kimi light bugfix as default,
  Kimi light implementation, design-only Astra/Terra/Kimi/Sol acceptance and small-bottleneck Kimi
  performance research. Use distinct Terra6.1 high bugs and correctness Workers with their
  existing prompts, and Astra medium evaluation. Preserve source-writer independence and local gates. New launcher
  planning refuses superseded or unavailable model catalogs; historical inspection remains possible.
  See [the decision](docs/adr/2026-11-12-refresh-issue-workflow-model-families.md).

- Bound native Ant history under the unchanged 16 MiB journal limit. Retain recent/latest and open
  work, expose compact provenance and exact accounting, expire eligible old output-index rows, and
  reserve native Run capacity before dispatch so admission pressure cannot consume settlement space.
  Completed bodies that cannot fit are explicitly unavailable with settled effect/charge authority
  retained. Store/state/inspection/list generations are 8/7/2/7 and refuse previous shapes without
  migration; Scenario definitions and Ant pins are unchanged. Preserve raw Markdown, daily/interval
  scheduling and the scheduler stop-race fix. See the
  [decision](../docs/adr/2026-11-11-bound-native-ant-retention-and-settlement-capacity.md).

- Fix Ant rolling admission after native charge overruns: retained and retired charges now saturate
  the entire budget comparison, recording `skipped_budget` and advancing the durable cursor.
  Preserve exact cumulative accounting, unknown reservations and conservative expiry. See the
  [decision](../docs/adr/2026-11-11-saturate-complete-ant-rolling-admission.md).

- Keep computed Scenario Run accounting exact in u128 when multiple native Task charges exceed
  u64 in aggregate. Reconciliation, validation and retention preserve every charge; rolling Ant
  admission records `skipped_budget` and advances its cursor. See the
  [clarification](../docs/adr/2026-11-12-keep-within-run-accounting-wide.md).

- Preserve exact recovered Scenario charges through goal roadmap reconciliation and replay,
  including totals above u64. Keep unrelated unknown reservations and refuse later over-budget
  admission. Roadmap/list v3 expose decimal actual totals; Scenario Store v9 refuses older state.
  See the [decision](../docs/adr/2026-11-12-preserve-exact-roadmap-overruns.md).

- Add explicit fixed-rate Ant intervals down to one second and foreground scheduler run/stop/status,
  preserving daily timezone schedules, bounded missed ticks and one active Run per Ant.
- Add generic named Markdown result documents, author-defined tables and prose, read-only watch,
  freshness metadata and atomic file output. Ant contracts use generation 6 and Scenario Stores 7;
  previous generations are refused without migration. See
  [the decision](docs/adr/2026-11-11-native-intervals-and-recorded-result-markdown.md).
- Remove caller-only `owner-impl` packages and provider bindings from shipped authority;
  retain the Task's separately captured execution authority and unchanged catalog audits.

- Serialize foreground scheduler lease acquisition and row initialization with stop requests, so
  first startup and restart cannot erase an acknowledged stop. Preserve later explicit restart.
- Add explicit `--raw-markdown --observed-output PORT --stale-after-ms N` result presentation for
  already-authored named text, using a separate recorded observation time without JSON wrapping.
  Keep structured rendering, freshness, terminal-control protection and read-only watch behavior.
  See [the proposed decision](docs/adr/2026-11-11-serialize-scheduler-start-and-select-recorded-markdown.md).
- Sustained Store retention remains unresolved; the unchanged 16 MiB journal can still exhaust.
  These repairs alone do not establish #796/#797 requirements acceptance.

- Synchronize current triage examples and exact catalog audits with the approved Kimi light
  default, design roles and Terra reviews, preserving independent negative mutation checks.

- Keep generic help independent of operator catalogs and budgets, with captured plan inspection
  guidance. Admit report evaluation dependencies by typed contracts and exact graph producers,
  allowing consuming projects to choose their own required verifier names and counts.

- Require report verifier results to retain every declared prior evaluation, checking both
  the Worker retention contract and the exact dependency artifact IDs at output admission.

- Refuse missing or malformed original issue contracts before direct operator design planning.
- Correct the default Pipeline label to advertise Terra high for both bugs and correctness.

- Fix design-only issue Workflow reconciliation to treat an omitted native unknown-usage count
  as zero.

- Capture exactly pinned local Worker packages relative to the original Scenario `--bindings`
  file. Fresh Tasks restore sealed native authority after local paths are moved or deleted;
  durable template references retain the closure through Task collection. Committed Pipelines,
  default constraints, canonical Provider admission and exact Scenario approval remain native.
  Version 1 Task templates and pin envelopes are refused: re-pin and confirm the new identity.
  See the [decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Wrap immutable Scenario template help prose so every `af help scenarios` line fits 100 columns.

- Correct the production Scenario planning test to require canonical bindings with no local packages.

- Require the exact durable native template pin before fresh Scenario Task planning, preventing
  substitution of another committed authority even with a machine policy grant. Version every
  enclosing Scenario and Ant contract and refuse earlier shapes; machine policy stays version 5.
  See the [decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Create Scenario template pins atomically under concurrent pinning and validate the exact durable
  record before acknowledging an existing pin. Cover sealed local Worker contract and model
  independence refusals after deleting the original packages. See the
  [decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Keep Scenario template capture and pin publication under a process-owned CAS reservation,
  validating captured Worker packages before publication so concurrent Task collection cannot
  remove their closure, including reused objects. Reject corrupt pin sequences without changing
  history. See the [sealed authority decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Keep SQLite available for unrelated Task heartbeats during Scenario template capture while
  protecting new and reused authority objects from collection through durable publication.
  Refuse pin timestamps and optional metadata that the native writer never emits. See the
  [template authority decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Keep unrelated Task heartbeats running during final Scenario template artifact verification.
  Verify template bytes before the SQLite transaction and publish reservation-protected references
  without filesystem reads under its writer lock; ordinary append retains its reference checks.
  See the [template authority decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

- Validate Scenario template pins with at most two indexed history entries and bounded event
  bytes, preserving canonical pin checks without replaying corrupt streams under the Store writer
  lock. Unrelated Task heartbeats remain available during pinning. See the
  [Scenario authority decision](../docs/adr/2026-11-13-seal-local-worker-authority-in-scenario-templates.md).

Allow owner-owned Codex wake sockets with mode `0777` inside a canonical owner-private parent
directory, matching the demonstrated Codex 0.167.2 daemon layout. Preserve pinned socket identity,
peer authentication and all route authority checks; extend deterministic compatibility and
negative authority coverage. See the proposed
[decision](../docs/adr/2026-11-13-admit-codex-sockets-under-private-parents.md).
Final live host certification remains pending.

Complete the existing command-effects catalog for all seven `af task wake` commands, restoring
`af help --json` and its wake subtree. Metadata distinguishes read-only inspection, durable
notification writes, grant files, machine session bindings and granted Codex queue effects.
AF driving remains token-free; host inference uses its separate original-session grant and limits.
Catalog and public help regressions preserve the existing catalog contract and wake behavior.

Opt-in Linux Task wakes now expose explicit original-session owner grants, registration before
notification-enabled detached launch, finite foreground draining, inspection and revocation,
with a durable Store receiver, fenced retries and sticky native-admission uncertainty. Production
Pi follow-up and Codex existing-session queue bridges use pinned owner installation authority;
Claude remains unavailable and final live certification is pending. Expiry closes unextracted
subscriptions so collection can proceed, and finite retention compacts packets while preserving
bounded uncertainty tombstones. See the [decision](../docs/adr/2026-11-13-drive-opt-in-local-task-wakes.md)
and [setup and recovery](../docs/task-wake.md).

Add host-neutral Task wake contract and checked lifecycle projection foundations for issue #765,
sharing semantic state with CLI inspection and preserving ordered waiting, resumed and finished
history. Separate delivery and admission receipts retain uncertainty without granting effects.
These foundations add no automatic wake delivery, driver, host integration or dispatch change;
see the [foundation decision](../docs/adr/2026-11-13-project-checked-task-wake-foundations.md).

- Repair duplicate Task wake boundaries from maintenance leases and allow checked histories longer
  than one scan page to advance. Add bounded internal Store registration, atomic checkpoint/outbox
  persistence and a collection barrier with historical inspection. Automatic detached wakes,
  authenticated host delivery and retention compaction remain unimplemented; see the
  [proposed decision](../docs/adr/2026-11-13-persist-checked-task-wake-pages.md).

- Propose durable Task wake subscriptions and add offline-first, opt-in host capability experiments
  with bounded marker evidence and deterministic stand-in tests. Pi has an experimental extension;
  Codex/Claude refuse unproved original-session routes. This does not add production automatic wakes.
  Replaying Pi evidence re-establishes retained file and directory durability before returning
  receipts; failed recovery refuses while preserving the no-resend fence and unknown native admission.

Fix wake drain starvation by persisting bounded extraction and native-route traversal positions
across invocations and restart. Fence Pi attachments and pending callbacks on disconnect, shutdown
and reconnect so old operations cannot send or change a replacement attachment. Deterministic CLI,
Store restart, schema parity and delayed-callback regressions preserve existing expiry, ordering,
backoff and uncertain-admission safeguards. See the proposed
[decision](../docs/adr/2026-11-13-fence-wake-attachments-and-persist-fair-drain-progress.md).
Live host certification remains pending; no service or host activation is added.

Repair Pi wakes claimed before an idle-to-busy transition by using the original session's followUp
queue while retaining attachment fencing. Reserve Codex preflight attempts and backoff durably
before endpoint contact, fence competing senders, and enforce native order over committed outbox
packets across subscriptions, including unclaimed packets. Add deterministic callback, restart,
contention, endpoint and reversed-claim regressions. Live Pi/Codex certification remains pending;
Claude automatic wake remains unavailable. See the proposed
[decision](../docs/adr/2026-11-13-reserve-native-wake-preflight-and-order-committed-packets.md).

Fix #911: native wake ordering now skips only validated expired or revoked routes. Missing,
corrupt, substituted or foreign Store routes and database errors stop later native reservation
and admission, preserving the earlier packet's recovery and the original session's uncertainty
fence. Deterministic Store and public-writer regressions cover restart, repair and valid
expiry/revocation. See the [decision](../docs/adr/2026-11-14-refuse-invalid-routes-before-native-wake-admission.md).
Live Pi/Codex certification remains separate; Claude live testing remains deferred.

- Add `./dev release` planning, RC execution, status and resume with exact fetched-source
  identity, isolated preparation, durable receipts and normal protected PR/check/merge semantics.
  `make release` and the shell entry point share this implementation. Replace the RC Python
  allowlist with an exact schema/fixture declaration generated during preparation; retain
  signed publication and separate human-reviewed pin adoption. Publication retries reconcile
  matching drafts/assets and signed provenance instead of clobbering releases.
- Drive default RC and resume invocations through pending checks, merge and signed publication
  with bounded polling and a six-hour timeout. Preserve recoverable waiting state on interruption
  or timeout; fail promptly on release workflow failures while keeping pin adoption independent.
- Refresh the exact release capability declaration for the captured current-main schemas and
  fixtures; retain contract drift refusal and executable contract/harness preflight checks.
- Bind exact release PR CI independently of formally required statuses, retain optional class
  exemptions, and refuse cuts without server-enforced strict base freshness. Require separate
  administrator setup; never change protections. Retain original signed bundles across publication
  retries, report missing pin credentials independently, and validate version-independent fixtures
  plus the real telemetry contract regression in the release gate.
- Bind release PR acceptance to the digest-verified exact-attempt validation plan, approved
  base/candidate merge tree, source catalog and authorized profile; wait through opened-fast versus
  labeled-full races. Require the complete Linux/macOS class and conditional job roster with exact
  skip semantics and paginated collection completeness. Support bare and ref-qualified canonical
  workflow paths with immutable workflow identity in CI and signed-bundle restoration.
- Recheck the complete exact-source CI run collection before accepting release checks, waiting
  when newer evidence appears. Wait through cancellation before a plan is retained; reject
  cancelled or failed validation once its plan establishes the authorized profile.

- Fix release CLI test fixtures copied from sealed read-only source: keep disposable schema
  files and owned directories writable and avoid copying required feature files twice. Cover
  contract edit, create and delete operations and release planning against read-only source
  files and directories without changing source bytes or permissions.

- Repair gate and timing-report fixtures to select Makefile build/test targets independently
  of release comments, retaining runner conditionals and all existing gate assertions.

- Require two matching bounded release-list traversals and refuse ambiguous missing pagination
  metadata instead of trusting empty probes, preserving reserved identities and signed recovery.

- Retain advertised last-page evidence throughout release inventory traversal; refuse missing
  next links that could hide later releases, contradictory ends and malformed pagination.

- Release retries require the original signed bundle once any release record exists, even an
  empty draft, and refuse every conflicting asset byte, including a different valid signature.
  Bounded complete release and secret-name lookup prevents page-boundary identity reuse and
  false signing or pin-readiness failures, including releases whose Git refs were deleted.

- Release preflight requires the current Ant/Scenario contracts and captured local Worker
  authority. Refresh the exact schema/fixture declaration for the integrated source; retired
  or foreign contracts still refuse before release preparation.

- Release preflight validates required schemas' declared contract identities, refusing foreign or
  malformed contracts even when the expected identity remains elsewhere in reviewed schema bytes.

- Install minisign in the shared Linux/macOS validation base job before release checks, keeping
  the real signed release recovery regression mandatory on hosted runners.

- Release initialization automatically seeds safe same-repository local Git objects through an
  isolated bundle, while requiring authoritative remote main/tag acquisition. Stderr reports cache
  and fetch progress, and read-only status distinguishes active initialization from a missing run.

- Fix developer release planning to request repository metadata without a trailing slash,
  preserving nested API paths and query strings.

- Isolate durable Pi wake polling progress per authenticated route, preserving foreground drain
  fairness and earlier-packet session order across alternating sessions and restarts. Account and
  expire bounded route hints without clearing uncertain admission. Add adversarial public CLI and
  closed-contract/scope regressions; preserve the #928 publication and single-route #929 tests.
  See [the proposed decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-14-isolate-pi-wake-route-traversal.md).

- Publish the machine wake Store's complete directory ancestry before acknowledging original-session
  authority, failing closed on sync errors and recovering preexisting unsynced directories. Rotate
  attached Pi polling durably across all registrations on the selected route so earlier unclaimed
  packets progress after backoff without a separate drain. Preserve native order and uncertainty;
  deterministic fixtures cover sync failures, restart and cross-Store refusal. Live certification
  remains pending. See [the decision](../docs/adr/2026-11-14-publish-wake-session-ancestry-and-rotate-pi-registrations.md).

- Capture the selected Pi wake registration in the same transaction that reserves its route
  visit, so a concurrent first registration cannot terminate attached polling. Add a deterministic
  authenticated public CLI race regression and retain downstream authority and delivery fences.
  See [the proposed decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-15-capture-pi-wake-registration-with-traversal-reservation.md).

- Match complete Task/run recorder identities so prefix-related Tasks sharing a Store cannot block
  wake extraction. Defer only typed, checked pre-native observation/checkpoint conflicts as empty Pi
  polls within the existing attachment bounds; preserve terminal corruption/authority refusals and
  native uncertainty. Add authenticated CLI interleaving and production hook recording regressions.
  See [the decision](../docs/adr/2026-11-15-defer-only-checked-pre-native-wake-contention.md).

- Revalidate current checked source, subscription, checkpoint and exact Task recorder evidence before deferring Pi wake reconciliation after an inner projection, cursor or public run/cancellation recorder race. Preserve finite attachment polling, atomic page rollback, authority refusals and native no-resend fences. See the [proposed decision](../docs/adr/2026-11-15-revalidate-all-pre-native-wake-contention.md); final live host certification remains pending.

- Keep attached Pi wake polling alive across checked source/checkpoint clock races, after fresh
  serialized validation, and publish Linux run/cancellation recorders atomically without exposing
  a second hard link. Invalid clocks, corrupt evidence and native admission uncertainty still
  refuse safely. See the proposed [decision](../docs/adr/2026-11-15-capture-coherent-wake-clocks-and-publish-single-link-recorders.md).

- Validate retained wake scope, checked boundaries, provenance and stored progress before both
  checkpoint restoration and cancellation-driven replay, and again inside page commit; reject
  live clock rollback through the final serialized contention check. Deterministic CLI regressions
  cover genuine cancellation, retained corruption, all three clock samples and later completion;
  native uncertainty and finite polling remain unchanged. See the
  [proposed decision](../docs/adr/2026-11-15-validate-retained-wakes-before-rebuild-and-fence-every-clock.md).

- Publish release CLI fixture database updates atomically so interruption polling reads complete
  JSON, with isolated controlled writer coverage that creates no Git repository or child process.

- Make the standalone pin-only guard reuse the preparation helper's semantic and byte validator.
  Unknown `[af]` fields in either lock are refused, including additions, changes and removals;
  valid version/digest updates still preserve every non-pin table and byte.

- Check the prospective release pin from exact fetched source before planning and costly validation.
  Explicit `--new` can archive conclusively failed local prepublication runs with complete,
  collision-safe bounded receipts; uncertain or publication-attempted runs still refuse recovery.
- Prepare published-release pin PRs from complete signed target digests, including archive-only
  releases, verifying provenance when declared and preserving Task authority and all other lock
  bytes without installing or activating a release.
- Refuse archival recovery for completed validation receipts with missing, reordered or foreign
  commands, sharing the writer's exact gate target transformation. Recognize already-pinned signed
  releases despite valid pin formatting, while retaining exact bytes for published branch reuse.
- Preserve indented and quoted Worker/Pipeline tables byte for byte during signed pin refresh.
  Validate full TOML, exact signed pin and unchanged non-pin content before atomic replacement;
  pin-only and published-branch guards also refuse indented non-pin tampering.

- Refuse checksum-consistent retained wake checkpoints with invalid through/lease references,
  stale or non-lease boundaries, or altered rolling source fingerprints before cancellation
  rebuild, atomic replacement or pre-native deferral. Share source hashing and lease-role rules
  with projection, preserving bounded replay, legitimate cancellation progress and native
  uncertainty fences. See the proposed
  [retained-history decision](../docs/adr/2026-11-15-verify-retained-wake-history-references.md).

- Authenticate retained wake continuations independently of SQLite checksums before restoration,
  changed-facts rebuild, replacement and contention deferral; refuse earlier unsealed state.
  Pin delayed Pi polling and callbacks to captured configuration and protect native executable
  pathnames through every directory ancestor, preserving trusted sticky-directory installations.

- Bind development-flow performance evidence to the planned cold or primed cache treatment
  for both transferred container evidence and trusted local samples.

Port the opt-in long-running default-light development workload to current native Task/Review
packages, retaining three Tasks, two continuations, real Cargo/cache evidence and independent
verification. Add bounded supervisor-to-host evidence transfer and isolated compilation-based
calibration dose, with current schemas and focused refusal regressions. Keep ordinary tiers and
root authority unchanged; provision the actual namespace probe only in explicit Docker validation.
The [design](../docs/design/long-running-development-flow.md) remains proposed; host measurements
and provisioned runtime validation follow delivery. No performance or activation claim is made.

Restore the 20-minute cold-build allowance for ordinary performance tiers and scope the
45-minute allowance to the opt-in long-running tier. Suite `/6` refuses prior registry shapes;
run plans freeze the selected allowance without relaxing sampling windows or deadlines. Repair
ordinary supervisor evidence and synthetic release-source fixtures while retaining strict refusals.
Regenerate synthetic comparison identities for the versioned registry, preserving every verdict.

- Bind original-session wake authority to the Linux OS account's fixed home state location across
  HOME/XDG/Task Store changes, include it in every machine inventory, and retain its existing
  bounded durable uncertainty fences. Validate every Codex socket ancestor with the executable
  ancestry policy while preserving private socket parents, mode-0777 leaves and peer/inode checks.
  Pi/Codex live certification remains pending; Claude automatic wake remains unavailable.

- Preserve original-session wake authority through uninstall, purge, pruning and overlapping
  cleanup roots; refuse destructive purge when authority already exists and reserve its ancestry
  across first grants. Keep ordinary Tasks and storage available without a usable OS account while
  explicit wake admission refuses. Isolate final telemetry children and Linux release measurement
  accounts without changing production authority selection or measured AF intervals. See the
  [decision](../docs/adr/2026-11-15-preserve-optional-wake-authority-through-cleanup-and-measurement.md).

- Resolve the account-resolver fixture through the runtime workspace root, and prepare private
  directory mounts before local release smoke and telemetry execution so unmapped host ancestry
  cannot replace the exact native missing-provider receipt with an ownership refusal. Original
  files, private Store data, permissions, accounting and final-child isolation remain intact.

Private release-smoke and local telemetry account namespaces now bind required path branches without
listing ambient siblings. Safe search-only ancestors work, and populated parents cannot inflate
mount argv past ARG_MAX. Required-gate final-child coverage exercises built-AF native-account
inventory, Task planning and the exact missing-provider smoke receipt under non-root tmp-style and
home-style fixtures, retaining external account isolation and production ownership checks. See the
[namespace branch decision](../docs/adr/2026-11-16-bind-only-required-measurement-namespace-branches.md).

- RC creation now runs only release metadata checks locally for both fast and full profiles.
  Broad validation remains mandatory in exact-source Linux/macOS hosted CI and the protected
  publication workflow. Ordered local receipts, recovery checks, signatures and separate pin
  adoption remain required; profile selection controls hosted coverage without rewriting local
  commands. Cargo-nextest and Node/npx are no longer RC prerequisites. No measured speedup is claimed.
- Preserve the shared run-owned gate target renderer for captured policies that declare a gate.
  Explicit prepublication recovery archives their completed receipts unchanged, while refusing
  foreign targets, incomplete commands and later publication intent. New RC policies stay metadata-only.

- Repair measurement namespace construction for runtime-overlapping private ancestry, relative
  and joined-option inputs, symlink-aware parent traversal and explicit persistent reports. Keep
  temporary directory containers on their original filesystem and remove launch-owned backing
  state after teardown. Extend required non-root AF inventory, planning, release-smoke and actual
  script/executor regressions without changing measured argv, authority checks or wake delivery
  semantics. See the [decision](../docs/adr/2026-11-16-declare-measurement-paths-and-preserve-their-filesystems.md).

- Version the expanded performance tier contracts together: `af.perf-executor/5`,
  `af.perf-history/2`, `af.perf-equivalence/2` and `af.perf-schedule/3`. Readers reject prior
  identities, including standard-tier records, under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).
  Synchronize schemas, fixtures and release/harness declarations without changing tier rules,
  measurement algorithms or publication authority. No performance improvement is claimed.
- Admit exact project-owned native and performance schema identities in release-controller
  preflight; malformed and foreign declarations still fail before candidate or remote effects.
- Make cleanup test HOME directories explicitly owner-private, including interrupted
  recreation, with a child-process umask 022 regression. Keep watcher test state and sockets
  in short canonical private `/var/tmp` fixtures, independently of ambient temporary-directory
  checkout markers; retain production account, checkout and audit Store guards.

- Recheck workspace publication identity and exact signed expiry after blocking observations,
  immediately before owned pushes and after HTTP connection establishment. Native accepted-Task
  regressions cover changed actors and expiry at both boundaries without external publication.
  See the [guard decision](../docs/adr/2026-11-16-recheck-owned-publication-after-identity-observations.md).
- Correct release-contract expectations for current Scenario/Ant generations and reject retired
  filenames and discriminators. Startup negative fixtures now include the immediately retired
  pin, Run and Store generations. No persisted format or authority is widened.
- Issue 834 Stage C remains incomplete: scoped accepted publication, durable preparation progress
  and continuous service driving are not implemented by this change.

Implementation Scenarios can publish first and same-PR repairs through the explicit
`publish_implementation_pr_v1` capability under owner-confirmed startup scope, without retaining
a signing key or requesting a later signature. Native proof binds exact accepted implementation
and independent whole-goal verification, original baseline and candidate provenance. Production
adapters recheck live authority at mutation boundaries and reconcile retained publication effects.
Generic signed and performance capabilities and external human merge remain separate.
Generated frozen Python launchers preserve Unicode source with ASCII escapes under system Python.

Changed closed formats fail closed on upgrade. Continuous service/default cadence and the combined
whole-lifecycle proof remain deferred. See the
[decision](../docs/adr/2026-11-16-publish-implementation-under-native-startup-scope.md).

- Add a deterministic native nightly release Scenario with immutable tag input, asynchronous
  durable build/comparison/report/publication phases and a daily 03:00 Europe/Moscow Ant.
  Require the full verified native performance family; report measured regressions and block
  missing or incomplete evidence. Add explicit reviewed `baseline_ref` selection without fallback,
  offline deployment preparation and exact committed control/producer checks. Retire the old
  service chain and replace only the authorized nightly public signing identity. Refuse a selected
  source with a different embedded nightly key before build and on recovery/publication. See the
  [decision](../docs/adr/2026-11-16-orchestrate-native-nightly-releases.md).
- Authority compatibility: Combined Scenario/Bundle v9, Policy v8, Pin/Run/List v10, adapter
  request v7/response v3, Ant v10, Pin/Tick v11, State/List v12, inspection v7, Store v15 and
  nightly config v2 refuse earlier shapes.
  Finish or discard prior state and review new pins; interval scheduling and retention remain.
  Existing nightly clients can explicitly override the nightly public key; the stable key is unchanged.

Generic adapter receipt containers also advance to GitHub state v8 and Git workspace state v5
because they persist the new request version. Their signed publication authority is unchanged.

Telemetry smoke fixtures create owner-private measurement homes, native build directories and
diagnostic reader namespaces under the default umask, preserving account isolation checks.

- Describe the Run argument in `af scenario drive` and `af scenario driver-status` help.
- Install the pinned Rust toolchain and sccache before the telemetry measurement smoke builds
  its host supervisor, preserving the existing measurement and job deadlines.

- Fix the contained flow smoke probe's container name to satisfy strict durable telemetry
  ownership admission. Portable regressions exercise the real ownership fence before launch,
  exact cleanup settlement, failure propagation and retained uncertainty without Docker.

- Keep completed child Scenario deadlines out of retained driver expiry and wake scheduling.
  Parent waits can continue within their own unchanged elapsed, scope and resume limits after
  restart; completed evidence, dispatch identities and Task accounting remain retained.
- Add a journal-reopen regression covering the completed child and the still-enforced parent
  deadline. Existing native scoped lifecycle tests cover repairs, independent verification,
  one PR, delayed checks, uncertain publication and CLI restart with exact Task accounting;
  physical VM reboot, mid-Worker termination and live paid publication remain untested.
  See the [active-frame decision](../docs/adr/2026-11-17-bound-implementation-driving-to-active-frames.md).

Fix native nightly publication recovery by reading back the exact remote release and tag
and checking every asset against the sealed signed build and certified report. Refuse failed
publication receipts and a current tag pruned by retention, without repeated remote mutations.
The closed `af.nightly-publish/2` receipt durably records structured notification and pruning
failures, including release-list and release-delete failures. Version 1 receipts are refused;
standalone amendment and retention policy remain unchanged. Historical Review findings remain
historical evidence; this repair does not change their Ledger dispositions.

- Cover a real empty-Diff review binding failure together with a late Provider reservation
  overrun, preserving budget exhaustion in Task results, inspection and recovery.

- Report failed native Task operations as `execution_failed/kernel_execution` (exit 8),
  retaining the diagnostic and a command to inspect it. Empty Diff Subjects remain refused;
  resource exhaustion keeps its existing outcome and exit code. Public state documents take
  new versions; the persisted TaskResult shape is unchanged.

- Install the pinned sccache action in full validation's telemetry build smoke job so its
  host Cargo build can use the required compiler wrapper.

- Use the admitted telemetry container namespace for the owned live flow probe so full
  validation can exercise flow evidence and cleanup under the strict ownership fence.
- Align the real disk-refusal smoke with the current incomplete Task result and performance
  failure fixtures with exit 8 and exact finished/execution_failed/kernel_execution state;
  preserve budget/cancellation exits and all measurement, guard and containment assertions.

- Fix scoped implementation driver recovery after positively typed transient startup observations.
  Retain the exact retry cadence, consumed resume allowance and original deadlines across restart;
  keep credentials, authority, integrity and resource refusals fail closed. Validate publication
  cadence against every enclosing invocation path, including shared children. Driver 2 and Store 16
  refuse prior shapes without migration. Generic signed and nightly publication remain unchanged.
  See the [decision](../docs/adr/2026-11-17-retry-typed-startup-observations-within-enclosing-bounds.md).

- Wrap the combined Scenario contract versions and composition decision link in `af help scenarios`
  within 100 columns, preserving the current versions and linked decision.

- Settle container creation before starting Gate or Worker payloads, remove only acknowledged
  daemon IDs, and preserve writable roots when creation or cleanup remains uncertain.
- Version Worker storage recovery intents to `af.worker-storage/2` with durable creation fences;
  earlier intents fail closed. Execution and cleanup deadlines and containment bounds stay fixed.
- Update crash and development test transports for create/start: stop only after the durable
  workload ID, forward helpers unchanged, and execute only stored commands in their private context.
- Admit start clients against the original absolute deadline at the shared process spawn boundary,
  including launch and retry time; expired or cancelled admission starts no client.
- Recover acknowledged containers already removed before a crash by requiring a bounded, successful,
  complete exact-ID listing in the same private daemon context; uncertain intents remain preserved.
- Model exact-ID presence probes in the cancellation test transport without starting a payload,
  preserving the existing cancellation and cleanup confirmation bounds.
- Separate create-client admission from settlement: original expiry/cancellation closes every
  spawn attempt and busy retry, while an admitted client may still acknowledge within the shared
  cleanup allowance. Preserve uncertain post-spawn ownership and test both sides of this boundary.

- Correct the telemetry runtime smoke test to require `incomplete` for a disk preflight refusal,
  matching native non-budget failure classification. Keep the exact disk refusal, inconclusive
  acceptance, single attempt, runtime evidence and cleanup checks. Offline regressions exercise
  the smoke assertion path; they do not establish a new contained runtime or durability result.

- Coordinate release CLI fixture controls with current-driver observations before advancing
  merge and publication. Preserve exact validation receipts and exactly-once effects across
  interruption and resume, with waits outside the fixture database transaction.
- Bound driver wait and output-drain joins by one deadline, preserve split UTF-8 output,
  and release late barrier children when their owning driver exits.
- Run six native publication/recovery fixtures under the existing real-time test
  exclusivity rule. Preserve all deadlines, cadence, faults and accounting assertions;
  show retained driver status if cancellation shutdown reaches its deadline.
- Keep native fixture source probes from writing bytecode into the shared measurement
  library; copied measurement authority continues to reject bytecode caches.
- Notice recorded Scenario cancellation during the existing idle sleep chunks and drain
  its checked handoff without consuming or refunding the next dispatch reservation.

- Create owner-private dedicated measurement homes in the live Docker smoke and cleanup
  fixtures regardless of CI umask, preserving private account isolation and cleanup checks.
- Supply the current release declaration and its source parent in the nightly-tag rejection
  fixture so it exercises tag validation rather than failing on a missing contract file.
- Regenerate the protected performance harness inventory and staged policy for these fixture
  changes, preserving the release harness check and all protected inputs.
- Explicitly model Linux in the release launcher's account-mount contract fixture and cover
  Darwin's unchanged command path without Linux account files or mount preparation.
- Canonicalize the private wake recorder fixture on macOS and test Linux seal durability
  separately from non-Linux refusal without allocating wake identity or provenance keys.

Compose issue 834's scoped, bounded implementation repair/publication driver with PR1037's
native nightly release and daily Ant recovery. Preserve completed-child deadline handling,
fresh mutation guards, external nightly signing and exact native accounting. See the
[combined contract decision](../docs/adr/2026-11-17-compose-scoped-implementation-and-native-nightly-contracts.md).

Authority compatibility: Scenario/Bundle 9, Policy 8, Pin/Run/List 10, Store 15,
adapter request 7/response 3, Ant 10, Pin/Tick 11, State/List 12, inspection 7,
workspace state 5 and GitHub state 8 replace both parents' closed shapes. Finish or discard
prior-version state; no migration, aliases or historical evidence rewriting. Isolated recovery
checks make no live paid Scenario or physical VM reboot claim.

- Add opt-in implementation Scenario startup scope with complete native template and machine
  prerequisite preflight before Task dispatch, plus live expiry checks independent of inspection
  time. Scope alone grants no publication authority. See
  [the startup decision](../docs/adr/2026-11-16-admit-implementation-startup-scope.md).

- Integrate the unaccepted issue 834 Scenario candidate with the current performance and
  release contracts. Preserve executor 5, history 2, equivalence 2 and schedule 3 ownership
  beside Scenario 8, policy 7 and Store 14; regenerate the combined capability and harness pins.
- Update the release controller identity fixtures to require the current Scenario identity
  while retaining current performance positives and strict retired-format rejection.
- Preserve native startup canonical paths, finite retained driver progress, independent
  verification and fresh publication guards. No historical evidence or Task acceptance is
  rewritten. CLI restart tests do not establish physical VM reboot or mid-Worker recovery.
- Keep embedded JSON and Scenario help within the public 100-column contract after adding
  the retained driver documentation.
- Exercise repeated foreground service starts against a corrupt journal: each exits with
  the checksum error and preserves the exact unreadable evidence without creating effects.
- Declare the existing driver and read-only status effects in the command catalog, keeping
  JSON help usable and checking the driver against resume effects.

- Add retained native Scenario driving with a 30000 ms idle cadence, two finite scoped
  publication checkpoints, atomic checkpoint/resume consumption, bounded resume allowance,
  durable blockers and restartable foreground service operation. Validate the complete schedule
  before paid startup and preserve immutable Task, repair and publication deadlines.
- Canonicalize the command-Worker refusal fixture from its native template pin, preserving
  strict source identity on aliased macOS temporary roots and zero-dispatch refusal.
  See the [driver decision](../docs/adr/2026-11-16-drive-scoped-implementation-with-retained-progress.md).

- Compose merged PR1064 Task failure/report contracts with scoped implementation and signed
  nightly Scenarios. Kernel failures retain truthful terminal receipts and never authorize
  code repair or publication; ordinary gate/review repairs keep their existing bounds.
- Version Scenario terminal evidence and its containing Stores, plans, Ants and adapter
  journals together, refusing earlier formats. Regenerate combined release and harness pins.
- Add native empty-Diff Scenario failure/restart coverage and schema parity for the new
  outcome; retain independent verification, accounting, driver and help-width contracts.
- Keep completed domain operations with inconclusive evidence under their existing terminal
  disposition; reserve the new fallback kernel-failure cause for incomplete execution.

- Scenario terminal Task evidence retains exact native identity, checks, reviewed continuation and
  accounting separately from accepted receipts, including available partial candidates after an Attempt wall. Native and CI repairs use finite fresh Tasks and a
  shared scoped repair allowance; verifier/report Tasks consume total bounds separately. See the
  [repair decision](../docs/adr/2026-11-16-route-terminal-native-outcomes-to-bounded-repairs.md).
- HTTP publication connects before its final signed-expiry guard and disables implicit reconnects.
  Guard refusals after dispatch retain reconciliation-only recovery. See the
  [transport decision](../docs/adr/2026-11-16-guard-scenario-http-mutations-after-connection.md).
- Authority compatibility: changed Scenario, Run, Ant and adapter journal generations fail closed;
  old Stores and plans are not migrated. Signed publication remains required; scoped publication,
  continuous driving and full lifecycle proof remain pending Stages C and D of issue 834.
- Generated implementation recipes require a separately pinned read-only whole-change verifier
  with the original base. Native verifier rejection, failed repair gates and CI failures share
  one finite repair allowance; terminal paths skip preparation, publication and cleanup.
- Preserve accepted read-only discovery reports with findings, and refuse previous adapter
  request/journal generations. Exact local command charges and coordinator accounting/restart
  tests do not claim nonzero paid-provider or complete service lifecycle proof.

- Reconcile Task wait validation reuse, indexed Gate history and full CLI benchmarks with the
  current crate and module layout. Preserve byte-level integrity checks, lease handoffs and total
  CPU, wall and RSS coverage. Isolate doctor regression tests from ambient Provider CLIs and
  check the precise setup hint both without Provider binaries and with a logged-out Codex CLI.
- Recheck compiled telemetry benchmark binaries by their bytes after copying, so a same-size
  mutation with unchanged metadata cannot pass binary admission.

- Reconcile waiter validation reuse, streaming canonicalization, indexed Gate history and all six
  full CLI waiter workloads with rc.3 native Task Review and current fixture contracts. Recheck
  Task and observed-stream watermarks after every display-artifact read so a concurrent completion
  refreshes status before timeout handling. Port evidence corruption/deletion regressions to native
  Review, retain isolated doctor hints and telemetry byte admission, and regenerate fixture evidence.
  [Decision](../docs/adr/2026-11-11-bracket-native-task-display-observations.md). Historical GNU CPU
  reductions are pre-reconciliation diagnostics; no rc.3 speedup is claimed.

- Fix the performance test readiness helper to consume a complete buffered PID record after
  driver exit, while rejecting missing, incomplete or invalid readiness and retaining cleanup
  safety checks. Wrap the Scenario port-type help paragraph to fit a 100-column terminal.
- Serialize release fixture database transactions so API observations retain concurrent CI-plan
  updates. Await recorded plan reads in the full-profile lifecycle test and include persisted
  release state and driver status in bounded wait failures.

- Complete passing workspace fixture benchmarks with stable additional head tests now succeed
  with explicit non-comparable evidence and no timing comparison. Equal workloads retain timing
  comparisons; missing samples, receipt failures, count drift and test loss remain refused.
  Benchmark evidence is version 2; earlier reports are refused under
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).
- Incorporate the exact merged main #1100 report correction: dated ADR collisions use complete
  identities and safe bounded warnings without obsolete renumbering or index instructions.

- Reconcile the added-tests benchmark correction with the fixed main container creation,
  admission and cleanup settlement changes, retaining strict native receipts and storage v2.
- Keep unequal passing workloads explicitly non-comparable and retain both durable telemetry
  owner regressions, including successful cleanup and preservation after uncertain removal.
- Preserve completed measurement/comparison domain dispositions separately from failed native
  invocations, with explicit public-state assertions in the experiment fixtures.

## [0.15.1-rc.3] - 2026-11-11

### Authority compatibility

Committed .af authority needs manual updates to the current native Task contracts (including af.pipeline/6 and af.task-kind/3), followed by refreshed package pins; see docs/design/current-contracts-and-task-review.md. Retired formats are refused without migration. Release installation, dispatch, rollback and retention remain supported.

### Changes

- release: v0.15.1-rc.2 (#761)
- refactor: consolidate current contracts and native Task Review (#787)
- Prepare rc.3 contract and deterministic diagnostic sample test (#793)

- Validate staged triage package pins with the current source build, using Cargo's configured
  target directory. An installed `af` on `PATH` can no longer select an older contract reader;
  missing build output fails explicitly. Digest assertions, private state and offline behavior
  remain required. Refresh the performance CLI receipt overlay's nested pins to the current
  Pipeline and TaskKind packages. See the
  [current-format consolidation](../docs/design/current-contracts-and-task-review.md).

- Remove 31 schema files with no current producer or reader, retain four candidates with concrete
  consumers and all feature-selected current formats, and repair performance schema ownership and
  earlier-version rejection checks. Record the
  [staged plan](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md),
  preserving release dispatch, rollback, retention, provenance and generic storage behavior.

- Consolidate Document and Report drafts into `af/DocumentDraft@3` with explicit source and
  repository citation kinds; Document Tasks still have no repository Snapshot and Report citations
  still resolve against their exact captured Snapshot. Retired draft formats are refused. See the
  [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).
- Use `af/TaskReviewSubject@3` with shared borrowed validation, retaining complete changed paths,
  exact base/head identities, bounded readable patches and reviewer assignments. Task source origins
  use `af.task-source-origin/3`, tagged `captured` or `bound`; bound outputs cannot claim a commit.
- Remove obsolete DTO conversions and correct internal Pipeline, plan and Provider admission names
  without changing their wire identities. Release dispatch, retention and storage remain unchanged.

- Re-pin Task runtime and telemetry fixture packages after the current contract consolidation,
  so locked review fixtures plan successfully and published package pins reproduce. Preserve
  test-populated placeholders and the assembled historical receipt overlay.

- Refresh the exact cold-Task document golden from two independent candidate runs after the
  intentional Task Pipeline format revision. Keep the full comparison, literal content identities
  and cold-cache checks; warm checks still preserve the current documents. See the
  [consolidation record](../docs/design/current-contracts-and-task-review.md).

- Align the Pipeline browser's exact declaration-tree regression with the current `1.0.1`
  fixture package, preserving nested-call, contract and authority assertions. See the
  [consolidation record](../docs/design/current-contracts-and-task-review.md).

- Use one current format for every Task Pipeline (`af.pipeline/6`), compiled graph
  (`af.compiled-task/5`, `af/CompiledTask@3`) and installed kind (`af.task-kind/3`). Project Briefs,
  bounded recovery and structural acceptance retain their explicit capabilities, authority and
  validation. The Pipeline discriminator requires its canonical string form. Retired formats are
  refused without migration; shipped packages and starters use
  the current formats. Task inspection is `af/task-inspection@19`, recorded-plan inspection is
  `af/task-plan-inspection@5`, and catalog contract fixtures use `af.catalog-contract-fixtures/2`.
  See the [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Use one current native Task benchmark contract, with exact source-schema, package-pin and
  binary-planner admission. Retire historical telemetry fixture overlays; retain release dispatch,
  rollback, retention, signing and generic storage management. Benchmark documents are `/3` and
  the experiment registry is `/4`.
- Port the Store benchmark to native Review with 1,000 checks over two bounded Tasks, each with four reviewers.
  Preserve original early-exit and disk-refusal diagnostics, canonical Evidence lifecycle telemetry,
  and exact negative human-decision proofs. Parse copyable onboarding commands across legitimate
  shell continuations, including long repository paths. See the
  [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Run the existing live sandbox probes, timeout cleanup and exact native Task/Review containment
  test from full `make check` and `scripts/verify.sh --profile full`, with hard failure when a
  runtime or proof is unavailable. Preserve Rust-only `make test`, selective e2e execution and
  gate-owned reports; regress actual sequential/parallel full routing and failure propagation.

- Restore human Review evidence, Demand satisfaction/reuse/waiver, resolutions, challenges,
  policy time and grouping through exact-plan-approved native decision Tasks. Original Review
  history, source/Base, charges and independent fix verification remain authoritative; no
  Campaign executor or generic Store append returns. This completes the human-operation part of
  the [native Review decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).
- Record native satisfaction/reuse and disposition telemetry from checked domain history,
  retaining original Evidence, Subject, Snapshot and producer/model attribution. Keep telemetry
  readers in the CLI consumer and retain truthful missing-prefix coverage.
- Update release-lock regression fixtures to the generated native Review scaffold and current
  zero-spend selection refusal without changing version enforcement or release management.

- Route the live native Task/Review containment test through the gate-owned nextest report
  store so it can execute against a read-only source Snapshot.

- Restore contained native Task checks through the shared container provider, with pinned-image
  admission and execution evidence, fail-closed runtime refusal and live Task/Review proof.
  The live target refuses an empty test selection and retains the sandbox escape probes.
- Keep unresolved original Findings visible in Review Ledger text, SARIF and versioned JSON
  (`af/review-ledger@2`), including current statuses, exact counts and original Report provenance.
- Replace retired stress-proof selections with native reuse, head-change waiver and actionable
  selector-refusal tests; retain dynamic-budget advisories and correct architecture/capability
  records under the [native consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Require a complete Review Round over every native Integration commit before Task acceptance,
  including embedded implementation and verification. Keep each Scatter child's exact Diff Subject,
  accept complete sharded Review through the common acceptance path, and deduplicate identical sealed
  edits while retaining original claims and refusing distinct overlaps.
- Version current Task Pipelines as `af.pipeline/6` and compiled graphs as `af.compiled-task/5` in
  `af/CompiledTask@3`, with closed shared schema definitions v4, real compiler parity and refreshed
  package pins and fixtures. Retired formats fail closed, as required by the
  [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Route `af review` planning, execution, inspection, Findings, accounting and continuation through
  native Tasks. Remove the Campaign execution/phase bridge and its separate browser pane; refuse
  retired Campaign selectors. Preserve shared canonical Review and generic storage contracts.
- Export admitted sealed proposed repairs independently of passing whole-Task acceptance or
  automatic nomination, checking their exact original Report/Finding, candidate and base.
- Version the changed closed graph, engine, inspection, transition, report and event contracts;
  add current native Review performance fixtures. The deletion-stage capability record identifies
  completed validation and remaining consumer/policy retirement work under the
  [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Correct active native Review guidance for fail-closed Report Scope, persisted Task conclusions,
  bounded convergence, Task state, typed proposals and checked Integration; preserve human
  authorization and canonical history/accounting guarantees. See the
  [native Review decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Generate standalone native Review and implementation authority in the common committed Task
  catalog during onboarding. Doctor validates current Task packages, reports bounded file
  locations and refuses links; retired Review definitions are no longer parsed by onboarding
  or the pipeline browser. Keep release pins and additive authority protection.
- Port release smoke and release-dispatch probes to current native commands and exact
  zero-Attempt Provider-refusal receipts, preserving release integrity assertions.
- Refuse empty native Review Diffs during planning as well as execution, document exact-plan
  resume, and show native Findings, coverage, accounting and history in the Tasks browser.
- Export sealed proposed repairs from negative Review Tasks, including credential-bearing
  authors and archived current-format plans. Check durable commit publication order for stale
  bases; `--allow-stale` grants patch export alone. This continues the
  [native Review consolidation](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md);
  Campaign Store lifecycle retirement remains incomplete in this candidate.

- Finish native Review retirement: remove Campaign bootstrap and Registry readers, retain shared
  canonical Ledger integrity, and continue standalone Reviews with exact Base, history, prior
  claims and truthful Task accounting within existing bounds. See the
  [decision](../docs/adr/2026-11-10-retire-campaign-bootstrap-and-continue-native-review.md).
- Project authority now requires `af.toml` version 2 and Task defaults; Campaign routing is
  refused. Provider model configuration prints current Worker and binding templates. Changed
  closed contracts use RunEvent@3 and provider-models@4; retired formats fail closed.

- Native Task Review acceptance now consumes the selected committed successor Round, or a later
  canonical Round carrying its exact history. A Select condition cannot hide successor Findings
  behind an earlier passing Review; embedded acceptance and Store finish/replay enforce the same
  boundary. Campaign Review remains available during the staged port.
- Captured engines use `af.task-engine/3`, Task inspection uses `af/task-inspection@19`, recorded
  plan inspection uses `af/task-plan-inspection@5`, and Experimental execution plans use
  `af/ExperimentExecutionPlan@2` with `af.experiment-execution-plan/2`. Their retired generations
  fail closed. See the [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md)
  and [implementation evidence](../docs/design/current-contracts-and-task-review.md).

- Native Review acceptance now preserves a committed Integration's Snapshot ancestry through
  later canonical Rounds and returns the selected checked head. Original-source, sibling and
  mismatched public-Snapshot substitutions are refused at assembly and Store finish/replay.
- Preserve no-commit source transport for an admitted SourceTree from an earlier Task while
  retaining exact authoritative Review evidence checks and embedded Snapshot binding.

- Record reproducible current native Review source counts: 396,961 Rust/Python source lines,
  a net reduction of 44,249 from original main, with tests, schemas and fixtures counted separately.

- Restore browser usage guidance for `af review tui` and its `tu` near miss without adding a
  Review command. The browser command line shows the same refusal.
- Clarify Task onboarding examples and validate them under their documented preconditions.
  Default onboarding already includes Task authority; use plain `af onboard` to validate it.
  `--tasks` continues to refuse existing Task settings without writing.

- Remove orphaned Campaign reviewer DTOs, package adapters and flat reply transport. Native
  Task adapters retain captured schemas, security flags, accounting and recovery.
- Refuse type-changed telemetry source schemas before reservation or build, preserve Evidence
  satisfaction before a same-batch waiver, and prove specific human-decision and unsupported
  core CLI release refusals. See the
  [consolidation decision](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Add native Task Proposal Integration, owned review Scatter and whole-Subject closure, with
  exact cumulative conclusion accounting, Worker disk-floor admission and recovery from
  interrupted publication. Preserve
  the temporary Campaign frontend while its CLI cutover is isolated in the next stage of the
  [contract and review consolidation](../docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md).

- Resolve ordinary, Project Brief and recovery parser fixtures through the runtime
  `AF_WORKSPACE_ROOT`, so cached test binaries use the current sandbox's current-format fixtures.
  See the [consolidation record](../docs/design/current-contracts-and-task-review.md).

- Keep fake Provider catalogs writable in their test-owned directories when the source fixtures
  are read-only, so generated tutorials can install them repeatedly.
- Execute generated light and heavy Review starter regressions through `af review run --file`,
  preserving their shared Task runtime, acceptance, Attempt and Round checks.

- Admit exactly `0.15.1-rc.3` to the current native Task Review telemetry fixture contract;
  undeclared releases still fail the offline release preflight.
- Make the diagnostic cache-cleanup test's whole-command samples deterministic under host load,
  preserving diagnostic sample requirements, capture budgets and cleanup assertions.

- Resolve the current-contract integration's performance harness fixture conflicts by regenerating
  the inventory and content pins from the combined tree. Preserve native Task Review contracts,
  explicit release fixture admission, macOS deadline fixes and equal paired benchmark test counts.

- Integrate the native Task and Review contracts with RC2 release preflight, exact laboratory
  schema ownership, system Python fixture support and hierarchical PR line reporting.
- Preserve original telemetry setup diagnostics when a measured Task artifact is absent or invalid;
  require current native fixture pins and planner admission without historical receipt rewrites.

- Regenerate guarded performance fixture pins for the integrated native Task Review contracts
  and 0.15.1-rc.2 release, preserving current release fixture admission and paired sample counts.

## [0.15.1-rc.2] - 2026-11-10 [YANKED]

Tagged but never published: the release workflow failed its macOS performance check before
publication. No GitHub release or signed assets were published; 0.15.1-rc.3 supersedes it.

### Authority compatibility

Committed .af/ authority and runtime state remain compatible with 0.15.1-rc.1. After publication, review and merge the pin PR to refresh .af/af.lock to the signed 0.15.1-rc.2 digests. Existing machine-local Provider registry v4 bindings remain valid.

### Changes

- Refactor AF naming and module boundaries (#759)
- Guard release contracts and review post-release pins (#769)
- Prepare rc.2 telemetry contract and repair cold-home gate test (#775)
- feat: visualize per-crate additions and deletions in PR reports (#770)
- Optimize macOS workspace fixture Python while preserving Linux behavior (#772)
- Fix macOS release performance deadline failures (#781)

- Name the shared libraries for their AF responsibilities, including `af-contracts`, `af-runtime`,
  `af-pipeline-config` and `af-source-issue`; update source, build, test and performance references
  and document all adapters, including Pi. Runtime behavior, CLI commands and persisted contracts
  remain unchanged
  ([decision](../docs/adr/2026-11-06-name-shared-libraries-for-af-responsibilities.md)).

- Clarify internal Rust module names for Project policy, Task commands and delivery, Review
  accounting, run reports, execution summaries, Report Task domains, Warm Workspaces and
  self-management. CLI commands, persisted contracts and runtime behavior are unchanged.

- Clarify shared AF crate boundaries and internal naming. Performance tooling now separates
  offline result evaluation from durable release comparisons and uses snake_case Python modules.
  Public script paths, CLI commands and persisted contracts are unchanged. See the
  [library naming decision](../docs/adr/2026-11-06-name-shared-libraries-for-af-responsibilities.md).
- Integrate current-main GPT-6.1 catalogs, owner-default Workers, onboarding guidance, model
  provenance and Scenario performance coverage with the renamed libraries and Host boundaries.
  Refresh the default implementer instruction pins without changing their upstream authority.

- Extract Project identity, Stores, Workspace management, Survey and Brief services into the
  internal `af-project` library with explicit application dependencies. CLI output, stored records
  and authority remain unchanged. See the
  [boundary decision](../docs/adr/2026-11-06-separate-project-services-from-cli.md).

- Separate Scenario contracts, durable coordination and Ant scheduling into `af-scenario`, with
  explicit native Task and machine Store adapters in the CLI. Commands, wire contracts and
  publication authority remain unchanged. See the
  [decision](../docs/adr/2026-11-06-separate-scenario-domain-from-cli.md).

- Move shared model/effort validation and binding diagnostics into `af-runner`, removing
  Codex's dependency on the Claude adapter while preserving validation and diagnostic wording.
  Claude's native refusal and model-switch diagnostics stay in its adapter
  ([decision](../docs/adr/2026-11-06-share-model-validation-outside-provider-adapters.md)).

- Restore the historical triage captures so their recorded issue-body and owner-comment hashes
  identify the original text, and check both hashes and the truncated comment prefix in fixture tests.

- Fix the performance Scenario launcher's test cache setup under a cold private HOME on macOS
  Python 3.9 by creating missing cache parents; retain source, shadow-module and bytecode checks.

- Release preparation and every CI profile now check explicit telemetry version contracts and
  exact performance lab schema ownership before merge. Declare `0.15.1-rc.1` against its unchanged
  receipt and fixture contracts; preserve Rust publication schemas and show captured stderr when
  the contained telemetry smoke lacks its run artifact.
  Release contract tests keep mutable fixture copies writable when the AF local gate seals
  source files read-only, while preserving the source seal and all drift assertions.
- Published releases now open one pin-only PR for CI and a second human merge, using
  `scripts/pin-release.sh VERSION --pr` and the scoped `RELEASE_PIN_TOKEN` secret. The old
  `--push` flag is refused. Direct pin pushes to main and the deploy-key bypass are retired;
  reruns reuse the PR and moving-main/credential refusals remain bounded and explicit. See the
  [release decision](../docs/adr/2026-11-09-review-release-contracts-and-pins-before-merge.md).

- Release pin PRs now require a matching credential-free GitHub HTTPS origin and use the scoped
  PAT for Git operations. SSH origins, embedded credentials, URL rewrites and scoped credential
  overrides fail before publication, enforcing the
  [release decision](../docs/adr/2026-11-09-review-release-contracts-and-pins-before-merge.md).
- Retain the current focused performance contract test results and the supplied Linux contained
  telemetry smoke evidence, bound to the repair-1 Snapshot and binary. The 4 GiB failure and
  successful current-capacity paths are smoke evidence; hosted rollout remains unproven.

- Release pin PR publication disables Git tag following, so `push.followTags=true` cannot
  publish an annotated tag alongside the pin branch.

- Declare `0.15.1-rc.2` explicitly under the telemetry `check-receipt@2` fixture contract,
  retaining the committed package and Pipeline pins and refusing unnamed versions. Record source
  and fixture evidence in `docs/telemetry.md`; leave the workspace at `0.15.1-rc.1` until release.

- Show PR additions and deletions in one readable Area/Changes/+/−/Share of additions table, with
  bold parents, NBSP-indented crate/main/tests/other children and compact +N/−N counts.
  Deletion-only rows remain visible; shares use parent additions and show — for zero denominators.
  CI repairs the whole report from exact commits; PR-body parsing and help match the new shape.
  File/directory name collisions label only the file `(file)`, `(file2)`, etc., skipping
  literal sibling names while preserving exact counts and JSON identities.
  JSON emits only `af/PrLines@4` with exact added/deleted totals and nested counts. See the
  [crate-report decision](../docs/adr/2026-11-09-split-pr-additions-by-crate-and-code-kind.md).
- Compare addition and deletion bars on one common scale per sibling group; each column uses
  up to twelve cells with eighth blocks, positive slivers and blank zeros, including bold rows.
  Reject empty or overlapping bold wrappers in zero bar cells so CI repairs them to blanks.
- Scope workspace test launchers' selected canonical Python to macOS. Linux and other supported
  non-Darwin platforms retain explicit `/usr/bin/python3 -IS`, independent of the suite runner's
  interpreter path. Both policies preserve isolated, no-site execution; production adapters and
  complete-suite benchmark evidence contracts are unchanged. Paired hosted benchmark evidence for
  the release repair is recorded in PR #781.
- Workspace test launchers use the selected Python's canonical path on macOS and explicit
  `/usr/bin/python3` elsewhere, with isolated, no-site execution. A read-only macOS/Linux PR
  benchmark compares three alternating pairs of complete lifecycle suites at exact base/head commits,
  retaining counts, logs and timing evidence without
  enforcing a performance threshold. Production adapter installation and release gates are unchanged.
- Keep performance collection accounting incomplete when an authority Git subprocess reaches the
  cycle deadline before the cycle alarm; retain the refusal and terminate the stalled process.
- Reduce macOS performance Scenario publication test overhead by executing ordinary Git reads
  directly, preserving the publication deadline and lost commit, push and PR response recovery checks.
- Verify the performance Git fixture launcher against the canonical platform interpreter policy,
  isolated execution, and remote route refusal while retaining direct execution of ordinary Git reads.
- Keep launcher policy checks in the separate fixture policy suite, preserving the paired workspace
  benchmark's 87-test count and the existing performance publication recovery integration.

## [0.15.1-rc.1] - 2026-11-07

### Authority compatibility

Refresh .af/af.lock with af onboard --refresh-lock --af 0.15.1-rc.1. Re-register machine-local Providers for registry v4 and use fresh runtime state for changed Pi and Task/Review authority generations; older incompatible formats are refused. Review and repin changed model bindings. Unchanged package contracts remain valid.

### Changes

- release: v0.15.0 (#710)
- feat: commit owner Worker authority for performance loops (#724)
- Update all AF pipeline workers to GPT-6.1 (#725)
- Support Pi SDK providers and explicit authentication contexts (#735)
- Repair staged harness pins for release preflight (#739)

- Keep owner performance judges within their declared delivered evidence inputs; native pipeline
  and publication acceptance retain responsibility for complete team results. Check prompt evidence
  declarations against Worker signatures and candidate/verification node bindings.

- Add digest-pinned owner performance Workers and inert Codex bindings for implementation,
  independent verification and read-only reporting. All four production templates can capture
  committed authority and plan without model inference, preserving the accepted research Document
  handoff and existing native budgets, gates and publication boundaries.

- Align owner performance Worker instructions with the actual native Task goal, evidence and
  accepted research handoff. Preserve the committed review policy in four-stage planning and
  handoff fixtures while keeping the complete production review team mandatory.

- Move declared Review and Task pipelines to GPT-6.1 Codex Workers: Sol/high implements,
  Terra independently reviews and evaluates, with judging effort preserved. Keep the Pi
  implementer and re-pin native packages, staged examples and legacy Review packages.
- `af onboard --tasks` now generates Sol/high and Terra/high Workers on `codex-main` for every
  review-authority profile. Performance Scenarios use Terra for all independent judging roles.
- Audit the entire shipped Worker catalog and legacy pipeline pins for model and effort drift.

- Use GPT-6.1 Terra for owner-default correctness review (high effort) and evaluation
  (medium effort), with refreshed package versions and catalog pins. Owner implementation and
  Report authoring retain GPT-6.1 Sol medium, and bug review retains GPT-6.1 Terra high;
  development judges remain model-independent from the implementer. Other Worker families
  are unchanged.

- Integrate the GPT-6.1 Worker updates while preserving owner-default Sol/medium implementation
  authority. Align the native performance report-verifier check with Terra/high and retain the
  onboarding Gate and Reviewer Result regression coverage after its helper signature change.
  Refresh custom Worker fixture versions, staged Report model/Provider expectations and the exact
  triage admission order for the new models.
- Correct current performance Report, pi-light and triage setup guidance to match the
  pinned GPT-6.1 models, Providers and effort levels. Preserve historical execution records.
- State the light pipeline's Sol/high implementer and Terra/high correctness reviewer and
  evaluator explicitly in every current size/S rubric and staged example input. Check those
  roles against the selected Worker manifests and refresh the triage package versions and pins.
- Audit declared Codex model support against the recorded token-free harness observation and its
  versioned provenance, separately from synthetic parser fixtures. Verify selected slot and Worker
  signature roles before comparing size/S guidance, with independent negative role mutations.

- Include the original credential-free, token-free Codex catalog response and verify its digest,
  schema and unchanged two-model projection in the Worker support audit. Other advertised models
  remain observational data; the catalog does not prove inference or account access.
- Combined Task onboarding reports missing Providers for the selected Review profile as well as
  Codex Task Workers. Adding Tasks to existing authority keeps its Codex-only setup guidance.

- Resolve Pi Workers through the official SDK's effective chat catalog and explicit private
  credential contexts, supporting OAuth, API keys, cloud contexts and installed custom provider
  registration. Preserve exact configured/cached models, including Kimi `k3.1-pro`, with native
  accounting, confined tools and honest unavailable account identity. Explicit AWS INI credential
  contexts work. Anthropic native usage accepts omitted/null optional cache counters as initial
  zeros and preserves observed caches on partial deltas; mandatory usage and invalid-counter
  refusals retain safe charge floors. Earlier incompatible Pi authority/report and Provider registry
  versions fail closed. Current triage and telemetry setup helpers use the matching inspection and
  registry versions. See the
  [provider integration decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-07-generalize-pi-provider-authority-with-explicit-profile-capabilities.md).
- Keep first-run and concepts help within 100 columns while describing Providers as
  authentication contexts for Claude/Codex CLI or Pi SDK Workers.

- Repair release preflight by regenerating the staged protected-harness digest and inventory
  for the existing authority adapter bytes. This metadata repair adds no measurement or performance
  claim and changes no benchmark, guard, metric, threshold, repetition or installed authority
  ([ADR-0185](../docs/adr/0185-measure-guarded-kernel-experiments-through-a-literal-bootstrap-over-a-protected-harness.md)).

## [0.15.0] - 2026-11-06 [YANKED]

The tag was never published because macOS validation failed before publication (run 42260592343).

### Authority compatibility

Refresh .af/af.lock with af onboard --refresh-lock --af 0.15.0. Existing non-opting-in Task packages retain their contracts; regenerate Scenario/Ant definitions and machine adapters for the new schema generations and start fresh runtime state. Older structured-contract and Scenario/Ant state generations are refused; see the linked release decisions.

### Changes

- release: v0.14.0-rc.7 (#659)
- Enforce one model call per structured Worker attempt (#669)
- feat: bind reusable executable-review evidence to implementation acceptance (#682)
- test: stabilize late-confirmation boundary (#582) (#677)
- feat: add configurable impl Scenario recipe through human merge and cleanup (#672)
- feat: publish verified performance PRs under scoped owner authority (#706)

- Isolate core collection in the disposable Linux cancellation-test owner while preserving
  real SIGQUIT delivery, exact signal exit status and existing cleanup deadlines. Hosted
  timeout confirmation remains pending; see the
  [decision](../docs/adr/2026-11-05-isolate-signal-test-owner-core-collection.md).

- Structured packages now require `af.structured-contract/2`, identifying one model call per
  Worker Attempt. Upgrade the AF client, review and repin consuming packages; v1 contracts are
  refused without fallback. Older clients reject v2 during digest/planning before model calls.
  See [the decision](../docs/adr/2026-11-05-version-the-single-call-structured-contract.md).

- Structured Task Workers now make one model call per declared Attempt. Invalid replies and
  transient failures settle that Attempt; further calls require the scheduler's explicit retry
  allowance. Exact schema and provenance checks remain enforced. See
  [the decision](../docs/adr/2026-11-05-limit-structured-worker-attempts-to-one-model-call.md).

- Packages can opt into Snapshot-bound build/private-install/test evidence beside the unchanged
  Reviewer Result. Evaluators retain the exact evidence and cannot pass failed, unavailable,
  missing or stale testing. Existing pipelines keep their contracts; packages choose their own
  providers/models. This adds no CI, publication or merge authority. See
  [usage](../docs/task-execution/executable-review.md) and
  [decision](../docs/adr/2026-11-06-bind-executable-review-evidence-to-evaluation.md).

- Made the performance supervision test for a late container-removal confirmation
  deterministic (issue #582):
  `tests.test_supervise.ContainedSample.test_a_late_confirmation_in_real_time_is_unconfirmed`
  now drives `remove_container` with a fully controlled clock that stands still until the
  real `rm` invocation has completed and then reads 0.1 s, so the confirming `ps` client
  always starts, and its real 0.3 s start leaves the clock at 0.3 s, past the 0.2 s
  allowance, on hosts however slow or however scheduled.

- Add an optional accepted-candidate Git workspace capability that composes ordinary Tasks with
  existing signed Scenario publication and exact-head waits, including same-PR continuations and
  merge-gated owned cleanup. Dynamic publication requires explicit exclusive writer machine
  authority; the original server-locked adapter remains unchanged. Current Scenario/request/Store
  generations change and old state fails closed. See the
  [decision](../docs/adr/2026-11-06-compose-owned-git-workspaces-with-scenario-publication.md).
- Retain all present refs after an uncertain deletion, including same-SHA recreations. Add
  bounded exact-head completed-check outcomes and typed ordinary fresh-Task repair composition;
  pending checks and timeouts never trigger repair.
- Add native Scenario production-path integration coverage using a privately installed workspace
  and GitHub adapter, real Git and an inert transport. Verify accepted repair provenance, native
  signed continuation, one same-PR publication POST, ready/pending/stale outcomes and cleanup after
  a real merge. Retain the separate modeled composition and Python lifecycle crash regressions.
- Fix the installed adapter's continuation entry point to initialize GitHub transport for
  preparation that must read back its prior publication. Initial preparation remains offline.

- Add an offline configurable `impl` package/Scenario recipe using executable review evidence,
  up to two admitted CI repair Tasks, signed same-PR publication, actual human merge waiting and
  owned workspace cleanup. Teams and project checks stay in consuming repositories.

- Declare `af scenario performance-proof` as token-free and read-only in the generated command
  catalog, and describe its required request, repository and native Task Store flags.

- Keep the performance publication link and authority limits in `af help scenarios` within
  100 columns, preserving the runbook destination and publication scope.

- Add opt-in publication of measured, accepted performance candidates as normal PRs under pinned
  owner machine scope, with independent verification, native reports and retained recovery intents.
  Generic publication still requires exact signed Decisions. See
  [the decision](../docs/adr/2026-11-06-publish-verified-performance-under-standing-owner-authority.md).

## [0.14.0-rc.7] - 2026-11-04

### Authority compatibility

Existing committed .af authority without the new optional Worker development or knowledge companions needs no hand edit. Adding or changing Worker companions requires af onboard --refresh-lock. Pre-GA persisted state remains unsupported and must be discarded on upgrade.

### Changes

- Admit RC7 explicitly under the unchanged telemetry `check-receipt@2` fixture contract.
- fix: stabilize nightly secret access, telemetry contracts and gate reports (#649)
- feat: add bounded worker development and context tooling (#627)

- Nightly build and publish units can read their `root:af-nightly` 0440 secrets through the
  supplementary group `af-nightly`, keeping `af-perf-readers` as their primary group and Docker
  access for the build ([#575](https://github.com/PakhomovAlexander/afactory/issues/575)).
- Telemetry measurements now also admit af 0.14.0-rc.4, 0.14.0-rc.5 and 0.14.0-rc.6 under the existing
  `check-receipt@2` fixture contract; unnamed versions and mismatched requested contracts still
  refuse. A regression requires the workspace release to have an explicit contract
  ([#576](https://github.com/PakhomovAlexander/afactory/issues/576)).
- The native gate publishes one complete tests record across its selected classes, preserving
  failed and flaky tests and streaming build steps. Script step labels use filename stems and
  complete Rust filters are retained in files, keeping the normal Task report fields valid.
  The receipt regression keeps execution evidence outside sealed sources and prints nested
  check logs on failure so report production failures can be diagnosed from gate output.
- The deterministic comparison tests parse documented configuration with the vendored TOML
  reader, so the performance script suite also imports on Python 3.9.

- Wrap checkpoint continuation guidance in `af help config` within 100 columns.

- Reclaim unused Java, Azure CLI and PowerShell payloads on disposable hosted Linux runners
  that lack Swift, preserving the 40 GiB CI headroom and 10 GiB production disk floor.

- Reclaim the unused preinstalled Swift SDK on GitHub-hosted Ubuntu validation runners to
  provide additional build headroom. Keep the 40 GiB preparation requirement, 10 GiB production
  free-disk floor and existing cleanup safety checks unchanged; local gates never remove SDKs.

- Prepare the crash-recovery container probe's pinned multi-architecture image with its selected
  runtime before launching the child, and pass that exact image to the child. Clean runners no
  longer depend on another probe populating the image cache before the storage barrier.

- Linux validation on ephemeral GitHub-hosted Ubuntu runners reclaims unused Android, .NET and
  Haskell SDK payloads before Rust builds, logs disk capacity before and after cleanup, and
  requires 40 GiB free for build/test headroom above the unchanged production 10 GiB disk floor.
  Local, macOS and self-hosted gates keep their existing filesystem contents and test coverage.

- Integrate structured Tasks, Pi/Kimi support and the issue-triage runner with Worker
  development environments, exact cache Warm Sets and bounded knowledge retrieval.

- Keep private Worker Notes queries valid across unrelated source changes, delivering the
  current Head Delta with exact context evidence while preserving freshness, privacy and bounds.

- Integrate the rc6 release while preserving Worker development tooling and native performance
  Scenarios. Regenerate the protected harness fixtures and remove superseded Scenario, Ant and
  GitHub adapter schemas; current schema versions remain unchanged.

- Require finite aggregate disk limits for Worker development environments. Version 3 companions
  and machine bindings explicitly authorize one private tmpfs filesystem for all writable roots
  and temporary areas; unsupported enforcement refuses dispatch. Bounded exports and dead-owner
  recovery preserve source, cache and reviewer isolation. See
  [the storage decision](../docs/adr/2026-11-04-bound-worker-storage-in-one-private-tmpfs.md).

- Worker packages can declare bounded source knowledge and same-slot private Notes in a pinned
  `knowledge.toml` companion. Typed queries retrieve exact source-addressed excerpts on later
  invocations, with freshness checks, explicit omissions and replayable context evidence on
  command and model transports. Private hypotheses never become independent reviewer context;
  cross-Task source facts require an explicit capability and content revalidation. See
  [the decision](docs/adr/2026-11-04-select-bounded-worker-knowledge-through-typed-ports.md).

- Resolve Worker cache contract test fixtures from `AF_WORKSPACE_ROOT` when set, with the
  compile-time workspace root as a fallback, so reused test binaries read the current candidate.

- Correct the Worker command-evidence parity fixture's omission ordering and cover canonical
  round trips with and without final-tree evidence, preserving rejection of unsorted or duplicate
  omission markers.

- Forward declared Worker context through container stdin so local development harnesses can
  read their input. Preserve separate bounded output streams and report live probe failures
  with status, truncation and captured stdout/stderr diagnostics.

- Worker development fixture checks use the admitted compiler's real tools and verify the pinned
  version, allowing local gates to compile and test offline with private Cargo and Rustup homes
  and temporary builds under the gate's supplied target for read-only source Snapshots.

- Verify actual offline Rust and Python compilation/tests through admitted Task Worker packages
  for implementers and reviewers, including private state, experiment isolation and exact command
  receipts. Keep transport fixtures distinct from live container containment evidence.
- Declare the Rust example's pinned `cc` linker driver so Cargo can link tests through the
  configured tool PATH without inheriting the operator's PATH.
- Exercise subprocess crashes inside cache capture and clone, then reopen the Task Store and
  sweep abandoned private roots; verify lease protection, preserved roots and refusal to admit
  or reuse incomplete caches under the existing Worker development contracts
  ([design](docs/design/worker-local-development.md)).

- Add explicit immutable cache and checkpoint policies to Worker development companions. Same-slot
  admitted outputs can warm later Workers through recorded Warm Sets, with private writable clones,
  language-neutral compatibility keys, bounded capture and explicit miss/corruption outcomes.
  Retries preserve their original inputs; Worker caches never become Gate evidence. Companion and
  machine bindings now require version 2, Build Caches version 2 and Warm Sets version 3. See the
  [decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-04-carry-declared-worker-caches-in-exact-warm-sets.md).

- Add pinned, language-neutral Worker `development.toml` contracts for contained command
  harnesses, with private Attempt state, separate reviewer experiments and bounded host-recorded
  command evidence. Exact machine bindings and tool identities are checked before dispatch;
  model adapters and unsupported aggregate disk quotas are refused. See the
  [decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-worker-development-environments.md) and
  [examples](https://github.com/PakhomovAlexander/afactory/blob/main/fixtures/worker-development/README.md).

- Integrate native performance Scenarios with Worker development environments, caches and knowledge
  retrieval; regenerate the protected harness inventory and measure digests from the combined tree.

- Preserve private Notes retrieval for real Task Attempt identities while retaining credential
  checks on Worker-authored Notes text and paths, following the
  [knowledge decision](docs/adr/2026-11-04-select-bounded-worker-knowledge-through-typed-ports.md).
- Add Task runtime regression coverage for private Notes queries across unrelated source changes,
  checking Worker reply admission, same-slot routing and current Head Delta context evidence.

- Restore exact-source Worker checkpoints on their admitted changed source. The host binds
  compatibility to the sealed output Snapshot, keeps input provenance, and still refuses the
  old source, unadmitted captures and other slots. Task tests cover restored bytes and replay.
- Document the fast gate's e2e dispatch through the live containment probe target, including
  the aggregate Worker disk-bound probe.

- Integrate main `3f5c9746bd31587742282b9fcfe17079ef236937` with Worker development tooling:
  retain verification Review acceptance, the Scenario merge watcher and RC4/RC5 telemetry
  contracts alongside Worker development v3, immutable caches and bounded knowledge retrieval.
  The 18 incoming-only files retain main's exact bytes and executable modes. The combined test
  catalog retains both sets of regressions and live probes; the performance policy and inventory
  are regenerated over the combined harness, including the Worker Rust fixture's Cargo inputs.
  The validated coordinator input bundle is removed from the delivered source.

## [0.14.0-rc.6] - 2026-11-04

### Authority compatibility

Provider registry v1 is refused: recreate registrations with this release. Existing committed .af authority must validate against current formats; refresh stale locks with af onboard --refresh-lock. Persisted Task/Review payloads from unsupported earlier schema versions are refused; start fresh Tasks under this release.

### Changes

- release: v0.14.0-rc.5 (#555)
- fix: finalize report Tasks after verifier overruns (#579)
- fix: honor review findings in verification acceptance (#592)
- feat: keep bugfix PR watcher alive through merge (#601)
- fix: admit RC4 and RC5 telemetry fixture contracts (#618)
- Add issue-triage runner with durable recovery and bounded sweep evidence (#610)
- feat(pi): support Kimi Coding and bounded Pi-light tasks (#609)
- feat: add reusable structured Tasks and single-Astra issue triage (#611)
- Persist performance roadmaps and orchestrate native lab Scenarios (#596)

- Check original HTML comment boundaries before extracting Pi claims: comments containing the
  literal ASCII, case-sensitive `af-pi-validation` namespace must be exact supported delimiters.
  Refuse nested, wrapped, malformed, dangling, extra-dash and unknown markers, and unconsumed
  delimiters. Preserve historical source and log integrity checks.
- Explain RC4's tagged-but-unpublished QEMU package failure beside its `[YANKED]` heading,
  retaining its history and the signed RC3 pin. Correct the consumed RC5 GitHub adapter ADR
  link to resolve from the root changelog.

- Report Tasks whose verifier exceeds its Attempt reservation now finish as exhausted, retaining
  exact usage, report outputs and acceptance evidence. A passing report receipt cannot make the
  exhausted Task verified; resuming it returns the recorded result without another model call.

- Read-only verification Tasks honor their retained canonical Review acceptance even when the
  independent evaluator passes. Required open blocker or major Findings prevent verified status
  and delivery guidance; exact Findings, Review receipts and evaluator judgments remain retained.

- Require successful exact-head CI checks before merge-watcher cleanup and `DONE`, including
  PRs already merged at startup or observed merging during a poll. Missing or failed checks
  preserve configured worktrees and branches until the checks pass.

- Add a bounded background merge watcher for the manual bugfix/easy workflow: green CI keeps
  waiting for the exact human merge, then verified clean local cleanup writes the caller's durable
  `DONE` report. Changed heads, uncertain cleanup and unsafe worktrees fail closed; Task Stores
  and audit evidence stay retained. Native Scenario contracts are unchanged.

- Telemetry benchmarks recognize af 0.14.0-rc.4 and 0.14.0-rc.5 under the existing
  `check-receipt@2` fixture contract, using the committed workload and package pins.
  Unknown releases remain refused before measurement (issue #576).

- Record a definite auxiliary label refusal before any mutation as `aborted` in the v3 journal,
  retaining the intended labels and body and restoring prior canonical comment authority. A later
  eligible sweep can proceed; partial and unknown writes remain fenced until reconciled.
- Adopt an exact existing runner sweep or reminder comment with its body and completion checkpoint
  saved together, without issuing API writes.

- Preserve complete captured paragraph context before sweep publication, refusing oversized or
  unreadable paragraphs to private owner review. Distant questions and recognized attribution
  now prevent labels/comments through replay (#604). Vocabulary findings #602 and #603 remain
  owner-deferred follow-ups; this change performs no deployment.

- Read triage excerpts and changelog/ADR citations through canonical Manifest membership,
  including filenames with colons, backslashes and internal spaces. Require sweep completion
  assertions to name the issue directly; contextual references stay in private owner review.
  Coordinator tests use in-memory sources, with isolated, deterministic Git fixtures retained
  for captured-source and reachability checks. Coverage remains hermetic; no live action occurred.

- The token-free issue sweep requires a complete affirmative completion clause: questions,
  disavowed completion prefixes and historical colon claims stay in private owner review.
  Direct `Status:` completion entries support bare, bulleted and wrapped text, with one
  maybe-fixed label and evidence comment and no duplicate writes on replay.

- Require direct completion assertions in sweep evidence; historical embedded fixes and reversed
  changes remain private owner-review evidence without labels or comments. Retain the measured
  pinned Rust operator receipt separately from fresh validation attempts.

- Keep dry-run triage proposals unresolved through temporary private holds and changed inputs.
  Freshness invalidation queues new work without releasing the proposal's sweep fence. Only a
  fresh checked replacement may publish past a proposal with no unresolved effects; retire it
  atomically with successful publication, after the final freshness check and observed writes.
  Pointer clears, unchecked claims, rejected freshness and failed publication leave the original
  proposal fenced. Ordinary tick recovery can publish a later fresh replacement and resume sweep.
  Completed and explicitly aborted effects permit replacement. Label intents survive input
  changes after the write returns and partial or unknown writes; only observed intended
  runner-owned labels and hint removals complete them before replacement, retirement and sweep.
  A refusal before any mutation may abort a new intent, but cannot erase an earlier unresolved
  attempt.
  Clarify that owner labels set effective values without resolving triager disagreement.

- Version the private triage journal as `af.issue-triage-runner/3` for aborted auxiliary label
  checkpoints, with matching reader, writer and schema. The retained v2 schema rejects `aborted`;
  the current runner refuses v1 and v2 journals without migration or rewriting, following
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).

- Keep sweep questions, disavowed completion claims and attributed status lists in private owner
  review across sentence and bullet boundaries, including colon explanations and abbreviations.
  Preserve direct affirmative completion forms and token-free replay without duplicate writes.

- Preserve durable dry-run triage proposals when writes are enabled: sweep and later publication
  wait for publication or explicit supersession. Keep author/verifier class or size disagreements
  disputed even with owner overrides, retaining the owner's effective values. Identify fixture-cost
  observations by their exact historical Snapshot and mark the final tree unmeasured.

- Capture excerpts for bracketed and comma- or semicolon-separated canonical triage references,
  including filenames with colons, backslashes and spaces. Unsafe paths remain refused,
  including absolute, traversal or URL prefixes before opening brackets, even across control
  characters, line breaks, nested brackets or extra tokens inside the brackets. Every ASCII
  control before an opening bracket preserves the unsafe prefix and records missing evidence,
  even when ordinary text follows the control. Unsafe authority stays across text, whitespace
  and delimiters; only a completed canonical reference supplies a safe boundary. Completion
  uses the reference parser's numeric suffix and trailing punctuation rules and checks the
  entire saved path against the Manifest, so a punctuated reference followed by a quoted
  reference captures both excerpts without a missing-evidence refusal. Completion consumes
  only that reference and its punctuation: an attached absolute, traversal or URL prefix
  still refuses a later quoted reference while preserving the first excerpt. Dot runs retain
  the attached `../` prefix in full. An unsafe quoted canonical filename with numeric colons
  produces exactly one complete refusal, even when its final filename component is absent
  from the Manifest.
- Restore direct completed-fix evidence such as `Shipped fix for #432`; contextual, negated and
  partial mentions remain private owner-review evidence. Sweeps still deduplicate and never close.
- Retain [same-host full-suite fixture-cost evidence](../docs/design/issue-triage-fixture-cost.md)
  for the source before the in-memory split, the continuation source and this close-out candidate.

- Keep reverted or withdrawn fix claims as private owner-review evidence during issue-triage
  sweeps, without posting a maybe-fixed label or comment.
- Overlap GitHub issue discovery by one second so a later-visible issue at the saved cursor
  timestamp is discovered once through durable event deduplication.

- Add the deterministic issue-triage runner with bounded Git-object evidence, durable generations,
  daily token reservations, the shared anchored nightly lease, checked report-Task identities,
  namespace-safe labels and canonical-comment recovery. Security holds stay private; dry-run
  makes no GitHub mutations. Stage the claw-3 half-hour dry-run and weekly token-free sweep
  schedules with an operator runbook. Coverage is hermetic; no live triage, backfill, held-issue
  release, deployment or plugin migration was performed.

- Persist each sweep label intent and its exact desired labels before clearing canonical authority
  or writing to GitHub. Unknown and partial DELETE/POST outcomes block further sweep and canonical
  writes until the intended labels are observed; only then may the sweep prepare its comment.
  The private journal is now `af.issue-triage-runner/3`; versions 1 and 2 are refused without
  rewriting or migration, following
  [ADR-0145](../docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md).

- Run Linux CI validation classes and their subprocess sandboxes with `TMPDIR` set to the
  disk-backed `RUNNER_TEMP`. macOS temp-root behavior and production disk admission stay unchanged.

- Pi Kimi now captures a conservative AF token-budget charge of total prompt plus completion
  tokens, without a cache discount. Absent cache counters remain unknown; reasoning and cache
  writes are never added twice. OpenAI accounting is unchanged. The adapter policy binds both
  backend conventions and refuses preceding policies before private input. See the
  [Kimi decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-admit-pi-kimi-with-explicit-unavailable-account-identity.md).

- Support pinned Pi SDK 1.4.0 Kimi Code OAuth with K3 low/high/max and observed native usage.
  Kimi account identity is explicitly unavailable; principal-independence policy refuses it.
  OpenAI account protections remain required. See the
  [identity decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-admit-pi-kimi-with-explicit-unavailable-account-identity.md).
- Add the optional `pi-light` implementation/review/verification family with Kimi high,
  Sol high correctness and Astra medium evaluation, using mandatory local checks.
  Changed plan, admission, inspection, Pi host and registry contracts refuse prior versions.
  Merged acceptance and report tests use the current plan, inspection and Provider registry contracts.

- Accept opaque Pi SDK metadata on valid Kimi OAuth records and preserve it through guarded
  refresh, while retaining unavailable account identity and the official endpoint restrictions.
  See the [identity decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-admit-pi-kimi-with-explicit-unavailable-account-identity.md).
  Fix Pi Provider status and replay-test compilation for current auth-context contracts.
- Validate successful Kimi registration against the setup schema; compile the pi-light
  fixtures with current Execution Plan receipts and explicit context-only policy.

- Pi retains independently valid native token counters as incomplete usage and safe
  per-inference evidence when optional counters or recognized native containers are malformed,
  inconsistent or conflicting, including malformed Kimi choices in the first observation.
  Missing or malformed source components do not conflict with independently observed
  numbers, including valid cache aliases beside malformed siblings; distinct numeric observations
  remain conflicting even if a later source repeats one.
  Invalid accounting still fails the Attempt and prevents further native inference; Kimi
  keeps its full input-plus-output charge and OpenAI keeps its cache-discount convention.
  See the [native inference allowance decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-bound-pi-native-inferences-by-remaining-allowance.md).

- Pi receives the trusted remaining Attempt allowance and caps each native SDK inference's
  output. Observed exhaustion or unsafe accounting stops subsequent inference; one inference
  can still overshoot because prompt usage is reported afterward. Bounded safe per-inference
  evidence survives failures, and file-only Workers receive exact array-envelope/schema guidance.
  See the [decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-03-bound-pi-native-inferences-by-remaining-allowance.md).

- Run the Pi validation malformed-marker mutation matrix in-process through production
  `VALIDATION.read_claims` instead of launching the validation CLI per case (scoped issue537
  trial): the marker list, positions, existing skip and diagnostic expectations are unchanged,
  and the hidden-summary-marker case keeps representative CLI stderr/exit coverage.

- Add package-defined structured Tasks with bounded external JSON inputs, normal typed model
  dispatch and exact provenance. Completion explicitly means structural validation, without
  independent semantic verification or code delivery. Stage single-Astra triage, a second custom
  kind and a native Scenario example; see
  [the decision](../docs/adr/2026-11-03-accept-package-defined-structured-tasks.md).

- Keep the `verified` outcome in `af help task-states` within 100 columns while preserving
  its declared-acceptance meaning and direction to inspect the domain conclusion.

- Keep native performance Scenario test readers within the installed executable byte bound by
  stripping only debug symbols from private copies of the current tested binary on Linux and macOS.
  Assert shared binary immutability and reject oversized reader fixtures before hashing or execution.

- Synchronize the acceptance test's disposable evaluator schema with the optional typed Diff
  Subject input, and exercise a base-backed source while preserving required Review acceptance
  gates ([ADR-0254](../docs/adr/0254-name-the-tree-of-a-workers-rules-and-deliver-the-diff-subject-as-a-typed-input.md)).

- Repair performance Scenario gate fixtures: make the disposable research packet writable after
  copying read-only source, and exercise the complete loop with read-only authority and packet
  inputs while checking their original bytes and modes remain unchanged.
- Align the verification acceptance fixture with the current evaluator input contract, preserving
  required open Finding rejection, and synchronize the installed remote implementation twin and
  native catalog pin with its staged research-report contract.

- Add asynchronous native Performance Lab Scenario submission, exact accepted Snapshot handoff,
  verified report Waits and durable complete-goal roadmap admission with restart-safe budgets.
  Bind the native handoff to the adapter's canonical request digest, separately from CAS IDs.
- Carry provenance-checked bounded finding substance and the accepted research Document through
  candidate construction and final reporting; require the full exact production model team.
- Preserve main's GitHub adapter under the current Scenario protocol, and ship inert examples
  with a manual-first Claw runbook. No benchmark, scheduler or publication is activated.
  See [the decision](../docs/adr/2026-11-03-native-performance-scenario-loops.md).

Align all Pi-light Worker and child-slot inputs with current ReviewInput and ImplementationInput
version 2, version and re-pin the six packages, and correct closed input schemas for optional
review requirements and Snapshot-bearing predecessor artifacts. Add schema regressions while
preserving the existing strict V3 Scenario admission, owner roles, provider policy and native
Scenario loop repairs. See [the integration decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-04-align-pi-light-current-input-contracts.md).

Scenario source capture now settles the common machine fence after a confirmed clean refusal,
while timeouts, torn captures and uncertain process cleanup remain fenced. Bounded research
Waits rederive selected Task evidence and native experiment facts through the existing readers
and offline verifier before admitting their summaries, outcomes and receipts. Index pins alone
cannot grant native provenance. See
[the decision](../docs/adr/2026-11-04-authenticate-scenario-wait-evidence.md).

Native Scenario source capture now distinguishes prelaunch setup failures from definitive exec refusals. Interrupted and unknown launch errors retain the Journal fence, while confirmed exec refusals without a capture still settle cleanly. Focused regressions cover EINTR, unknown launch failures, and KeyboardInterrupt through the common exclusion; success and surviving-child controls use a complete receipt validated against the shipped schema.

Native Scenario source capture now settles exclusion after proven setup or process-launch refusals only when no capture exists and temporary cleanup succeeds. Every leader exit, including success with a valid receipt, checks for surviving process-group members before accepting the handoff. Interrupted launches, torn captures, timeouts and unconfirmed cleanup remain fenced; lifecycle regressions cover refusal recovery and a successful leader leaving a child.

Adapt performance Scenario admission to the current V3 execution plan and Worker contracts, and update the native performance fixture to Provider registry v3. Preserve the exact codex-personal development team and native evidence and handoff contracts and extend the role regression to refuse Pi bindings.

## [0.14.0-rc.5] - 2026-11-02

### Authority compatibility

Provider registry v1 is refused: recreate registrations with this release. Existing committed .af authority must validate against current formats; refresh stale locks with af onboard --refresh-lock. Persisted Task/Review payloads from unsupported earlier schema versions are refused; start fresh Tasks under this release.

### Changes

- release: v0.14.0-rc.4 (#550)
- Pin both Linux release builds to Ubuntu 24.04 so `qemu-user-static` remains installable
  after the `ubuntu-latest` migration to Ubuntu 26.04. The aarch64 QEMU execution, archive
  smoke, signatures and exact-source validation remain required.

- Verify Pi measurements as explicit historical source/log evidence. Normal functional CI
  uses controlled fixtures; fast releases require no fresh Pi measurement. Retain catalog,
  adapter, RC4 and premerge RC5 records separately, without a combined-source performance claim
  ([evidence contract](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-verify-pi-measurements-as-historical-evidence.md)).

- Add an optional installed GitHub Scenario adapter with exact locked-head publication,
  durable reconciliation, explicit CI identities, owner review requests and approved follow-up
  issues. Configuration and credentials remain machine-owned; uncertain effects never authorize
  duplicate requests. Includes inert examples and mock-backed fast-gate coverage; no live GitHub
  validation or active instances ([ADR-0275](docs/adr/0275-install-a-durable-github-scenario-adapter.md)).

- Forward the isolated subprocess's six HOME/XDG paths to every af command in the full GitHub
  Scenario environment regression, checking the effective command environment after launcher
  defaults. Retain aliased TMPDIR, permissive umask and unchanged read-only source assertions.

- Verify the full installed GitHub Scenario sequence with read-only source fixtures in an
  isolated subprocess using an aliased TMPDIR and permissive umask, including uncertain-effect
  recovery, exact-head checks, owner review, merge observation and follow-up publication.

- Repair GitHub Scenario CLI fixtures under macOS temporary-path aliases and permissive umasks:
  canonicalize authority paths and create private fixture directories. Installer path and
  ownership checks remain enforced, with regression coverage for unsafe ancestors and aliases.

- Initialize GitHub Scenario CLI test state as a private writable file even when the source
  fixtures are read-only. The installed production adapter's full PR, recovery, review and
  follow-up sequence now exercises read-only fixture copies and verifies they remain unchanged.

## [0.14.0-rc.4] - 2026-11-02 [YANKED]

Tagged but no release assets were published because Ubuntu 26.04 no longer supplied the unambiguous
`qemu-user-static` package required by the Linux ARM64 build.

### Authority compatibility

Provider registry v1 is refused: recreate registrations with this release. Existing committed .af authority must validate against current formats; refresh stale locks with af onboard --refresh-lock. Persisted Task/Review payloads from unsupported earlier schema versions are refused; start fresh Tasks under this release.

### Changes

- release: v0.14.0-rc.3 (#460)
- Capture current Codex sessions for optimizer economics (#464)
- changelog: fix the rc.1 top-level heading that fails every af gate; refuse headings in change notes (#462)
- Task gate: clone a busy warm layer instead of waiting for it (opt afactory in to clone_when_busy) (#463)
- af self channel: a nightly channel in af self and install.sh (ADR-0267) (#472)
- test quarantine Q1: quarantine file, a class no plan selects, guards, ADR-0268 (#466) (#468)
- Nightly train, part A: build nightlies from the newest green main and measure them on the Claw executor (ADR-0265, ADR-0266) (#475)
- test quarantine Q2: scan proposes entries from af Tasks' gate flaky lists (#466) (#469)
- test quarantine Q3: confirm and apply, and the Claw runbook (#466) (#470)
- test quarantine Q4: a PR description block naming the quarantined tests a PR adds, checked by CI (#466) (#476)
- test quarantine: the first 9 entries from the 2026-10-30 scan, and tests independent of the shipped file (#480)
- Issue capture for asynchronous triage: raw template, loosened bug template, label script, filing rule (#482)
- Stabilize full release performance comparisons on local executors (#473)
- PR report: CI maintains the lines added block (ADR-0270) (#484)
- nightly: compose, publish, and schedule the Claw nightly train (#501)
- Restore CLI help performance by reusing parsing (#486) (#493)
- self: embed the nightly verification key (#515)
- Issue triage: stage the two-model Task pipeline, schemas, and merge check (#510)
- nightly: read bounded publication inputs in chunks (#520)
- feat: add durable Scenarios and scheduled Ants (#522)
- perf: avoid temporary integer strings in canonical serialization (#508)
- test quarantine: apply macOS confirmation and harden Claw launch (#535)
- feat: add Pi SDK coding provider (#506)

- `scripts/changelog-notes.py --check` (run by `make check`) and `--write` refuse a
  `changelog.d/` note that holds a Markdown heading outside a fenced code block, naming the file,
  the line and the fix: a note holds bullets (`changelog.d/README.md`). New
  `scripts/test-changelog-notes.py` proves it in a temporary repository and runs in
  `make release-check` beside the pin tests (issue #461).
- `CHANGELOG.md` passes markdownlint again: the `0.14.0-rc.1` section's
  `# Performance laboratory whole-source repairs` heading, copied from a note, is now a plain
  lead-in line. This is the one sanctioned edit of `CHANGELOG.md` outside a release pull request.

- This repository's Task gate no longer waits for a warm layer another gate holds: its code
  policy declares `[warm] clone_when_busy = true`, so a gate that finds the layer busy clones it
  into its own runtime directory and rebuilds the workspace crates there (#459,
  [ADR-0207](docs/adr/0207-key-warm-check-layers-by-content-lock-them-split-the-build-deadline-and-seal-without-generated-files.md)).

- `af self optimize` now reads current Codex sessions: `session_meta` declares the one session a
  source is attributed to, a `response_item` ID no longer resets it, `token_usage_record`'s
  cumulative `thread_token_usage` and `token_count` are kept as session maxima, and
  `task_started`, `task_complete` and `turn_aborted` give task spans. A foreign `session_meta`,
  `token_usage_record` or project-leaving `turn_context` changes nothing declared and
  quarantines the session-less records after it until a valid declared `token_usage_record`;
  the gaps `foreign_session_record` and `quarantined_unscoped_record` keep coverage partial.
  A repeated declared `session_meta` with a foreign `cwd` or `project_id` quarantines as well, a
  `token_usage_record` before the declaring `session_meta` is refused rather than adopted, a
  `token_count` or task event before it is not attributed, a `token_usage_record` with a foreign
  `cwd` or `project_id` is refused and quarantines even when it names the declared session (a
  present `cwd` or `project_id` that is not a string counts as foreign), and an
  incremental capture replays the retained prefix while rechecking it, so the declared session
  and a quarantine carry over the capture cursor.
  `docs/task-execution/self-optimizer.md` ("Native Codex sessions") lists the records
  ([ADR-0264](docs/adr/0264-own-codex-session-records-and-quarantine-after-a-foreign-one.md)).
  The malformed-project-evidence regressions are classified `functional` and run in the fast
  gate. Their matrix does not yet prove declared identity, membership and spans through a
  cursor-continued capture; that coverage is tracked in
  [issue #465](https://github.com/PakhomovAlexander/afactory/issues/465).

- The performance laboratory's local executor plans its serial schedule: a core submission
  whose build, sampling windows and finish reserve cannot fit the run deadline is refused before
  any original, claim or build, naming the shards that fit; `cli.py executor preflight` prints
  the same checks as `af.perf-executor-preflight/1` without reserving anything.
- `cli.py executor overview --scope full|partial` writes one combined JSON, Markdown and HTML
  overview of a release comparison's originals (`af.perf-comparison-overview/1`), keeping state,
  evidence verification, coverage and the performance verdict apart. A `full` comparison needs
  core, telemetry, trace and CPU profile originals, a core aggregate that is not `incomplete`
  and profiles whose parent is its core; a queued, refused, partial or unavailable original
  makes it `incomplete`, and a `partial` scope is never `complete`. `status`, `verify` and
  `overview` read the journal without its lock, so they work while a `cycle` executes.
- A profile with `diagnostic.cases = []` diagnoses the regressions of a verified parent core
  original (`submit --work profile --parent REQUEST_ID`), bound to its exact plan and verdict
  (`af.perf-executor-request/3`); `diagnostic.perf` and `diagnostic.inferno_bin`
  (`af.perf-executor/4`) reach the native CPU capture, and missing tools refuse the profile
  before any build.
- `diagnostic.observer = "host_perf"` records a contained CPU profile with a trusted host
  observer: the operator's perf runs on the host under the authority supervisor, attached by
  frozen PID and start time to the owned container's gated process and acknowledged before the
  gate lets the command execute, so a millisecond CLI command is recorded whole and no Docker
  client time is attributed to AF; the candidate keeps its unprivileged container and never
  sees perf. Each recording keeps `af.perf-host-observer/1`, and the capability is checked by
  an actual attachment before any build, never from `perf_event_paranoid`.
- `cli.py executor comparison-preflight|comparison-launch|comparison-run|comparison-advance|
  comparison-status|comparison-report|comparison-export|comparison-verify` run one durable full
  release comparison (`af.perf-comparison/1`): the whole core family's frozen plan partitioned
  into sequential bounded core originals (later ones reuse the first one's verified build), the
  telemetry original, and trace and CPU profile lanes on the recipes of the plan's target,
  selected by the aggregate verdict (`af.perf-comparison-aggregate/1`). The report
  (`af.perf-comparison-report/1`) keeps completeness, verification, the verdict and calibration
  eligibility apart; refusals are retained; the export is a self-contained bundle with a hash
  manifest (`af.perf-comparison-export/1`) that `comparison-verify` checks after copying.
- The telemetry overhead and invocation-cost drain latency now runs from the harness's last
  write to the command's observed exit, both read on `CLOCK_MONOTONIC`
  (`harness_last_write_to_command_exit`), never from file timestamps; a run whose physical drain
  duration reads negative is kept as measured and leaves the gate `not_judged`, while a negative
  `spans` minus `off` difference is a judged signed comparison. Drain figures recorded at the
  drained result's CAS write are historical and not directly comparable. Each side is measured
  on the fixture contract its `af --version` selects: v0.13.0 runs the same packages declaring
  `af/TaskCheckReceipt@1`, re-pinned to declared digests its own `af catalog digest` must print.
  The documents are now `af/telemetry-overhead@2` and `af/telemetry-invocation-cost@2`; `@1` is
  refused.
- A 10,000-event seed writer (the native `state_projection` seed and the `task show` and
  Campaign CLI seeds) prepares its Store in a bounded 512 MiB tmpfs at `/perf/prep` through the
  same protected public writers, then publishes it, every file flushed, to the seed, where a
  fresh Store and the seed's oracle read it.
- A later comparison partition runs in its own bounded run window, sealed in its run bundle as
  `af.perf-partition-execution/1` and bound to the first partition's unchanged build and its
  recorded run, instead of inheriting the first partition's expired deadline; a forged, widened
  or wrong-partition authority starts nothing, and the aggregate checks each shard against its
  own partition's window
  ([ADR-0269](../docs/adr/0269-bind-comparison-partition-execution-to-reused-build-artifacts.md)).
- Preflight, submission and the claim share one storage and one time admission: the native
  reserve against `max_bytes`, and a telemetry or profile original's sequential bounds (both
  telemetry builds' caps, scratch, the profile's timeout) against `run_seconds`, each refusal
  naming the required and available figures before any claim or build. A telemetry original
  left too little time after its sources ends `failed`, `not_executed`, before either build.
- The CLI oracle declares each release's `af review report --format json` schema from its
  version (`@4` through 0.13, `@5` from 0.14.0-rc.1, `af_cli_v3`), and a CLI sample keeps its
  stdout within the unchanged `sample_log_bytes` total less a 16 KiB stderr reserve, so the
  whole 100-Finding report is retained and judged; a truncated output is refused as truncated.
- `comparison-export` carries every original's whole native evidence (core run bundles and
  reports with their evidence, the telemetry run with its manifest, raw documents and logs,
  the aggregate's run) and refuses a bundle whose pages link anything it does not hold;
  `comparison-verify` checks every bundled page's links and verifies the native evidence again
  offline against each original's sealed result.
- The host CPU observer admits each perf for the observed command's own bound plus its
  attachment and settlement allowances, within the 120-second per-run cap, instead of the whole
  remaining diagnostic window the supervisor refused; a failed attachment after the command
  started releases its scratch only on the supervisor's confirmed cancellation and keeps the
  observer's own reason ahead of any cleanup uncertainty.
- Executor preflight, submission and the claim check the configured `build_image` and
  `sample_image` (pinned, present, Linux, no implicit volume) and, in the build image under the
  machine exclusion, the recipe's Rust toolchain and target and the musl recipe's
  `zigbuild_bin` cargo-zigbuild and Zig versions; a missing image or tool refuses before any
  original, claim or build, and one gone after submission ends the original `failed` before
  its first build, with no fence kept.
- Storage admission also needs the journal root's filesystem to have the native reserve
  available now; the refusal prints the `max_bytes` figures and the filesystem's available
  bytes, and a large filesystem never widens `max_bytes`.
- A diagnostic CLI case keeps its sample's whole 262,144-byte log (245,760 bytes of stdout and
  its stderr), as core does, instead of adding another 64 KiB of stderr.
- The musl CPU profile recipe (`linux_musl_cpu_profile`) builds with line-tables-only debug
  information and frame pointers, as the GNU recipe does, so its AF and probe fit the unchanged
  build-artifact and symbol-evidence caps; full debug information left no diagnostic build.

- `af self channel [stable|rc|nightly] [--no-update]` shows or switches the release channel: it
  installs and verifies the channel's newest, then writes `[self] channel` into the user layer,
  keeping the file's other keys and comments, and makes that newest the default, saying so when
  that moves back to an older version. A switch that fails leaves the channel and the default as
  they were and names `af self channel <channel>` to try again. The new `nightly` channel
  installs the newest nightly build of main by its date (`nightly-YYYY.MM.DD`, version
  `<core>-nightly.<YYYYMMDD>`, Linux only), verified against a separate nightly key
  (`crates/af/keys/nightly.pub`, or `AF_NIGHTLY_KEY`); a build without that key refuses the
  channel. `af self update`, the release check and `af self status` follow the channel, a
  nightly is never pinned (a lock that pins one is refused at dispatch), an installed nightly is
  reused only as the version asked for, and `install.sh` takes `--nightly` /
  `AF_INSTALL_CHANNEL=nightly`. The check cache is now `af/self-check@4`
  ([ADR-0267](docs/adr/0267-offer-a-nightly-channel-in-af-self.md)).

- `.config/test-quarantine.json` (`af.test-quarantine/1`, shipped empty) lists flaky tests by
  nextest identity; `scripts/test-classes.py` classifies a listed test as `quarantine`, a class
  no plan selects, so no Task gate, pull request validation or full release runs it, while its
  siblings stay selected; `make check`'s full nextest run (`make test`) excludes it too.
  `make check`'s `test-catalog` step refuses an invalid or expired entry, more than 20 entries,
  an `#[ignore]` test, an identity outside the inventory and one a feature build's fixed
  selector reaches (quarantine covers the default-feature inventory only), naming the entry and
  the fix
  ([ADR-0268](docs/adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md)).

- The owner's nightly build: `scripts/nightly/build.py` chooses the newest green commit of main
  (walking back over red ones and skipping a night when main has not moved), builds
  `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` in the laboratory's musl image as
  the release does (that image's `musl` stage now installs `aarch64-unknown-linux-musl` beside
  `x86_64-unknown-linux-musl`), smokes and packages each as
  `af-nightly-YYYY.MM.DD-<target>.tar.gz`, signs `SHA256SUMS` with a separate nightly key, and
  records the night as `af.nightly-build/1`.
  Nightlies are tagged `nightly-YYYY.MM.DD` and versioned `<core>-nightly.<YYYYMMDD>`; `install.sh`,
  `af self` and `.af/af.lock` never take one for a release
  ([ADR-0265](docs/adr/0265-build-nightlies-from-the-newest-green-main-on-the-owners-vm.md),
  [`docs/nightly.md`](docs/nightly.md)).

- The independent performance executor measures nightlies: `cli.py executor … submit --kind
  nightly --tag nightly-YYYY.MM.DD --head SHA` derives the baseline as the highest stable release
  reachable from the frozen main commit, keys the original by tag and work so a resubmission is
  idempotent, and refuses `--work profile` and a core nightly on a configuration whose tier is not
  `nightly`. Core results (`af.perf-executor-result/3`) name each side's built `af` by SHA-256 and
  size; request/1 and result/2 originals stay readable. The musl build image holds
  `cargo-zigbuild` and `zig` together in `/opt/af-perf-tools/bin`. The nightly tier runs four
  shards of 15 sampling minutes within a 180-minute deadline that counts the build's five bounded
  steps, so a nightly's serial shards fit inside the unchanged hard maxima
  ([ADR-0266](docs/adr/0266-measure-nightlies-as-originals-of-the-independent-executor.md)).

- `scripts/test-quarantine.py scan` proposes test quarantine entries from af Tasks' gate flaky
  lists (`af task list --json`, `af/task-list@3` or `@4`, by `--list FILE` or `--state DIR`): an
  identity flaky in at least 2 distinct Tasks within the 7 days ending today becomes a
  `quarantined` entry for 14 days with its sorted Task IDs as evidence. A name counts only when
  it resolves to one default-feature nextest identity, so af 0.13.0's fixture names are listed as
  rejected; without `--write` it changes nothing, `--write` adds the entries through the
  quarantine guards up to the 20-entry cap and names the overflow, and `--json` prints one
  `af.test-quarantine-scan/1` document
  ([ADR-0268](docs/adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md)).

- `scripts/test-quarantine.py confirm` runs the quarantined tests (or the `--only` ones) in N
  whole nextest runs (`--runs`, default 50) with the functional class running beside them as load
  (`--load functional`, or `none`), never stopping early or rerunning a failure, and writes one
  `af.test-quarantine-confirm/1` report classifying each as `flaky`, `always_fails` or `clean`; a
  run without a result writes no report. `scripts/test-quarantine.py apply REPORT --write
  --issues DIR` makes a flaky entry `state: flaky` for 14 days with a `flaky: <identity>` issue
  body, removes an always-failing entry with a P0 body, and removes a clean entry only when the
  report's platform is the evidence platform (`--evidence-platform`, default macOS); it never
  runs `gh`. `docs/test-quarantine-claw.md` gives the Claw runbook
  ([ADR-0268](docs/adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md)).

- The worktree-capture regression `capture::an_index_change_alone_invalidates_a_pass` no longer
  hangs for a 120-second deadline on a loaded macOS host, and no longer waits on filesystem
  notifications at all. FSEvents there drops events, stalls, and replays earlier events to a
  newly started watcher, and no wait on a watcher can prove that a later callback is not still
  coming. The test therefore no longer stages inside the watched worktree; see
  `index-only-capture-test-invariant.md`. Capture itself is unchanged. `CHANGELOG.md`'s second H1
  (`# Performance laboratory whole-source repairs`) is a plain lead-in line again, so
  markdownlint's MD025 passes.

- A CLI CPU profile of many fresh processes is representable again: a capture lists its own
  files, and its `af.perf-repetitions/1` index (`repetitions.json`, bound by size and SHA-256
  from `af.perf-profiles/7`) lists every repetition's raw recording and host-observer record in
  order. Report admission, offline and in a comparison export, refuses a missing, changed or
  unlisted repetition. A real capture of 188 repetitions per side had failed to write
  `profiles.json` at all.
- Each recording of a CLI capture is decoded by its own `perf script`, in order, under the
  tool's own time bound and the diagnostic deadline, and a decoding that fails names its
  recording in a report that still serializes.
- A host-observed CLI command's region time is its exec to its exit in the trusted recording,
  no longer the supervised wall that included the observer's attachment and the wait at its
  gate; a recording without both records stops the capture as `command_boundary_unknown`.

- An executor image whose volume declaration or identity refuses at preflight, submission or the
  claim no longer leaves the machine fence that disabled every later experiment: only
  `docker image inspect` ran, no probe container, so the refusal settles clean; an unconfirmed
  probe container still keeps the fence.
- A CLI CPU capture of many fresh processes lists the build IDs with hits of every recording, in
  order, not only the first: `binary_build_id_present` is no longer `false` when only a short
  first execution had no AF sample. A listing that fails or is malformed refuses the capture,
  naming its recording, instead of being read as no build IDs.

- Performance Lab CPU captures and their capability proofs decode every recording with
  function-level `perf script --no-inline`, so a CLI capture of hundreds of fresh-process
  recordings no longer spends its diagnostic budget expanding inline frames (4.7 s against
  0.09 s per real recording). Samples, losses, unknown frames, sampling settings and the
  retained recordings are unchanged; the diagnostics page says the stacks are function-level,
  and the kept recordings and symbols can be decoded again with inline expansion.

- The worktree-capture regression `capture::an_index_change_alone_invalidates_a_pass` now proves
  what its name says. Its repository keeps its administrative directory, the real index included,
  beside the worktree (`git init --separate-git-dir`), outside the root the capture's watcher
  monitors. The staged file is in the worktree before the capture starts, and only `git add`
  runs between the passes. The test asserts that the index lies outside the worktree, that every
  entry under the worktree keeps the same mode, bytes, and inode and time stamps across the
  staging, that `git ls-files -s` did change, and that the capture took exactly two attempts.
  The fence-and-probe settle wait and its scripted test are removed: they declared the watcher
  settled on an empty queue, which cannot prove that no repository callback is still coming.
  Capture itself is unchanged.

- A build or sample image whose `docker image inspect` identity is malformed (a field that is not
  JSON, an ID, OS or architecture that is not a string, repository digests or environment that
  are not a list of strings) now refuses as `build_image_malformed` before any claim, build or
  probe container, and leaves no machine fence, instead of escaping as a JSON or type error that
  kept the fence and disabled every later experiment.

- A build or sample image identity from `docker image inspect` whose fields nest deeper than a
  list of strings, or whose bytes are not valid UTF-8 (an environment `PATH` holding byte 0xff),
  now refuses as `build_image_malformed` before any claim, probe container or build, and leaves
  no machine fence. Before, deep nesting below the byte bound could escape as a `RecursionError`
  that kept the fence, and invalid bytes were silently replaced and admitted.

- A SIGTERM or SIGINT to a local performance controller (`executor comparison-run`, the
  executor service) during a shard now cancels the whole controller. Before, the shard's own
  handler consumed the signal and the controller went on to the next shard and the next queued
  original. Now the shard seals its `interrupted` record, no later shard or original starts,
  and the original's scratch is removed. With that cleanup confirmed the original ends
  `interrupted` with its partial evidence and the machine fence settles; unconfirmed, it is
  `uncertain` and the fence stays. The original is never replayed. A shard run alone still
  just ends `interrupted`.
- A telemetry build record (`af.perf-telemetry-build/2`, inside `af.perf-telemetry-result/3`)
  accepts the build image exactly as build admission does (ADR-0170): a local image ID
  `sha256:<64 hex>` or a manifest digest `name@sha256:<64 hex>`. Before, a telemetry build in
  an image named by its local ID compiled both sides and was then refused at the record. A tag,
  a tag before a digest, an uppercase name or a short ID is still refused, and records and
  results of the previous versions are refused.

- The performance laboratory's pre-build host capability runner holds its tool's process-group
  leader unreaped until the group settles, so a killed descendant that a subreaper keeps
  unreaped counts as exited, not as an unconfirmed end, and no recycled group is signalled. The
  PTY first-frame driver reads the browser's start before its exit watcher, so a refused watcher
  no longer turns an older unreadable process of the same user into an unconfirmed cleanup.
- A native release comparison binds every reused member to its frozen configuration and plan: a
  narrower same-key original (another telemetry profile or experiment set) refuses the
  comparison before any claim, and status, report and export never count it as coverage. The
  telemetry experiment registry is `af.perf-telemetry-lab/3`; `/2` is refused.
- Submission admits the selected releases' declared workloads before any claim or build: the
  telemetry bench refuses a release no fixture contract names (v0.11.9) instead of measuring it
  under the current contract, a core original with CLI cases needs an adapter for both sides,
  and the sample image's own interpreter, shell, driver modules and containment are probed in
  one owned container under the machine exclusion.

- A termination signal that a performance shard consumes during its final slot now ends the
  shard `interrupted` (`cancelled`), not `complete`. Before, the shard checked the signal only
  before the next slot, so a final sample that returned normally sealed a complete shard inside
  an interrupted original. Every completed sample is kept and none is counted missing. A stop
  the slot already made, such as an uncertain cleanup, is kept. Under a controller the
  cancellation still stops every later shard and original.
- Local core submissions now admit each side's native library workload before any claim or
  build. The native probe adapter registry is `af.perf-adapters/2`: each adapter declares the
  first AF release it covers (`min_version`, 0.12.0-rc.3 for the public-API probe). A release no
  adapter declares (v0.11.9), or a plan contract no declared adapter serves, is refused even
  for a library-only plan. `/1` is refused.
- CLI admission now checks every selected process case against the side's chosen adapter. A
  command the adapter does not declare, or declares pending, is refused with its reason: for
  example, `tui_open` on 0.12.0-rc.3 under `af_cli_v1`. The adapter's runnable commands stay
  admitted.

- The Linux-only host observer regression that runs a child subreaper no longer writes Python
  bytecode into a writable checkout. Its child runs with `-I`, which ignores
  `PYTHONDONTWRITEBYTECODE`, and does not inherit the parent's `-B`, so in CI it created
  `perflab/__pycache__`, and every later authority check refused that source. The child now
  suppresses bytecode itself and imports a disposable writable copy of `perflab`; the test
  asserts that the copy stays bytecode-free and that the copy was the source imported.

- `executor comparison-verify` now derives a native comparison's report again from the bundle
  alone (the declaration's members, each original's state bound to its sealed result, the
  aggregate recomputed from its partitions, run and verdict) and refuses a report that claims
  anything else. A failed telemetry original or queued members relabelled complete, with
  report and manifest rehashed, are refused; honest incomplete and running bundles still verify
  as what they are, and a complete comparison keeps its failing verdict. The
  `af.perf-comparison-report/1` contract refuses a complete lane over an original that is not
  complete, and a complete comparison over one that is not verified
  ([ADR-0240](docs/adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md)).
- A CPU capture whose recordings never hit the profiled executable's known build ID is omitted
  as `executable_not_sampled` and nothing is rendered from it; `profiles.json` refuses such a
  capture without that omission. A build-ID-less (musl) executable stays bound by its exact hash
  and symbol archive.
- The local executor guide gives the full release comparison's configuration (the whole
  nightly family on the musl target in 8 serial shards, the 12 manual telemetry runs, a fresh
  candidate journal) and the checks of its frozen plan and telemetry workload before it runs.

- The local executor guide's full release comparison runs the whole nightly family in 8 smaller
  serial shards (2932 slots, 4 serial originals of 2 shards) instead of the tier's 4: on
  v0.13.0 against v0.14.0-rc.1, a measured 4-shard first shard stopped at 738 of 776 slots
  inside its unchanged 45-minute window. Cases, pairs, windows, deadlines and the 12 manual
  telemetry runs are unchanged, and the failed run stays recorded as it is.

- A pull request that adds entries to `.config/test-quarantine.json` now names them in its
  description: `python3 scripts/pr-quarantine.py` prints the block between
  `<!-- af-pr-quarantine:v1 -->` and `<!-- /af-pr-quarantine -->` (the title
  `**Quarantined tests added: N**` and each test's state, expiry and why), the template has a
  `Test quarantine` section for it, and the `PR report` check renders it again from the pull
  request's commits, refusing a missing or differing block, and a stale one when none is added
  ([ADR-0268](docs/adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md)).

- The owner's nightly publish step: `scripts/nightly/publish.py publish --config nightly.toml
  --date YYYY-MM-DD --report DIR` verifies a built night (archive digests, `SHA256SUMS`, its
  minisign signature), publishes it as the GitHub pre-release `nightly-YYYY.MM.DD` at the
  night's commit with the two archives, `SHA256SUMS`, `SHA256SUMS.minisig`, `nightly.json`,
  `daily.json` and `report.html`, sends the report's `digest.md` as one plain-text Telegram
  message, prunes the nightly pre-releases beyond the newest `keep_nights` (14 by default),
  the published night included when it is that old, without touching drafts or any other
  release or tag, and writes the receipt `af.nightly-publish/1`.
  Publishing a night again replaces only its notes and report and never its shipped bytes; a
  skipped night sends one line, once, and publishes nothing. `nightly.toml` gains a `[publish]` table
  naming a separate write token, the optional Telegram bot and chat, and `keep_nights`
  ([ADR-0272](docs/adr/0272-publish-nightlies-as-pre-releases-and-prune-them.md),
  [`docs/nightly.md`](docs/nightly.md#publishing)).

- A `github_actions` performance executor configuration that declares `[core.windows]` is now
  refused when it is admitted, before any original is reserved or dispatched: `performance.yml`
  has no windows input, so the hosted run would silently have measured the tier's own windows.
  Without windows, hosted dispatch is unchanged, and local declared windows still work.

- The nightly build's lock-rewrite test resolves `cargo metadata --locked --offline` for the
  host platform only, through a private Cargo home that holds only the host's crates. It no
  longer fails offline on a cache filled only for Linux. It still requires Cargo's stale-lock
  refusal (both the Cargo 1.88 and the newer wording) when only `Cargo.toml` moves.

- Issue capture for asynchronous triage
  ([`docs/design/issue-triage.md`](../docs/design/issue-triage.md), rollout step 1): a new
  "Raw note (triaged automatically)" issue template with three fields (`What I saw` required,
  `Evidence` and `Repro` optional); the bug template now requires only `What happened`, the af
  version and `Evidence`; every issue template applies `triage/pending`.
  `scripts/backlog-labels.py` prints (or with `--apply` runs) the `gh label create --force`
  commands for the 24 `class/`, `size/`, `pipeline/` and `triage/` labels, and `--migrate` moves
  open issues from `Agent UX Improvement` to `class/aix` and from `test-perf` to `class/sdlc`; it
  never deletes a label. `AGENTS.md` gains the rule to file a defect met during work raw and
  continue.

- A native release comparison's trace lane is complete only when every case the aggregate
  verdict selects has a baseline and a candidate trace without omission whose region coverage is
  complete. A missing side, an omitted side, a `partial` or a setup-only `region_missing` trace
  leaves the lane failed with its reason, in `comparison-report` and `comparison-verify` alike;
  such an honest incomplete bundle still verifies as incomplete
  ([ADR-0176](docs/adr/0176-diagnose-cli-cases-and-contained-linux-runs-and-bound-every-step-and-seed-before-it-is-used.md)).
- Each diagnostic profile of a comparison must carry exactly the selection the bundled
  aggregate's verdict derives (mode, limit, parent verdict digest, cases and reasons) and a parent
  receipt naming that aggregate's result, plan and verdict. Valid children of a case the
  aggregate did not select, or of another aggregate, never complete a lane, however their
  results, states and the export manifest were resealed.

- The owner's daily nightly report: `scripts/nightly/report.py compose --config nightly.toml
  --date YYYY-MM-DD --output DIR` writes `daily.json` (`af.nightly-daily/1`), a self-contained
  `report.html` and a Telegram `digest.md` of at most 3500 bytes from the night's
  `nightly.json`, the nightly executor's verified core and telemetry originals (bound to the
  night's head and baseline, the measured binaries to the original's sealed builds record), the
  trend of up to four headline instances over the last `history_nights` earlier nights, GitHub's
  backlog and three machine facts. Every missing or refused input leaves its section unavailable
  with the reason; only a night without `nightly.json` is refused. `nightly.toml` gains a
  `[report]` table, and `build.py` and `report.py` share one bounded GitHub reader on
  `urllib.request`, whose timeout is now 30 s for the connection as for each read
  ([ADR-0271](docs/adr/0271-compose-the-nightly-report-from-the-nights-record-and-the-executor-journal.md),
  [`docs/nightly.md`](docs/nightly.md#the-daily-report)).

- A native release comparison's CPU lane is complete only when every case the aggregate
  verdict selects has a usable baseline and candidate capture (no omission, at least the frozen
  registry's `minimum_samples`, its own collapsed stacks) and both directions of its
  differential flamegraph name exactly those captures' collapsed stacks as inputs. Captures
  removed, a side missing or omitted, too few samples or a render of other inputs leave the lane
  failed with its reason in `comparison-report` and `comparison-verify` alike, however the
  surviving SVG and every receipt were resealed; an honest incomplete bundle still verifies as
  incomplete. The profile's registry must be the installed producer's.
- `executor comparison-report` and `comparison-export` derive the core aggregate's partition
  entries, run, verdict, result, coverage and regressions again from the admitted partitions,
  as `comparison-verify` does from a bundle. An aggregate altered in the journal, even before
  its diagnostic children were submitted with matching parent receipts, is refused: the report
  is incomplete with verification `refused`, and its export verifies as that same report.
  `comparison-status` still reads cheaply without verifying
  ([ADR-0240](docs/adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md)).

- The `PR report` check no longer fails a pull request whose `Lines added` block is stale or
  absent: it renders the block from the pull request's commits and writes it into the
  description itself, changing only the text between `<!-- af-pr-lines:v1 -->` and
  `<!-- /af-pr-lines -->` (or inserting the block right after the `af task report` block), and
  passes. The job now holds `pull-requests: write`; it still checks out only the base branch and
  runs no code of the pull request. When the write is refused, the check fails as before and
  prints the block to paste, now for an absent or misshapen block too.
  `scripts/check-pr-report.py --refresh-into FILE` writes the refreshed description to FILE. The
  `af task report` block is still the author's, and its rules are unchanged
  ([ADR-0270](docs/adr/0270-let-ci-maintain-the-lines-added-block.md)).

- The issue-triage Task, staged for the owner to install
  ([`docs/design/issue-triage.md`](../docs/design/issue-triage.md), rollout step 2):
  `fixtures/issue-triage/` holds the `triage` kind on the report profile, the `backlog/triage`
  pipeline in the `kernel/report` shape, the `backlog/triage-author` (Codex `gpt-6-astra`,
  `read-source` only) and `backlog/triage-verifier` (Claude Opus 5.5) Workers with their shared
  catalog, contract fixtures and install steps, and an example Task for #432 that plans with
  zero Attempts. `schemas/issue-triage-v1.json` and `schemas/issue-triage-merged-v1.json` define
  `af/issue-triage@1` and `af/issue-triage-merged@1`; `scripts/backlog-check-triage.py`
  validates both triagers' documents, refuses a size below `L` for a named contract,
  schema-version, budget or sandbox-boundary change, an ADR with size `S` and a fixed or partial
  claim without a reachable commit or merged pull request, holds any `security` triage, and
  merges the two into one record (exit 0), a refusal (exit 1) or a hold (exit 3).

- `executor comparison-report`, `comparison-export` and `comparison-verify` now refuse a core
  aggregate that names another comparison ID or frozen plan digest than its declaration, and
  one that leaves out a complete, admitted partition of this comparison by labelling it
  `refused`. Each partition's inclusion and verification are derived from its binding,
  terminal state and admission, as the aggregate writer derives them, so the check holds even
  when the diagnostic children's parent receipts were resealed to the altered aggregate. The
  report is incomplete with verification `refused`. A partition that is incomplete, foreign
  or not admitted still reports honestly as incomplete
  ([ADR-0240](docs/adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md)).

- The owner's nightly train runs unattended on the VM as systemd units: `af-nightly.timer`
  starts `af-nightly-build.service` at 22:05 UTC, and the build hands over to
  `af-nightly-measure.service`, which hands over to `af-nightly-report.service` whatever the
  measurement did, which hands over to `af-nightly-publish.service` (units in
  `scripts/performance/service/`). The new `scripts/nightly/measure.py submit --config
  nightly.toml` submits a built night's core and telemetry originals to the nightly executor and
  cycles it until both end or `[measure] deadline_minutes` (default 300) pass. Every step takes
  `--date`, or `--night-of UNIT` (the UTC date systemd last started UNIT, which the units use),
  or else today's UTC date, and prints the night it chose; `report.py compose --output-root DIR`
  writes `DIR/<date>` or the next free `DIR/<date>.<k>`, `publish.py publish --report-root DIR`
  publishes the newest, and the configuration's new `reports_root` is the default root of both.
  The build also reads the key's passphrase from the systemd credential
  `af-nightly-sign-password`. [`docs/nightly.md`](docs/nightly.md#the-nightly-chain) is the
  runbook ([ADR-0273](docs/adr/0273-run-the-nightly-chain-as-systemd-units-on-the-owners-vm.md)).

- Add a deterministic, synthetic two-partition comparison regression proving complete native
  core and aggregate verification through report, export and copied-bundle verification.
  Completeness stays separate from a failing performance verdict; this test makes no product
  performance claim and changes no runtime behavior.

- The staged issue-triage Task fits its budget of
  [`docs/design/issue-triage.md`](../docs/design/issue-triage.md) §6.1: each triager has
  40,000 tokens and 500,000 ms per Attempt, and `fixtures/issue-triage/example/task.json` plans
  with 150,000 tokens, 1,200,000 ms and 8 Attempts. `scripts/backlog-check-triage.py` now
  requires the verifier's own `Triage` block for every outcome and the seven identity flags
  (`--task-id`, `--document-id`, `--evaluation-id`, `--bundle-sha256`, `--main`,
  `--policy-version`, `--event-id`) for every merged record, exiting 2 without one; holds an
  issue before reading any input on a `class/security` or `triage/held` label from `--label` or
  `--owner-label`, printing the private `af/issue-triage-hold@1` with exit 3; reads the
  `Triage` block from the report's canonical bytes as well as its presentation; and counts a
  commit written as `commit <sha>`, as a code span or alone whatever its mix of digits and
  letters. `af schema show` prints `af/issue-triage@1`, `af/issue-triage-merged@1` and
  `af/issue-triage-hold@1`.
- Label holds return even with unreadable reports or malformed draft sections; non-held drafts
  whose `sections` is not an array are refused with exit 1. The triage script's tests run on
  Python 3.9 using only its standard library, including exact Worker allowance checks.
- A security class from the author holds before reading the evaluation; one from the verifier
  holds before reading pulls or hand-triage, or processing merge, evidence or publication
  identities. Both print only the existing private hold with exit 3. Non-string `Triage` and
  `Rationale` draft bodies are refused with exit 1, empty stdout and a one-line diagnostic;
  missing or null bodies keep the blank-section refusal, and label holds still take precedence.

- `docs/test-quarantine-claw.md`: the Claw confirmation runbook now builds a small image with the
  prebuilt cargo-nextest 0.9.132, runs the clone and the confirmation as uid 1000, holds the
  performance laboratory's anchored production `MachineLock` across Docker in a host Python
  parent, and runs detached as `afq-confirm`. Host imports use a fresh, verified `COMMIT` archive
  of the whole authority package outside container mounts; dirty authority bytes or executable
  bits refuse before import or Docker. Cleanup stays inside the fresh host-only directory without
  following links.
  Preparation uses `sudo chown` only for non-root SSH users other than uid 1000. The launch checks
  the required root-owned inode anchor, binds its exact identity directly to acquisition without
  rereading or enabling lock creation, and checks the experiment fence under the lock, refusing
  missing, unsafe or replaced coordination state and requiring operator provisioning/recovery
  ([ADR-0240](../docs/adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md));
  a busy-lock retry repeats only the launch, preserving the prepared checkout.
- Both production executor lock paths bind the required anchor identity without rereading or
  creating a lock; explicit test directories still need no installed anchor. Confirmation fences
  before Docker and settles its fence only after a successful inventory confirms `afq-confirm`
  is absent, including stopped containers and `--rm` cleanup. Parent death, Docker launch failure,
  inspection failure or a remaining container retains the fence for operator recovery; a nonzero
  confirmation result with confirmed container absence releases it and keeps that exit status.

- Nightly publication now validates the complete daily-report contract and binds its date, tag, repository and build head to the selected night before any GitHub or Telegram write.
- Report composition now detects replacement of its new output directory by either a link or another real directory and writes no files into the substitute.
- The nightly Cargo-rewrite test uses a hermetic locked/offline resolver model by default; the real-Cargo integration remains available explicitly with `AF_NIGHTLY_REAL_CARGO=1`.
- Authenticated GitHub and Telegram writes no longer honor ambient proxy variables, and nightly release answers are bound to the selected tag and their own release id before amendment or upload.
- Nightly measurement rejects a duplicate executor request id instead of allowing one unfinished original to hide the other, and fractional systemd start timestamps retain millisecond precision at the 23-hour boundary.
- Nightly report tests read committed gzip fixtures so their archive goldens are stable across Python and zlib versions.

- Avoid repeated CLI parsing and help rendering at startup, and skip usage-document command
  lookup for help/version display results, preserving help text, errors and dispatch behavior.
  Claw performance validation is pending; this is not yet a verified regression resolution.

- Add a native Pi Provider using an embedded AF SDK host, pinned to Pi 1.4.0 with Node
  >=22.19 and explicitly registered `openai-codex` stored OAuth. Task, Review and doctor share
  exact account/model admission, confined file tools and partial usage accounting. Registration,
  status and model discovery are token-free; paid live smoke was not run. See
  [Pi SDK host decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-own-the-pi-sdk-host-and-confine-its-tools.md).
- Resolve Pi test fixtures from the runtime Workspace when reusing compiled gate tests. Discover
  installed SDK test paths portably and verify nested writes and typed replies through a real
  SDK agent turn with mocked transport; report missing real-SDK coverage explicitly.

- Update onboarding, Provider removal UI and telemetry invocation fixtures to write Provider
  registry version 2, restoring their workflows with the current Pi-capable registry contract.

- Wrap the Pi setup and Provider catalog names in `af help json` within 100 columns.

- Embed the nightly minisign public key so `af self channel nightly` and the installer can verify signed nightly builds; the release key remains separate and unchanged.

- Canonical JSON formats integers directly into its output buffer, avoiding a temporary String.

- Give the proposed Pi SDK host decision its own
  [date-topic identity](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-own-the-pi-sdk-host-and-confine-its-tools.md),
  preserving accepted ADR-0274 for Scenarios and all accepted nightly decision identities.

- Nightly publication reads bounded files in chunks, so a large limit does not become a giant allocation before any remote write.

- Pi setup discovers the SDK through the standard managed launcher without executing it,
  rejects unsafe version/entrypoint paths, and prints failed setup details on stderr while
  preserving JSON stdout. Cancellation fixtures bound readiness and retain usage/reaping checks.
- Retain the original nested-write issue and source-bound historical measurement in the
  [Pi validation record](https://github.com/PakhomovAlexander/afactory/blob/main/docs/design/pi-provider-validation.md), alongside current checks;
  no paid live smoke is claimed. The architecture remains proposed
  [Pi SDK host decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-own-the-pi-sdk-host-and-confine-its-tools.md).

- Pi setup now emits `af/pi-provider-setup@2` for all internal refusals, with safe stderr
  details and null identity/backend fields for invalid requests. Pi host protocol v2 requires
  a fresh delivered-prompt challenge before accepting inference results; immediate valid
  replies remain supported. Managed SDK discovery validates malformed versions in process.
  See [Pi SDK host decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-own-the-pi-sdk-host-and-confine-its-tools.md).

- Resolve Scenario schema fixtures from `AF_WORKSPACE_ROOT`, with the compile-time checkout as a
  fallback, so reused test binaries read the current gate sandbox.

- Add durable `af scenario` orchestration of existing Tasks, child Scenarios, signed decisions,
  bounded actions and waits, with pinned definitions, recovery, cancellation and safe owned-file
  cleanup. Publication requires separately scoped machine authority and an exact human signature
  ([ADR-0274](../docs/adr/0274-orchestrate-pinned-scenarios-and-admit-ant-occurrences.md)).
- Add `af ant` daily scheduling with explicit pinned timezones, unique occurrence receipts,
  overlap and missed-occurrence skips, pause/disable operations, and per-run and rolling budgets.
  Ticks run locally; no daemon, cron job, real instance or production grant is installed.

- Refuse repository-owned Pi Node executables, including Git worktree paths reached from
  nested directories. Require completed observations for every inference before Pi settlement,
  retaining unknown and partial usage on refusal. Correct the shipped Provider status v5 title
  and document its Pi SDK-host scope; verify prompt ordering with an observed child lifecycle.

- Bind each Scenario publication approval to one Action and its exact pinned grant, including
  receipt forwarding through child Scenarios; refuse approval reuse for a second publication.
- Install and sweep the machine Storage Budget for executing Scenarios and Ant ticks, including
  Runs without Tasks. Pause and disable now prevent a due Ant occurrence from launching on its
  first tick while preserving historical skip outcomes
  ([ADR-0274](../docs/adr/0274-orchestrate-pinned-scenarios-and-admit-ant-occurrences.md)).

- Validate the Pi SDK Provider against the merged main source, retaining historical evidence
  separately from the current focused checks and source-bound kernel measurement in the
  [validation record](https://github.com/PakhomovAlexander/afactory/blob/main/docs/design/pi-provider-validation.md).

- Refuse reuse of a publication Decision by any other decision-consuming Action, including
  notifications and uses through aliased child Scenario ports.
- Keep Ant occurrences skipped after a pause or disable between due time and the first tick,
  even when re-enabled before that tick; later eligible days remain schedulable
  ([ADR-0274](../docs/adr/0274-orchestrate-pinned-scenarios-and-admit-ant-occurrences.md)).

- Keep Pi documentation links valid in both change fragments and rendered release notes.
  Check the candidate's source projection against one versioned current measurement claim in the
  [Pi validation record](https://github.com/PakhomovAlexander/afactory/blob/main/docs/design/pi-provider-validation.md),
  retaining earlier measurements as historical evidence and paid live smoke as not run.

- Add ADRs with stable date-topic identities and discover them with
  `python3 -I scripts/adr.py list`, without editing a shared index or allocating a number.
  Existing accepted identities are preserved; the proposed Pi SDK host decision now has
  its own date-topic identity. See the
  [authoring decision](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/2026-11-02-add-independent-adrs-and-derive-the-catalog.md).
- Resolve Scenario Task receipts against the current Task contract schema after integrating Pi;
  the Task result wire shape and Scenario/Ant execution behavior are unchanged.

- ADR discovery refuses symlink files and directory components, reads only regular files beneath
  its declared directory, and emits no partial catalog on refusal. The
  [ADR guide](https://github.com/PakhomovAlexander/afactory/blob/main/docs/adr/README.md)
  preserves legacy identities without inferring their status.

- The independent performance executor carries both main's nightly originals and the durable
  release comparison: new originals are `af.perf-executor-request/3` (main's nightly submission
  plus a profile's parent and a comparison partition), request/1 and main's request/2 nightly
  originals stay readable, and a request/3 shape under an earlier version is refused. The
  configuration is `af.perf-executor/4`: `[core.windows]` declares a core plan's sampling and
  run minutes, frozen into the configuration and plan digests under the unchanged hard maxima.
  The full release comparison recipe declares 45 and 120 minutes over 8 serial shards in 4
  partitions; the ordinary nightly keeps its tier's 15 and 180. The partition ADR is renumbered
  [ADR-0269](docs/adr/0269-bind-comparison-partition-execution-to-reused-build-artifacts.md).

- The staged guarded kernel measures (`fixtures/performance/kernel-measure/`) are re-pinned to
  the protected harness of the integrated source, `sha256:0d9ea79c…` over 684 files, regenerated
  with `scripts/performance/cli.py harness-digest --write`; their measures are unchanged.

## [0.14.0-rc.3] - 2026-10-29

### Authority compatibility

Committed .af/ policy valid under 0.13.0 needs no hand edit. Run af onboard --refresh-lock to pin 0.14.0-rc.3 and its signed bytes. State written by other releases remains unsupported under ADR-0145.

### Changes

- release: v0.14.0-rc.2 (#458)
- tests: the TUI hand-off tests wait for the panes' re-read to settle before reading the bar; on the macOS release runner the spinner frame was still showing, which stopped v0.14.0-rc.2
- CI: a `release/` pull request runs the macOS leg the release runs, so a macOS-only failure stops the pull request before its merge cuts the tag

## [0.14.0-rc.2] - 2026-10-29 [YANKED]

Tagged but never published: two TUI hand-off tests raced the panes' re-read on the macOS release runner. Its changes ship in 0.14.0-rc.3.

### Authority compatibility

Committed .af/ policy valid under 0.13.0 needs no hand edit. Run af onboard --refresh-lock to pin 0.14.0-rc.2 and its signed bytes. State written by other releases remains unsupported under ADR-0145.

### Changes

- release: v0.14.0-rc.1 (#455)
- af self optimize: repository-relative source paths; name an unavailable source (#456)
- release workflow: the packaged-binary smoke accepts `af review plan`'s binding refusal that carries the plan in `details.plan` (#363, #434); v0.14.0-rc.1 was tagged but never published because of it
- the smoke is now `scripts/release-smoke.sh`, run with a private HOME by the release on each packaged binary and by every pull request's base job on its debug binary, so a change that breaks it fails its own pull request
- `scripts/af-pin.py --check` skips a `CHANGELOG.md` section marked `[YANKED]` (tagged, never published), so the release after a dead one is judged against the newest published release (ADR-0138)

- `af self optimize` resolves a relative `[[sources]].path` in `.af/optimization-sources.toml`
  from the repository root, like every other `.af/` path, instead of from `.af/`: a source
  declared as `history.jsonl` that lived at `.af/history.jsonl` is now declared as
  `.af/history.jsonl`. A declared source that is missing or cannot be opened or read, a read
  failure after it opened included, still records the unchanged gap `unavailable_<adapter>_<hash>`,
  which does not name the source; the command now names it on stderr before the run, with its
  `source_id`, resolved path and whether it is missing or unreadable (#196).

## [0.14.0-rc.1] - 2026-10-29 [YANKED]

Tagged but never published: the release workflow's packaged-binary smoke refused the binding refusal of `af review plan` (#434). Its changes ship in 0.14.0-rc.2.

### Authority compatibility

Committed .af/ policy valid under 0.13.0 needs no hand edit. Run af onboard --refresh-lock to pin 0.14.0-rc.1 and its signed bytes. State written by other releases remains unsupported under ADR-0145.

### Changes

- release: v0.13.0-rc.2 (#337)
- chore(deps): bump actions/setup-python from 7.0.0 to 7.1.0 in the actions-minor-and-patch group (#339)
- release: v0.13.0 (#344)
- perf: connect telemetry experiments and diagnostics to the performance lab (#338)
- test: preserve private AF fixtures across filesystems (#350)
- fix(perf): run real telemetry fixtures within bounded scratch (#354)
- fix(perf): bind CPU symbol evidence and prevent perf cache cleanup failures (#356)
- perf: declare the replacement hosted calibration cohort (#377)
- docs: rewrite the README for people and agents (#383)
- Stabilize guarded macOS performance gate (#345)
- feat(ci): add label-controlled test classes and fast/full releases (#342)
- test: prove release profiles in CI without publishing (#396)
- fix: land reviewed telemetry and test-validation follow-ups (#404)
- ci: default every PR to fast validation (#405)
- gate: fast Task gate, manual kernel measurement, targeted Worker tests (ADR-0251, ADR-0252) (#419)
- feat(perf): run Performance Lab independently on a locked VM (#398)
- Add the default Task pipeline to the catalog (ADR-0253) (#422)
- tui: open the browser before any Store is read (#402) (#407)
- Agent UX, first tier: sandbox-aware probes, agent entry point, classified refusals (#392)
- fix(perf): confirm container removal by a typed outcome, within its allowance (#388) (#417)
- feat(task): close out #331: attempt-wall sealing, worker input trees, check walls, typed acceptance, error@2 recovery, stress proofs (#428)
- Agent UX, next tier: additive Task onboarding, review JSON and first screens, Task waits (#423)
- Agent UX, later tier: native reviewer schemas, command catalog, findings handoff, attention view, event stream (#429)
- catalog: carry the kernel's diff_subject input in the default reviewer packages (main's default pipeline does not compile since #428) (#437)
- Derive Task gate evidence from the check report, one tests record per run (#346) (#438)
- Batch scratch enforcement syncs within the existing verification budget (#442)
- tests: make the macOS kernel gate pass again on main (wrapped next lines under a long TMPDIR, read-only copies in the receipt migration) (#440)
- Agent entry point: four rules, skills Codex loads, refusals that name the next command (#363, #394, #434) (#444)
- tui: shape the browser around what a person looks for (limits always, the Project's view, f for what runs) (#446)
- docs: correct the long-TMPDIR counts in the local executor note (#447)
- fix(provider): match errno values on word boundaries (#448)
- fix(handoff): keep the requested change and verification in a long agent prompt (#450)
- fix(task): refuse a planned Task on every event poll; bound the follower test (#451)
- fix(catalog): complete the effects of four commands (#453)
- Review screens: compact plan path list, onboarding preview width, starter boilerplate (#454)
- chore(af): make the default pipeline afactory's [task.defaults] (#449)
- Offer a light default pipeline for small changes (ADR-0262) (#452)
- perf(tui): bare af's first browser frame as a performance target (ADR-0258, Task B of #402) (#439)
- tests: read a wrapped next line exactly as a shell does (follow-up to #440) (#445)

Calibration groups now take separate ID, CPU model and pinned registry-image arguments,
preserving `@` inside both CPU names and complete OCI references. Calibration dispatches carry
the checked full main SHA: a moved or missing source is visibly refused as a non-member before
planning or measurement. The retained operator entry point supports genuine preflight with
`--dry-run` while disabled, preserves durable one-shot intent and ambiguous-request latches,
and has synthetic parser, workflow and operator regression coverage. The old cohort remains
frozen; a new cohort must be declared from the committed repaired producer with fresh history,
future dates and exact observed groups. No deployment, calibration readiness or activation is
claimed.

Make performance seed-refusal fixtures exercise both `0022` and `0077` creation umasks,
restore the process umask even on setup failure, and compare original modes and bytes after
refusal. Model macOS protected executable resolution in the samply capability fixture so
Linux system symlinks cannot change its expectations, retaining flags, version, self-built
and hardened-runtime coverage. Production admission and profiler protections, golden oracle
bytes, gates and budgets are unchanged.

- Contain telemetry experiments and collect only results verified under their authority. Every
  execution of `cli.py telemetry-run` runs through one executor. `--mode linux_container`, the
  only mode for a pull request, gives each execution its own container of the pinned image with
  only its own scratch directory writable, bounded while it writes. An uncertain cleanup or a
  changed binary, authority, corpus or result stops the run. A document is admitted only as its
  planned run, with every figure recomputed (read latency included), and a result verifies only
  under exactly its measurement authority. The workflow builds in the pinned image and uploads
  only what `telemetry-admit` verified and found credential-free. The new
  `cli.py telemetry-collect` lane keeps verified results in a locked, bounded history beside the
  unchanged archive collector
  ([ADR-0215](docs/adr/0215-contain-telemetry-experiments-and-collect-only-results-verified-under-their-authority.md)).

- Bring Telemetry into the performance laboratory while preserving the timing verdict and old
  calibration cohort bytes. The integrated `performance.yml` includes published-main changes
  and the dispatch-head repair; it requires a fresh cohort from the final committed reviewed
  producer. `cli.py profile --telemetry spans|content`
  records each eligible CLI case per side and reads it back through that side's own
  `af telemetry` documents and their committed schemas. The child page and report show phase
  rows, a timeline and a Perfetto file, with partial evidence named and never complete
  (`af.perf-profiles/5`, `af.perf-report/3`). The advisory `Performance telemetry` workflow and
  `cli.py telemetry-run|verify|history` measure Telemetry's overhead, invocation cost and read
  latency on a baseline and a candidate binary, judged by each script's own rule and compared
  only per level on one host. `cli.py probe --trace-output` gives the `authority_runtime_new`
  investigation a phase breakdown
  ([ADR-0214](docs/adr/0214-integrate-telemetry-into-the-performance-lab-as-diagnostics-and-advisory-experiments.md)).

Performance Lab reference generation now constructs deterministic letters, padding and source-file
fill from their literal periods and scans the exact restricted ASCII domain without Python loops
per character. The independent oracle still rederives every expected fact for the supplied registry;
all committed golden bytes are unchanged. Six unprofiled samples on one host reduced the focused
two-document median from 3.934 s to 0.987 s; this is not a product or complete-gate speed claim.
The [measurement report](../docs/performance-reference-throughput.md) retains every sample and digest.

Accounting fixtures renew their existing three-second writer lease through setup and operation
boundaries. Task dispatch now releases an admitted but unstarted reservation when cancellation
or authority checks stop it before launch, keeping the original scheduler failure. Ordinary
accounting appends may revalidate and retry once after a proven suffix of only the same live
writer's heartbeat renewals; other changes, expiry, stale writers and owned cross-log fences
still refuse. Review's outstanding-Attempt error names pending IDs and scheduler reports.
Deterministic regressions cover those failure paths; no earlier intermittent failure is
claimed resolved without its original evidence
([ADR-0218](docs/adr/0218-reapply-an-accounting-append-once-after-only-this-writers-heartbeat-renewals.md)).

Repair three repository planning fixtures that substituted command Workers under
`distinct_models = true`: reuse the published model-preserving replacements, isolated fake
Provider probes, admission reservations and check-tool PATH, with same-model and command
refusals before dispatch. Fix the credential fixture's whole-message `sk-` collision with a
trusted executable path by checking complete synthetic secret markers, retaining exact
withheld-line and safe-stderr assertions, and exercising an explicit `task-sk-parent` directory;
production redaction is unchanged. Regenerate the protected harness inventory and policy with
the existing generator (output is byte-identical); preserve `.af/`, the old cohort and
the captured integrated `performance.yml`, including published-main and dispatch-head changes.
At this earlier fixture-repair checkpoint, Rust 1.88.0 formatting and all three staged-generator
tests passed. The focused credential, positive/negative planning, original scratch/source-mutation report and
lease-fencing cases could not compile because cached Cargo dependencies were missing and
`static.crates.io` DNS was unavailable; Clippy was blocked for the same reason. At that checkpoint,
the report lease conflict remained unreproduced and unresolved: the exact append permit checks
sequence and expiry inside an IMMEDIATE transaction, and ADR-0128 documents a reserve-renewal race, but
neither identifies this failure's cause. No lease, deadline, retry or suite policy changed;
sealed-gate, independent review and goal acceptance were pending. Subsequent deterministic
settlement evidence and its limits are recorded in
[the settlement repair report](docs/performance-task-settlement-repair.md); final acceptance
must come from the enclosing Task's sealed-source gate, independent reviews and evaluation.

- Reconcile the mechanical Performance Lab merge with published main: keep published ADR0001–0213
  and their references, resolve the ADR index conflict, and renumber the eight unpublished lab
  decisions to ADR0214–0221. Preserve the published CLI isolation fixture and changelog, release
  and policy bytes, historical hashes and measurement evidence. Align documentation, source,
  help and configuration references, and regenerate schema descriptions and protected inventory
  and staged policy with the existing generators. Substantive decisions and behavior are unchanged; the
  [numbering table](docs/performance-telemetry.md#adr-numbering-after-source-reconciliation)
  records the simultaneous renumbering. Scope implementation and deployment limitations to their
  recorded checkpoints; current operations require dated operator records. No cohort is declared
  or activated and no deployment is performed by this reconciliation. The final sealed-source
  gate, independent reviews and goal evaluation remain the enclosing Task's acceptance work.

Repair trusted local telemetry execution under a Linux ancestor subreaper. Keep the script
leader unreaped while ending its owned process group, distinguish terminal processes from
executing survivors with complete bounded evidence, including a zombie leader with live
threads, and keep failed observations uncertain.
Leftover live descendants still fail the run, deadlines still stop the group, and cancellation
or active disk-check errors clean up before propagating. Isolated subreaper regressions reproduce
both predecessor failures without changing the verdict sample bound or telemetry profiles.
The ancestor and inner regression helpers resolve the captured source from their own file path;
all six modes launch without inherited `PYTHONPATH` and from a temporary working directory.

Fix telemetry collection repeatedly selecting the same newest run prefix when completed
history exceeds the per-cycle run cap. List within the existing page bound, then rotate
bounded processing through a locked, atomically written attempted-run position. Old verified
results can reach history; missing, expired and refused results and higher attempts remain
eligible within lookback. A fixed upper run ID keeps new arrivals from extending a rotation.
Incomplete listings and capped or interrupted cycles report their
limits. The new `af.perf-telemetry-collection-position/1` scheduling record fails closed on
invalid state; the telemetry runbook documents operator reset and reachability limits.
Artifact admission, history bounds and the archive lane retain their contracts.

The native gate now has a dedicated Linux child owner around its complete execution.
It promptly reaps exited orphans while tests run, so an outer AF subreaper does not
accumulate gate zombies. Each owner waits only for its own children and reserves the
gate leader's status; normal execution lets live descendants finish. After leader exit,
live descendants have ten seconds to drain before the gate fails and performs bounded
termination. Cancellation forwards the signal, then escalates after two seconds and
allows two seconds to confirm cleanup. An unconfirmed cleanup is reported as a failure.
The body and ordinary descendants retain the enclosing supervisor's process group, so its
immediate SIGKILL reaches even adopted orphans that clear their environment. Cooperative
cleanup signals only unreaped child PIDs, never the enclosing group or unrelated siblings.
This is lifecycle management, not containment; an uncatchable kill of the owner still
requires outer-supervisor reaping, and descendants that detach and clear their marker can
escape that cleanup. Non-Linux hosts execute the original gate body directly after restoring
Python-ignored SIGPIPE and available SIGXFZ/SIGXFSZ to default signal dispositions.
The lifecycle contract and platform limits are recorded in ADR-0219.
Tests, native check targets, timing/JUnit output and gate resource budgets are unchanged.

- Make the Store wide-usage and Review provenance fixtures deterministic with scoped unit-test
  time, retaining their original reservation and verification limits. Add real Store dispatch
  boundary, durable accounting and clock-isolation regressions
  ([ADR-0220](../docs/adr/0220-control-store-fixture-time-with-a-scoped-thread-clock.md)).
  Qualify the concurrency fixture's `Barrier::wait` calls to avoid false child-reap matches
  in the unchanged source guard, preserving simultaneous clock synchronization.

Performance laboratory whole-source repairs:

- Run every disabled dispatcher dry-run guard even with an uncertain retained intent; preserve
  the journal and never dispatch from preflight.
- Admit read latency only with the generator's complete corpus counts and content index.
  Version its raw protocol and registry to v2, retaining the existing statistical bounds.
- Bind measurement identity to the complete laboratory code/schema/fixture closure. Retain
  trusted authority trees, require matching installed verifier semantics and re-verify history;
  history v2 records the authority location and counts its bytes.
- Bound collection, Git, local verification, import, retention, history and cleanup by one
  absolute deadline. Collection v2 records unknown accounting honestly after interruption.
- Reconcile diagnostic executions with unique segment observations and metadata during capture
  and report admission; missing evidence is partial and contradictions are refused. The
  existing subreaper regression helper also recognizes Linux ESRCH on an opened process file
  as a vanished fixture process; permission and I/O uncertainty still fail.

No new cohort, hosted measurement, deployment or performance improvement is claimed. Existing
calibration bytes, verdict thresholds, containment and lifecycle repairs remain unchanged.

Fix telemetry collection interruption boundaries: revoke HTTP exchanges before terminal
accounting, synchronize socket ownership with cancellation, and close history lock descriptors
even when the deadline interrupts open or flock. A blocked cancelled resolver remains explicitly
unconfirmed and cannot perform later network operations.

Reconcile diagnostic retained counts, sealed/open execution summaries and both reader inventories
during capture and report admission. Contradictions are refused; observational differences stay
partial. Add production-path interruption and hash-consistent report regressions without changing
schemas, budgets, calibration evidence or statistical policy.

Refuse diagnostic execution/span identity reassignment and duplicate immutable spans in either
reader inventory, including offline report rederivation. Distinct inventory changes stay partial.
Defer Python's deadline handler only across descriptor ownership transfer/close, including with
cancelled resolver threads still alive. Preserve bounded cleanup uncertainty in Python 3.9+
exception messages and persisted cycle, run, artifact and shared archive refusals.

Integrate the Performance Lab producer with published GA Task continuation, gate reporting,
warm layers and writer recovery while retaining telemetry diagnostics, containment, collection
and calibration guards. Preserve the production 60,000 ms lease and current performance
goldens; move the seven unpublished lab decisions to ADR-0214–0220. Make the two reported
short-Attempt Store fixtures and adjacent paths deterministic with the existing scoped test
clock, prove exact deadline refusal without spend, and align the slow accounting fixture with
GA's observed-usage recovery contract. This adds no cohort, deployment or performance claim.

Reconcile the published 0.13.0-rc.1 release and trusted PR Performance report with the lab:
retain numeric verdicts, exact-plan rendering, advisory qualification and unavailable/exempt
states, plus both workflow regression sets. Control the two observed-usage recovery fixtures
with the scoped Store clock, including explicit lease expiry, cold replay and fencing checks;
keep their original budgets and the binary-copy behavior unchanged. Validation uses the current
Python runtime and latest-stable CI policy; complete native acceptance remains separate.

Refuse unchecked installed dispatcher bytecode and module authority; bind telemetry artifacts
to retained original-event plans for each Actions attempt; compile hosted telemetry sources with
owned writable state and a verified image toolchain; and bound and account for interrupted
history report staging. Add a minimal live Docker permission smoke to validation. No cohort,
deployment readiness or performance improvement is claimed.

- Separate locked telemetry dependency fetching from offline, network-disabled compilation;
  bound all writable build state on a verified 8 GiB filesystem within one deadline. Admit
  only confined bounded binary bytes, and keep tool provenance outside candidate mounts.
  Include collection status, position and incomplete records in locked peak-capacity
  reservations and final accounting. Extend the real Docker CI smoke with small-budget
  storage, network and output attacks. Hosted CI remains required before rollout
  ([ADR-0215](docs/adr/0215-contain-telemetry-experiments-and-collect-only-results-verified-under-their-authority.md)).

Reserve rounded history allocation before downloaded staging, authority expansion and retained/import
copies, including directories, parent growth and bindings. Validate bounded regular authority Git
objects and the complete path set before materializing. Keep interrupted owned bytes accounted until
locked cleanup, without evicting results. Preserve diagnostic reader uncertainty from launch through
namespace release and profile shutdown; retain scratch and writable evidence and prevent later
execution when any reader may remain live. Add actual-filesystem collection and every-reader
interruption regressions without changing persisted formats, caps, verdicts or release metadata.

Keep allocation fixtures in owned temporary scratch outside the source tree, including when
source is read-only. Preserve the shared authority-materialization interruption boundary after
the complete coexistence reservation, using the same bounded immutable Git-object admission.

Reuse the bounded immutable Git authority buffers within one collection operation after the full
coexistence reservation, preserving the materialization interruption entry point. Import captures
fresh confined authority bytes after verification, checks their complete digest/count/registry
identity, and retains those immutable buffers through the retention entry point. Unbound or
corrupted prepared evidence is refused; retained and imported output are still read back. No
preparation survives an operation. During each write-free locked allocation calculation, examine
each parent once and use its single filesystem allocation unit for unchanged rounding. All root
scans, simultaneous-copy reservations, terminal reserve and cleanup boundaries remain enforced.
These changes address measured redundant admission work before the unchanged one-second expiry
test's retention phase; hosted Python and committed whole-source verification remain required.

The guarded kernel experiment test now builds its disposable consumer from every crate file
and the complete protected performance instrument, including inventory-listed build inputs
wherever they live. Unrelated repository material no longer consumes its evaluator's existing
five-second Attempt wall twice through source and base preparation. A regression checks exact
crate, harness and staged-policy bytes and retains the evaluator's wall and read-source effect;
all original guarded-measure assertions and production timing, fencing and gate contracts stay
in force. This is fixture preparation repair, with no cohort, deployment or speedup claim.

Telemetry measurements now disable Docker daemon logging and writable shared memory and
reuse the build image's volume admission check before any candidate execution. Mandatory
Docker smoke coverage adds legitimate measurements, denied writes, output flooding,
aggregate and unlinked allocation, volume refusal and confirmed cleanup beside the existing
eight build/admission cases.

The telemetry workflow carries private, bounded scratch ownership through every execution
and final cleanup. Pending or uncertain launches and missing, corrupt or foreign evidence
retain the exact image, mount and control paths without unmounting or unlinking them. Clean
completion and a proved pre-launch refusal still clean up. Result JSON cannot authorize
cleanup, including after cancellation before publication.

Gate-owner test readiness markers publish atomically; production supervision and all
existing fixture assertions are unchanged. Calibration SHA acceptance is unchanged:
[GitHub documents case-insensitive string comparisons](https://docs.github.com/en/actions/reference/workflows-and-actions/expressions#operators).
The executable run-name test now models that rule without lowercasing the dispatch input.
These repairs make no performance, calibration readiness or rollout claim.

Telemetry experiments now report failed filesystem deletion as uncertain cleanup, retain recovery
paths and fence trusted hosted cleanup ownership before removing candidate scratch. Diagnostic
readers share the sample builder's disabled IPC/logging policy and pre-launch image-volume
admission. One entry-time deadline covers CLI build-record admission, bounded input hashing,
corpus copies, integrity checks, cleanup and terminal publication, with synchronous interruption
and the existing profile/reserve bounds. Add unprivileged cleanup and deadline regressions plus
mandatory hosted native-supervisor reader probes beside the existing Docker smoke cases.
Independent reviews, whole-source checks and live hosted validation remain separate obligations
([ADR-0222](docs/adr/0222-fence-filesystem-cleanup-and-bound-telemetry-admission-through-publication.md)).

Keep hosted telemetry scratch durably fenced throughout controller work, bound ownership
failure paths to the original deadline, and release machine locks across interrupted acquisition
handoffs. Retain decoder and renderer staging on uncertain diagnostic cleanup and refuse later
launches and bundle admission. Owner records use version 2 and refuse earlier state.

Settle fenced telemetry preparation refusals only with explicit evidence that no work began,
under the original deadline. Preserve typed launch ownership through shared supervisor pipe,
callback and removal exceptions so diagnostic readers, decoders and renderers retain writable
state and stop further launches when cleanup is uncertain. Keep owner version 2 and existing
Docker smoke assertions; live Docker and exact committed-source verification remain required.

PR validation now defaults to functional, e2e and CLI/TUI interaction tests, with performance checks
available through explicit class labels. A reviewed catalog partitions every Rust test and Python
check; stable validation gates require all selected work and report excluded classes as NOT RUN.
Local `make check` stays full. Release PR labels directly control validation without a metadata commit;
first tag creation captures the single exact merged release PR and freezes its provenance and plan
in SHA/version-bound annotated tags,
with unconfigured/manual tags defaulting full and packaged binary/archive/signature smoke always on.
Per-class JUnit and step reports distinguish execution time, summed test-seconds and runner cost,
and provide clearly labeled historical replay estimates. Separate Performance measurements follow
PR selection, report exemptions explicitly and remain asynchronous after release publication.
`make test-labels` previews idempotent label setup (explicit `APPLY=1`); release preparation checks the
profile label before mutations, and sealed AF gates keep Python evidence outside the source.
Fresh CI checkouts create the configured timing directory before recording; class runner costs and
shares count only class intervals, with base/container work reported separately.
Telemetry build/measurement smoke is selected with perf and required by both stable aggregations;
its cost stays separate from class runner shares. Native gates retain their ownership wrapper and
mandatory owner preflight. Advisory telemetry producers keep their existing scheduling and safety.

Measure the telemetry cleanup regression at the unused-work settlement boundary, including
deadline refusal and exceptional return, with the existing one-second bound. Prove boundary
entry and retain real deadline interruption, persisted fencing and cleanup refusal checks.
Delayed-preparation regressions reproduce the former total-setup false failure while checking
stalled and expired settlement independently. Production behavior and budgets are unchanged.

- Fix the CLI test fixture on hosts where the temporary directory and Cargo output use
  different filesystems; verify both shared hard links and the child-copy fallback.

- Provision bounded telemetry scratch of 16/20/24 GiB for PR, nightly/manual and release
  profiles, retaining AF's 10 GiB admission floor and the existing workload allowances plus
  filesystem headroom. Use deterministic serial corpus preparation under `--ipc none`.
  Add hosted regression coverage with actual release AF for admission and all three
  telemetry experiments; full hosted rollout and calibration remain separate obligations.
- Select the explicit first-run help oracle from `0.13.0-rc.1` (heading introduced by
  committed change `5ea4aedf`, contained in rc.1, rc.2 and stable), retaining the older
  `0.12.0-rc.3` surface and usage, required-command, version and exit assertions. This
  changes authority for a future cohort; frozen cohorts and historical evidence are unchanged.

GNU CPU diagnostics retain line-table debug information and frame pointers within the existing
build cap. Exact executables use bounded content-addressed XZ evidence; profiles bind each
retained archive's compressed hash/size to its capture and admission checks its decompressed
binary identity. Shared binaries pay once. Both perf capture paths avoid automatic build-ID
cache hard links while preserving IDs and the existing cleanup refusal rules. The ADR and
attributed prior executed-build report are retained for independent review. Actual perf
capture/render qualification remains coordinator-owned; no new speed claim is made.

Authority compatibility: profiles now write and read only `af.perf-profiles/6`, with required
nullable `symbols.archive`; versions 1–5 are refused. Other persisted contracts, ordinary
verdict/release recipes and all existing hard limits are unchanged.

- Rewrite the README for people and agents: what `af` does and why on the first screen, the same
  tested Quickstart, a Boundaries section (your checkout, publishing, credentials, environment,
  `trusted_local`) and a For agents section (planning, JSON schemas, exit codes, `next_action`,
  logins, one light review).

- Declare `quick_20261028_hosted_v7` from the actual accepted producer with six exact observed
  CPU/image groups, a fresh history anchor and the seven-day UTC schedule starting 2026-10-28.
  Preserve the invalid v6 cohort and every original; retain all statistical requirements and
  the separate parameter-sealing review before trials. Document Claw scheduling and reporting;
  no deployment, measurement success, readiness or enforcement is claimed
  ([ADR-0225](../docs/adr/0225-declare-the-replacement-hosted-cohort-from-the-accepted-producer.md)).

Give the guarded experiment's successful comparison a disposable 7,500 ms baseline sleep,
then restore a separate 1,500 ms consumer revision for refusal scenarios. A fast constructed
regression checks the observed loaded medians against the actual staged elapsed-time
objective and confirms three validations fit the existing sample timeout. The staged policy,
real builds, repetitions, budgets, guard, golden oracle and tampered assertions remain
unchanged. This repairs test reliability and makes no product speed or deployment claim.

Split the public v3 receipts into separate missing-inputs (0 ms), improvement (7,500 ms)
and refusal (1,500 ms) documents, preserving all eleven Task receipts and validating each
against the unchanged schema and reader. Phase-specific filenames prevent overwrites within
one run. A fast regression checks the exact partition and rejects missing, extra or reordered
Tasks, so one document no longer mislabels evidence from different source revisions.

Provider probes now distinguish a host permission denial from an incompatible CLI. Status and
detect report `probe_denied` with exit 8 and permission guidance; doctor shows agent sandbox
context, and `af help agents` explains what to tell a user running inside an agent.

Agent help now offers a repository pointer, explicit preview and installation of two agent
skills, and a map from launcher scripts to af commands. Provider detection and review timeout
help now state their actual effects and scope. The installer uses its declared temporary directory
for scratch files.

Classified first-run CLI refusals in `af/error@2` with stable causes, structured details and
copyable next commands. `af help errors` explains the causes. Review selector and Provider
suggestions now spell every flag and require unambiguous local authority and enabled Provider
registration; generated agent guidance follows the returned command.

Add a read-only fast/full release validation proof workflow using the existing Linux and
macOS release gates, with explicit dispatch or narrowly filtered PR label opt-in. Retain an
exact SHA/version/catalog plan, local production-resolver binding simulations and existing
selected-class timing artifacts. Fast reports perf NOT RUN; no release is published and
production profile defaults and `.af/` remain unchanged.

- Add an independent Claw VM performance backend beside GitHub Actions, using the existing
  contained builders and laboratory. Retain durable local requests, exact source objects,
  reports and local calibration originals; extend the common machine lock with crash fences.
  Include bounded operator/systemd examples and explicit advisory provenance. Deployment,
  real VM measurements and calibration qualification remain operator work
  ([ADR-0240](../docs/adr/0240-execute-performance-experiments-independently-on-a-locked-vm.md)).
- Preserve checked lease forwarding in the isolated runner CLI regression. Settle only the
  telemetry build smoke's own observed fence after reaping its CLI and proving Docker and
  exact scratch cleanup under the common flock; retain uncertain or foreign state. Hostile
  builds must reach their intended compilation or admission rejection before a case passes.

- Repair diagnostic build-container ownership uncertainty for owning and borrowed machine leases;
  stop further launches and retain named recovery evidence independently of diagnostic scratch.
  Freeze a validated image-local Zig/cargo-zigbuild directory in executor configuration v2 and
  pass it to shipping parent/diagnostic builders with unchanged version pins. Drain admitted
  originals before polling a bounded full queue. Recheck frozen calibration member days after
  capacity/source preparation and retain missed originals as explicit non-executed `expired`
  state/result v2 outcomes, off schedule in readiness with unchanged denominators. Obsolete
  configuration/state/result v1 shapes refuse; no migration or fallback is provided.

Selected native execution explicitly builds the entire plan's variants before its first
successful build receipt. Independent hosted class runs build only their own variants, so a
full plan no longer causes functional, e2e or uix jobs to compile perf-only features. Hosted
perf still completes both feature builds before its build receipt. Full-plan receipts,
inventory audits, required-build failure handling, process supervision and deadlines remain
unchanged. Focused fixtures cover full native execution, every hosted class and failed builds.
Hosted timing reports recognize only the four canonical outer class labels, preserving nested
`class-build` evidence without treating it as a fifth class or counting build time twice.
CLI report/aggregation fixtures cover zero durations, unknown missing outer timings, exact
selected receipts and refusal of missing, failed, duplicate or invalid outer timing evidence.

Measure telemetry ownership-fence and final-settlement stalls from their selected I/O
boundaries, preserving real 80 ms interruption, one-second assertions and retained recovery
checks. Independent read/write cases and delayed preparation/deletion regressions prevent
setup load and earlier failures from hiding the target. Production enforcement entry/order
guards and three bypass mutation controls prevent injected timers from masking missing
production enforcement. Uniform bootstrap observations now
use their mathematically identical median directly; general inputs keep all 10,000 seeded
resamples, with exact serialized-equivalence and RNG-draw regressions. Bounded local timings
show reduced uniform computation, without claiming a hosted or whole-suite speedup.

Selected native validation now records successful workspace and selected perf feature compilation
before running class suites, so the existing warm-check test allowance starts at a real build
boundary. Inventory JSON and compiler diagnostics are preserved; failed default or feature builds
stop before tests and cannot claim successful class completion. Focused native and hosted runner
regressions cover phase order and build failures without changing deadlines or coverage.

Telemetry experiments now refuse negative, nonfinite or unrepresentable physical measurements
before summarization, including individual samples hidden by a valid median. Result v2 retains
a bounded sanitized original numeric token, precise field path and source identities with a
side/round/experiment diagnostic, then publishes a typed partial or failed result using the
existing cleanup and verification boundaries. Signed derived differences remain valid. Offline
verification replays retained refusals; upload and collection still require verified bundles.
Older result shapes fail closed without fallback. Stand-in regressions cover admission,
finalization, tampering and incomplete-result retention; the original hosted failure's field
remains unknown.
Refused paths retain complete numeric property names such as `machine.load1` and resolve only
canonical bounded paths through the exact schema. Original nonzero tokens cannot underflow
silently to zero, including negative raw latencies and signed derived figures; signed zero
remains valid. Regressions cover mixed/all-refused load results, original-byte drain/read
underflow, masked samples, long exponents, schema parity and offline/upload tampering.
Online numeric projection now respects the verifier's declared array bounds. Oversized arrays
remain whole for schema admission and produce ordinary document refusals, preventing retained
out-of-bound evidence from breaking offline verification or upload. Controller regressions cover
oversized fixture/measurement arrays and nested intervals, mixed/all-refused results, and invalid
values at the last legal index.

`af onboard --tasks` now previews and adds pinned, model-driven Task authority. In a
new repository, `--apply` installs review and Task policy together. In a repository
already onboarded for review, it adds absent Task files and appends
`[task.defaults]` without changing existing review policy bytes. The command refuses
existing Task targets or a `[task]` table, and the missing-catalog error points to
onboarding.

Every GitHub pull request now defaults to functional, e2e and uix validation, including AF gate
and release PRs. `make release` and `scripts/release.sh` default to fast; explicit class labels
and `release:full` retain their precedence. An unlabeled matching merged release PR keeps its
fast selection in the immutable release tag binding. Local `make check`, ordinary main and
unbound releases remain full. Version 2 plan, receipt and release-binding schemas record the
new release PR context; earlier versions fail closed. Base gates and packaged-release smoke
remain mandatory, and excluded perf work is reported as NOT RUN or exempt.

- Kernel implementer Workers now run only filtered tests of changed code through the `ci`
  nextest profile. A bare nextest run uses four test threads and protects the same timing
  sensitive tests as the gate; the Task gate runs the fast profile (ADR-0251).

The guarded kernel experiment's perf test refuses every tampered harness as a baseline with
no build. Its judged comparison plus tampered-candidate refusals after a measured baseline are
now an ignored manual measurement. Run `make perf-kernel-measure` before a
pull request that changes the protected harness, experiment runtime or kernel receipts. The
measurement assertions and repetitions are unchanged.

Review ledger and finding inspection now have versioned JSON output; review report accepts
`--json`. Onboarding and review planning keep topology behind `--long`, and the generated
authority guide starts with a token-free quickstart. Reviewer prompts omit Git build options
while the canonical Change Set retains them. Afactory Task defaults supply common limits and
an implementation pipeline for short Task files. Reader guides now use plain terms and
the documentation index is organized by what the reader wants to do.

Performance Lab: a sample, diagnostic or telemetry container's removal is now confirmed only by
the typed outcome `supervise.remove_container` returns (`supervise.Removal`, removed and
confirmed absent, apart from its human detail), never by that detail's wording. A failed
launch whose removal raised an exception worded like `container was not removed` was certain,
and diagnostics removed the namespace a live process could reach; now it stays uncertain and
the namespace is kept (issue #388). A removal whose confirmation ends after its allowance,
however long its `docker` client took to start, is reported unconfirmed (issue #403, item 4).
Every deadline, the removal allowance and the existing messages are unchanged. The telemetry
cleanup docs now state what a failed ownership write keeps. A failure before `state.json` is
replaced keeps the earlier fenced record. A directory sync failing after the replacement leaves
the new record, which was already proved, and the next controller and the workflow's cleanup
are admitted. Regression tests pin both boundaries.

The repository's local Task gate now runs the reviewed fast validation profile (functional,
e2e and uix), records its selection plan in the private gate run directory, and records the
shared `test-build` step before class tests. Bare
`scripts/verify.sh`, `make check`, main validation and unbound releases continue to run the
full check; pull requests default to the fast selection (ADR-0239).

- Bare `af` opens its browser before any Task or Campaign Store is read: the Tasks, Campaigns and
  Workers panes read their Stores on a thread behind a spinner on their folder, Store by Store,
  so a machine whose registry names dozens of Stores no longer sits on the splash for as long as
  every event log takes to replay (40 s measured; issue #402,
  [ADR-0240](docs/adr/0240-open-the-browser-before-any-store-is-read.md)).
- The user scope's walk of the state root for every repository's Store is that read's too, and a
  Store registered or `:state`-added while a Task or Campaign is opened never shows the opened
  entry as gone: the listing stands until the read answers for its Store.

- The repository's catalog now pins its default Task pipeline, `default/implementation` and
  `default/verification`: one implementing iteration (`claude-opus-5-5`, high), two required
  reviewers (bugs on `gpt-5.6-terra`, correctness on `gpt-6-sol`, both high), one advisory
  reviewer for gate time and quality in the `uix` slot (`gpt-6-astra`, medium) and an evaluator
  (`gpt-6-astra`, high), so any checkout plans it; `docs/tasks.md` ("The default pipeline") says
  how to run it and bind its Providers
  ([ADR-0253](docs/adr/0253-the-default-task-pipeline-lives-in-the-catalog.md)).

Task plans and status now show the last comparable recorded Gate duration when one exists. Status
puts reserved, charged and remaining tokens together and marks unknown usage separately. Task
wait can ring a terminal bell or request an OS notification, while notification failures leave
the wait result intact. Pull request bodies open their Task report with an outcome, checks,
findings, tokens and active time receipt.

- An implementer stopped by its Attempt wall keeps its edits: the kernel seals the tree it left as
  a partial candidate (`af/TaskPartialCandidate@1`), never accepted, verified or delivered on its
  own, and records the end as `af/TaskAttemptWallEnd@1` with the wall and the time the Attempt
  took. The Task ends `exhausted/attempt_wall` (exit 4), not `malformed_reply`; `af task show`,
  its `--json` (`attempt_wall_ends`), `af task report` and the run's stderr say `implementer
  reached its Attempt wall of 30 min after 30 min`, and the next command, `af task run NEW_TASK_ID
  --from TASK`, starts a new Task from those edits. The Attempt is charged and counted as every
  failed Attempt is and spends no recovery allowance. `af task plan` prints each Worker slot's
  Attempt wall beside its model (`slots` under `--json`). Identity probes that proved nothing
  after their retries now read `provider_failed/provider_environment` with `af provider status`
  next, and an account that answered as another reads `identity_changed`. The Task state is
  `task-state-v2`, so the documents that print it are `af/task-inspection@14`, `af/task-list@4`,
  `af/task-list-entry@4`, `af/task-checks@3`, `af/task-collected-inspection@3`,
  `af/task-detached@3`, `af/task-findings@2`, `af/task-report@3`, `af/task-status@2` and
  `af/task-cancelled@2`
  ([ADR-0257](../docs/adr/0257-seal-the-implementers-tree-when-its-attempt-wall-ends-it.md)).
- A wall end survives its writer: the Attempt's reported usage is retained before the wall end is
  written, so a CAS failure then loses no counter, and the wall end's ID is kept in the Store
  before the rest of the Attempt is published, so a run interrupted after it is resumed with
  that Attempt settled `failed` at its wall, its partial tree kept for `--from` and no recovery
  allowance spent; `af task gc --apply` run before that resume keeps the wall end and the partial
  tree it names. `af task report` counts the Attempt under the new failure class
  `attempt_wall`, never `provider_failure`, and its row ends with `next: af task run NEW_TASK_ID
  --from TASK`. The plan preview lists every slot that runs with its Attempt wall, the ninth
  included, the walls beside each Worker in `--tree`, and an optimization experiment's baseline
  and candidate arms with the wall their Worker packages declare (`attempt_wall_ms` under
  `--json`) ([ADR-0257](../docs/adr/0257-seal-the-implementers-tree-when-its-attempt-wall-ends-it.md)).

- A check the kernel stops at its wall now says so everywhere: its check receipt,
  `af/TaskCheckReceipt@2`, records `stopped` with the cause `wall`, the wall and how long it ran;
  the Task ends `check_failed`, never `preflight_failed`; and `af task show`, `af task show
  --checks` (`af/task-checks@3`), `af task report` and the run's stderr say `check NAME stopped
  at its 90 min wall after 88 min` and what to do next. Only a check that did not start says
  `never started`. A Task file may state `acceptance`, typed items each judged by its ID: they
  are captured as `af/TaskAcceptance@1`, carried in the receipt and handed to the evaluator on
  the Pipeline's optional `acceptance` input, and a pass that leaves an item unjudged does not
  verify. `af/TaskCheckReceipt@1` is refused by name: rename it to `@2` in every package and
  re-pin with `af catalog digest`
  ([ADR-0255](docs/adr/0255-say-a-check-stopped-at-its-wall-and-carry-typed-acceptance-in-the-check-receipt.md)).
- Structured acceptance is refused unless an evaluator is held to it: a Pipeline that declares
  the `acceptance` port but hands it to no `verify` node is refused when the plan is compiled, a
  Task of a kind whose domain does not judge items by ID (a review, document, report or
  optimization Task) is refused at plan time, and a passing evaluation over a receipt with items is refused
  unless its evaluator received that record on its own `acceptance` input. Both plan-time
  refusals name the Task file and, under `--json`, are the typed `task_file_invalid` diagnosis
  of its `acceptance` field (`file`, `field`, the item IDs as `value`, and `next_action` the
  `af task plan --file` that plans it again), as `limits.wall_ms` is refused. The performance
  laboratory gives each side of a pair across ADR-0255 the check receipt its own source writes,
  read from that side's source, so `cli_task_start` and `cli_task_run_check` measure both sides
  ([ADR-0255](docs/adr/0255-say-a-check-stopped-at-its-wall-and-carry-typed-acceptance-in-the-check-receipt.md)).

- Test children no longer die of a sibling's stale kill under load (issue #331 item 7): no test
  guard or fixture signals a process or group it does not hold as its own unreaped child any
  more. Inspecting an ID and then signalling it is a race no start time closes (the process can
  be reaped and its ID reused in between), and on a shared gate host the ID space wraps within
  minutes while nextest makes every test a group leader, so such a kill could end a whole sibling
  test with its `af` and `git` children. A test ends what it holds; the fixture Workers, the
  parked `git` and the held Codex stand-in end their own child and themselves once the `af` that
  started them is gone; a laboratory fixture's escaped child ends when its test releases it
  (`tests.support.release_recorded`); the docker stand-in's init ends its container's group, not
  `docker rm`, and a group that ended before its signal is still reaped and reported ended; the
  laboratory's fake supervisor forwards a cancellation only while its child is unreaped (it reaps
  with SIGTERM blocked and forgets the child first); and the shared `Leftovers` guard only waits
  for and reports what a test recorded.
  The telemetry tail's real-time test joins the exclusive tests of `.config/nextest.toml`; no
  wall, retry bound, assertion or fixture budget changed. `make check` keeps running the stress
  proof's own tests (`scripts/test-stress-proof.py`) in its preflight, besides their e2e class.
- `make stress-proof` (`scripts/stress-proof.py`) is the repeatable concurrent-load proof of the
  recurring flakes (issue #331 item 8): it runs the named tests 20 times (`STRESS_RUNS`) through
  the gate's profile beside CPU-bound and process-spawning load workers it starts and kills by
  pid on every exit path, and prints each test's passes, load range and wall time
  (CONTRIBUTING.md).
- The stress proof counts a skipped case and a run nextest ended nonzero as not passed, and a
  load worker that ends on its own, printed with its status and stderr, ends the proof unproven;
  a spawn worker waits out a host's refusal to spawn instead of ending.
- The stress proof of issue #331 item 8, `scripts/stress-proof.py --runs 20 --test-threads 7` on
  a 14-CPU macOS gate host shared with other gates, 14 CPU and 2 spawn load workers beside it,
  run on the rebuilt #331 tree before its last close-out round (that round changed none of
  these tests): every test passed every run, over 42.4 min at a 1-minute load of 27.7 to 191.1.

  | Test | Passes | Load (1-min avg) | Wall s min/median/max |
  | --- | --- | --- | --- |
  | `task_starters::heavy_starter_repair_uses_current_evidence` | 20/20 | 27.7-178.9 | 30.2/39.1/91.3 |
  | `task_repair::interrupted_fix_verification_resumes_same_continuation_and_charges_the_lost_attempt` | 20/20 | 39.1-191.1 | 73.6/77.6/85.9 |
  | `campaign_loop::trusted_reuse_keeps_evidence_satisfaction_current_after_head_change` | 20/20 | 39.1-191.1 | 5.5/8.0/12.2 |
  | `campaign_loop::waiver_remains_current_when_the_subject_advances` | 20/20 | 39.1-191.1 | 5.6/7.8/12.9 |
  | `telemetry_runs::telemetry_tail_follows_a_live_run_within_the_flush_latency` | 20/20 | 39.1-191.1 | 3.9/4.5/6.8 |
  | `task_file::captured_task_kind_packages_keep_business_names_and_domain_acceptance` | 20/20 | 39.1-191.1 | 9.2/12.3/20.9 |
  | `review_plan_refusals::first_run_refusals_name_the_fix` | 20/20 | 39.1-191.1 | 2.4/2.5/3.7 |

- An interrupted command under `--json` prints `af/error@2` (version 1 is no longer printed):
  `cause: interrupted`, exit 130 or 143, `details` with the `signal` and the `task`, and
  `next_action` the command that continues it, `af task run TASK_ID` with the selectors given,
  so a script no longer parses the sentence
  ([ADR-0256](../docs/adr/0256-carry-the-recovery-of-an-interrupted-command-as-a-typed-field.md)).
  Every `af/error@2` document's `next_action` is null where no pasted line can carry it, a
  selector with a tab or a newline, or a line past 4096 characters, so each validates against
  `schemas/error-v2.json`; a `recovery_exhausted` document, whose fix the schema requires, then
  carries `af task start --file TASK_FILE` without the selectors, which its sentence completes.
- On a terminal the `next:` lines of `af task show`, `af task run` and `af task run --detach`,
  the run log's last line, and the log a detached run that ended at once replays, are held to
  its width; without one they stay whole for the script that reads them. In those lines, and in
  `af task list`, `af review plan` and `af doctor`, no line is wider than the terminal: an
  argument wider than a line, a long `--state` path or the program's own path, is cut into
  quoted pieces a shell joins, a label too wide for the command beside it (`Task ID: STATE;
  next:`) is wrapped first, and each runs as printed.
- `af doctor` offers a fix only where running it can clear its check: no `af self update --check`
  for an `AF_RELEASE_SOURCE` that is no directory, no `af onboard --repo` preview (the hint gives
  the preview and the `--apply`, the sentence's `;` outside the path), and no `af provider detect
  --apply` unless a CLI on PATH reports an unregistered login of the kind needed logged in (a
  marker alone, a logged-out context or an empty `~/.claude` registers nothing; the hint gives
  the setup to run at a private terminal). A project whose Worker needs a kind no login is found
  for names that kind (`no codex login was found to register`) and never denies a login of
  another kind that `af provider detect --apply` would register. With the default link absent, the PATH fix
  installs first, also when its directory is already on PATH, and an install with no `af` on
  PATH runs this binary by its path; a long PATH line, the elvish one included, is cut where its
  shell joins it again. A broken `.af/` is named where `af onboard` stops, by taking its steps in
  its order: a Worker package's pin before its typed `reviewer.toml`, a typed error with its file
  and line, a changed package with the `--refresh-lock` that re-pins it, a Worker package too
  large or unreadable named at that package rather than at the pipeline, and only paths below
  `.af/`. An install fix that runs this binary by a long path, alone or chained by `&&` to the
  PATH line, is broken where its shell joins it, its path in fish's quoting under fish, and
  pastes and runs as printed at 80 and 100 columns; its quoting is read as that of the shell it
  is printed for, so a path holding a backslash is never cut inside fish's `\\` escape.

- A Worker is told to read only rules and context its own tree holds. The "Read first" list names
  the Snapshot the Worker reads, and lists that tree's `.af/rules.md` and context files by digest,
  recorded as `af/TaskReadFirst@2` (`@1` is neither written nor read). A continued Task (`af task
  run NEW --from TASK`) lists its candidate's rules. Its plan prints `read first: from Snapshot
  S, …` on stderr, and a `rules:` line with both digests when they differ from what TASK read.
  Continuing a Task that an earlier release planned is refused, with the command that plans it
  again
  ([ADR-0254](../docs/adr/0254-name-the-tree-of-a-workers-rules-and-deliver-the-diff-subject-as-a-typed-input.md)).
- The Diff Subject is a typed input. A judging Worker declares the optional `diff_subject` port,
  and the kernel fills it with an `af/DiffSubject@1` whose payload is the `af/diff-subject@1`
  document. Its absence where a base exists, or any other value, fails before dispatch. No
  Pipeline may bind it. `../diff-subject.json` is no longer written; `../base` stays.
  `kernel/bugs` 1.6.0, `kernel/correctness` 1.4.0, `kernel/evaluator` 1.3.0, `kernel/ux` 1.2.0
  and `kernel/uix` 1.6.0 read the port and are re-pinned.
- Judging Attempts still materialize their tree and base. Cloning a warm template with the fresh
  stamps (#266) and integrity check a safe clone needs measured slower than materializing on
  this repository. `attach_base_template` now stamps the cloned base with the current time, and
  `cargo run -p review-pipeline --example judge-materialization` repeats the measurement.
- A Worker port named `diff_subject` of any type but `af/DiffSubject@1` is refused when the plan
  is compiled, bound or not, instead of planning and then failing before its Worker starts
  ([ADR-0254](../docs/adr/0254-name-the-tree-of-a-workers-rules-and-deliver-the-diff-subject-as-a-typed-input.md)).

- Review-Campaign reviewers now reply under a native schema, as typed Task Workers already did:
  Claude Code receives the Reviewer Result schema as `--json-schema`, Codex its strict projection
  as `--output-schema`, so the CLI refuses a structurally wrong reply inside the call instead of
  the kernel failing a paid Attempt on it. The flat result contract and the kernel's parsing and
  admission are unchanged. A reviewer whose CLI ends without a constrained reply now fails as
  `provider_failure`, charged the usage that call reported, rather than `invalid_output_contract`
  ([ADR-0246](docs/adr/0246-carry-the-reviewer-result-schema-natively-on-the-campaign-path.md)).
- `af review render` prints the reply schema a model Worker's dispatch passes on its own `reply`
  header line; `--json` now prints `af/review-render@2` (`schemas/review-render-v2.json`) with a
  `reply_schema` field, `null` for a command Worker.

- A Task-file refusal that ends naming the command to run next (`acceptance` on a review,
  document, report or optimization Task, or a Pipeline without the `acceptance` input, and
  `limits.wall_ms=0`) no longer prints that command inside one over-wide line on a terminal: the
  sentence is wrapped to the terminal and ends `then run this command again:`, and the command
  follows on a `next:` line of its own, continued between its arguments, so it runs as pasted.
  Piped stderr and the `--json` document are unchanged. The performance laboratory and its tests
  run again on Python 3.9 (macOS's `/usr/bin/python3`), as ADR-0162 requires: the container
  init regression no longer needs `os.waitid`, and the supervisor's and telemetry run's added
  error notes no longer need `BaseException.add_note`.

- `af help --json` prints a machine-readable catalog of every command, and `af help COMMAND
  --json` (`af help task run --json`) of one command and those below it: one
  `af/command-catalog@1` document (`schemas/command-catalog-v1.json`) generated from the command
  definitions the binary parses, with each command's usage, subcommands and arguments, and each
  runnable command's effects: whether it may charge tokens, the state it may write (`store`,
  `files`, `machine`, `remote`) and what it needs from a person (`login`, `approval`,
  `terminal`), each with the flag that turns it on. A command without an effects entry fails the
  build's tests ([ADR-0247](docs/adr/0247-generate-a-machine-readable-command-catalog.md)).
- `af schema show ID` prints the JSON Schema of any document `af help json` lists, as `schemas/`
  holds it (`af schema show af/task-status@2`); `af schema show` lists the IDs.

- `af task findings --json` prints `af/task-findings@2` and `af review report --json` prints
  `af/review-report@5`: each finding carries an `agent_prompt` (its location on the reviewed
  Snapshot, the evidence, the requested change and how verification will judge the fix, and all
  of it as one prompt), and each round says what it covered per reviewer (`reviewed`, or
  `not_run` with why) and per path (`reviewed`, `partially_reviewed`, `not_reviewed`,
  `outside_round`). A reviewer that did not run now reads `not reviewed`, never `no findings`.
  "Verified fixed" appears only with the verification record and Snapshot that prove it.
  `--format sarif` on both commands prints the findings as one SARIF 2.1.0 log for
  code-scanning tools
  ([ADR-0248](docs/adr/0248-hand-review-findings-to-the-agent-that-will-fix-them.md)).

- An auth directory below `HOME` reads `~/…` in the doctor, onboarding and `af provider status`
  lists of directories found but not registered also when `HOME` is reached through a symbolic
  link (macOS's `/var`), as it does on Linux. The doctor tests that prove the cut forms of a
  PATH line now use a directory long enough to be cut whatever the temporary root is, so they
  hold on Linux CI's short `/tmp` as on macOS, and the test of a long install path gives `af
  doctor` a PATH it controls, so it proves both forms of the binary's fix (the `af` on PATH, and
  this binary by its path when none is) whatever the host's PATH holds. In `af doctor`'s text
  form a chained fix (`af onboard … --refresh-lock --af VERSION && af self install VERSION`)
  keeps its `&&` or `||` at the end of the first command's line; before, an operator that did
  not fit there started the next line, which a shell rejects (#331).

- `af task list --attention` groups the Tasks of a Store by what they wait for: approval, a failed
  gate, findings to answer, verified and ready to deliver, and stopped (a Provider, an interrupt,
  a limit or the wall clock ended it). Each Task in those groups is printed with its one next
  command; running Tasks are named on one line and the Tasks that need nothing are counted.
  `--json` prints `af/task-attention@1` (`schemas/task-attention-v1.json`) with all seven groups,
  `needs_you` on each. The groups are read from each Task's state alone and never recorded; `af
  help task-states` and `docs/tasks.md` list them. The browser's Tasks folder opens on the same
  groups under `NEEDS YOU`, with each Task's next command.

- `af task events TASK_ID` follows a Task as JSON lines: one `af/task-event@1` document
  (`schemas/task-event-v1.json`) per event of the Task's log, numbered with the Store's own
  gap-free `sequence`, naming what changed, the node and Attempt and a settled Attempt's result
  and exact charge. Once the Task settles it prints exactly one terminal record with the Task's
  `state` (outcome and `next_action`) and exits with the Task's exit code, as `af task wait`
  does. `--after N` prints only the events after sequence N, so a follower that reconnects gets
  the rest; `--timeout S` stops with 124 and names the `--after` that continues. The command
  takes no `--json`, every other command's `--json` stays one document, and its refusals are
  one `af/error@2` line
  ([ADR-0250](docs/adr/0250-follow-a-task-as-a-stream-of-its-store-events.md)).

- The browser's Providers pane always shows every login's quota windows: discovery hands the rows
  over, then the usage probe `af provider status --usage` runs follows on its own, so `R` no longer
  stands for a separate probe. Each window is a bar of twenty cells drawn in the brand's colour
  for how much is used (green under half, blue from half, pink from four fifths) on a grey track
  with a hairline between two bars, with the percentage used and when the window resets; the
  `models` section stands one blank row under them
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- The Claude usage probe reads the five-hour session window from the `/usage` screen as well as
  the weekly ones: `af provider status --usage` and the browser list `Claude session 5h` first
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- The Providers pane keeps the model catalogs off screen until asked for: its last row says
  `<m> to show models`, and `m` shows every listed Provider's `models` section (one row per exact
  ID) until `m` hides them again
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- With Caps Lock on the browser still answers: an upper-case letter with no binding of its own
  (`Q`, `J`, `K`, ...) is read as its lower-case key; `G`, `N`, `R` and `Z` keep their own, and so
  does `D` in the Tasks pane, where it prefills `task deliver`; to every other pane `D` is `d`, so
  `D` on a Provider removes it as `d` does. The key completing a sequence folds the same way:
  `zO` opens a fold and `gF` opens the file
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- `af provider status` and the Providers pane leave out a CLI default context whose login a
  registered Provider of its kind already holds (the Claude CLI's `~/.claude` reading the same
  Keychain login as a registered directory), as they leave out a logged-out one; the row is not
  named as a logged-in sibling either, and the names-only scan still names the directory
  ([ADR-0260](docs/adr/0260-leave-out-a-default-context-that-holds-a-registered-login.md)).
- The Workers folder lists its Workers from the start in a project scope, read on its thread
  after the first frame like the other folders; it no longer waits for an open
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- `Enter` on a Worker or a Pipeline listed in the main pane of its folder opens it, as the bar
  does; the folders' legends say so
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- The Pipelines pane never prints a declaration's TOML: a review Pipeline under
  `.af/pipelines/` is drawn from its committed declaration (Subject, convergence, budgets,
  checks, one row per node with its package or runner, gate and Demands, and the `af review
  plan` command), and a package the kernel has not planned yet, or refuses to plan, is drawn the
  same way (one row per node with its slot's Worker and Attempt bounds, a `call` expanded into
  the pinned callee with the call's bindings applied, the contract, then the refusal). The
  status line names the highlighted row's Worker
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- The project scope is the Project's view, not the directory's: the bar's root and the panes'
  titles carry the `[project] name` the repository's committed `.af/af.toml` declares (read
  again on `R` at the root), and `tasks/` lists, after this checkout's own Store, the default
  Store of every other worktree of the Project that holds
  Tasks (its registered Workspaces by label, then the worktrees git lists by name), each a bar
  group of its own; a registry Store a Workspace uses is listed once, with the Workspaces beside
  it. A Worker's STATE counts the Attempts of every checkout's Store. The checkouts are
  discovered on the read's thread, never at startup
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- `f` in the Tasks pane lists the running Tasks only: those of every Store in one list, the one
  started last first, each with its progress, how long it has run, its charge so far and where
  it runs; the Stores that cannot be read follow, so an empty list never hides one. `f` again
  lists every Task grouped by state. `Enter` on a Task row of the Tasks folder opens it, as the
  bar does ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).
- A duration of a day or more in the Tasks pane prints as `6d 02h`, where it printed hours
  alone (`142h 22m`)
  ([ADR-0261](docs/adr/0261-shape-the-browser-around-what-a-person-looks-for.md)).

Bare `af` now has a pending 200 ms first-browser-frame performance target in the continuous
laboratory. A 100x30 pseudo-terminal case measures an empty private registry and 20 privately
registered copies of the 10,000-event Task seed, recording launch-to-browser (ending when the
status line reaches the terminal) and launch-to-first-output intervals for each sample. Its
driver ends the browser's whole session on success, failure and cancellation, finds a process
that left the session by the run's token in its environment (one that replaced its environment
before `exec` is beyond it, as beyond any process-group sample), and refuses a sample whose
browser left a process running or whose cleanup it cannot confirm (on Linux a process that has
exited and awaits its parent's reap runs nothing and is skipped); the shard and a diagnostic
child run keep that sample's scratch for recovery, as they do when their supervisor had to end
the driver. The case was added for the
splash delay diagnosed
in [issue #402](https://github.com/PakhomovAlexander/afactory/issues/402) and measures whatever
binary it is given, the repaired browser included; it does not activate a shipping budget
([ADR-0263](docs/adr/0263-bound-bare-afs-first-browser-frame.md)).

- A Task's gate evidence comes from its check report
  ([ADR-0258](docs/adr/0258-task-gate-evidence-comes-from-the-check-report.md), #346). A check
  writes one `tests` record per test run, and af folds them into one, so a gate that runs one
  nextest selection per test class no longer has its `af/TaskCheckReport@1` refused (`line 26 is
  a second tests record`). The gate's failed and flaky tests and the step that stopped a check
  come from its report when the check writes one, and from the text scan of its output only for
  a check without one (absent or refused): the failing fixtures a preflight prints are no longer
  reported as the Task's failing or flaky tests, a passed gate names only its real flaky tests,
  and `af task show --checks` ends each check line that prints this evidence with
  `evidence: report` or `evidence: output`.

- The agent pointer `af setup agents` installs in `AGENTS.md` and both skills is now four rules:
  run `af help agents` first, add `--json`, run `state.next_action`, and never add `--login`
  in an agent session. `af help agents` starts the loop at step 1 with no readiness check, and
  a command it describes needs no `effects` lookup first
  ([ADR-0259](docs/adr/0259-point-agents-at-the-loop-in-four-rules-and-own-skills-by-their-bytes.md)).
- The generated `SKILL.md` files open with YAML frontmatter, so Codex and Claude Code load
  them. `af setup agents --write` replaces only a skill whose bytes are one af wrote, the
  previous version included; any other file, one under a recomputed digest line included, is
  refused as foreign.
- With no Provider of a reviewer's kind registered, the `review_binding_missing` refusal of
  `af review plan` and `af review run` names `af provider detect` as the next command and says
  which kind each reviewer needs; with a choice, it lists `NODE: ID, ID` in words, never as a
  debug map. `af review plan` also prints the plan it computed: its reviewers and their models,
  gates, convergence and budgets before the refusal, and the whole document in
  `details.plan` under `--json`.
- `af provider detect` no longer says every authenticated login is registered when the only auth
  directory it found is logged out: it says no authenticated login was found and points to the
  private login step.
- `af help agents --json`, and `af help TOPIC --json` for every page `af help` prints, now prints
  the page as one `af/help-topic@1` document (`schemas/help-topic-v1.json`): its name, description
  and text; `af help errors CAUSE --json` too. Words that are a command still print the command
  catalog, and words that name neither still exit 2. `af help errors CAUSE` with a cause af does
  not know now exits 2 (usage), as an unknown topic does, in both forms.
- On the default branch with an uncommitted change and reviewers that still need a Provider,
  `af review plan --json` no longer says the default branch cannot be determined: its refusal's
  `next_action` is the command with the selectors af would choose, and the message names each
  reviewer that still needs a Provider. Running that command reaches the binding refusal, which
  names `af provider detect` or the choice.
- `af review plan --uncommitted --policy-rev REV` without `--base` is refused like `af review run`:
  `review_selectors_missing`, with the command that adds `--base REV`, instead of an internal
  capture error. Both give that refusal, instead of "no route covers the 0 changed path(s)",
  when the project's routing refuses unmatched paths and every route is on a diff pipeline.

- The performance lab's scratch enforcement fill syncs its file once every 64 MiB written and
  once more after the filesystem refuses a write, instead of after every MiB. A sync after every
  MiB left an 8-GiB build scratch on nested ext4 short of its capacity when the 120 s check
  ended. The refusal rules, byte bound, deadlines and 30 s cleanup reserve are unchanged, and a
  delayed ENOSPC, EDQUOT or EIO from the last sync is still the fill's
  ([ADR-0167](docs/adr/0167-bound-every-supervisor-wait-and-verify-only-what-was-observed.md)).

- The local executor verification note now states the long-`TMPDIR` results per length: the
  complete 17-test selection passed at length 104 and with `TMPDIR` unset, the three targeted
  regressions passed at 104, 144 and 224, and the separate
  `task_outcomes::a_next_line_fits_the_terminal_and_runs_as_printed` failed at 144 and 224.

- A Provider capability probe that fails with `os error 11` or `os error 111` (such as
  `Connection refused`) is no longer reported as a host permission denial (`probe_denied`): errno
  values are matched on word boundaries, and a CLI the host refuses to start is judged by its typed
  error kind ([#393](https://github.com/PakhomovAlexander/afactory/issues/393)).

- A finding's `agent_prompt.text` in `af task findings --json`, `af review report --json` and
  their `--format sarif` keeps its location, requested change and verification even when the
  evidence or the title is too long to fit: it cuts the evidence first and then the title, each
  marked `[… truncated to fit the prompt]`. Only a requested change too long to fit even then is
  cut, with the same marker, while the location and verification stay whole; the structured
  `requested_change` field always holds the complete bounded value
  ([ADR-0248](docs/adr/0248-hand-review-findings-to-the-agent-that-will-fix-them.md)).
  `docs/agents.md` now says that a `not_run` reviewer has no admitted review result for the
  round, rather than that it never looked.

- `af task events TASK_ID` refuses a planned Task with no run in progress (exit 1, one
  `af/error@2` line) at every poll, not only the first: a run that was starting when the follower
  began and ended before it took the Task no longer yields a terminal record of the planned
  state with exit 0
  ([ADR-0250](docs/adr/0250-follow-a-task-as-a-stream-of-its-store-events.md)).

- `af help --json` declares the effects four commands left out: `af provider models` may write
  machine state for a Codex Provider (`codex app-server` caches its model list in
  `$CODEX_HOME/models_cache.json`), `af review plan --file` writes the Task Store,
  `af review run --file` (and `af review --file`) may write remote state with a pipeline that
  declares remote checks, and `af task deliver` writes the Task Store as well as files
  ([ADR-0247](docs/adr/0247-generate-a-machine-readable-command-catalog.md)).

- `af review plan` lists each changed path only for a Subject of at most three; a larger one
  takes one `change` line with the first paths that fit, how many more and `--long lists each`,
  so a 25-file plan fits one 80x24 screen. `--long` lists every path, and the `--json` Subject
  still carries them all (#425).
- The `af onboard` text preview keeps its lines within 80 columns and a source-build preview
  with no Provider registered within 24 rows: the `profile` reason is shorter, a `providers`
  line too wide puts its `←` fix on a line of its own, a next step's long command continues
  between its arguments, the file count joins the `pipeline` line, the Round maximum joins
  `budget`, and a build without an install receipt says so in one line. `--long` adds the
  `convergence` line, every file and the whole warning; `--json` is unchanged apart from
  shorter next-step wording (#425).
- The software starter's `implementation-reviewed.json` no longer names `strategy`,
  `verification` or `facts.standard`: the `implement` kind's defaults supply review verification
  and `facts.standard = true`, with strategy `reviewed` in place of the `fast` it named, which
  selected nothing because the file names its pipeline (#425).

- The repository's catalog now also pins a light default Task pipeline for small, local changes,
  `default-light/implementation` and `default-light/verification`: one implementing iteration
  (`claude-opus-5-5`, medium; 1,000,000 tokens, 2 h), the correctness reviewer (`gpt-6-sol`,
  high; 300,000 tokens, 30 min) and the evaluator (`gpt-6-astra`, high; 200,000 tokens, 20 min),
  with no bug-bounty or gate-time reviewer: the correctness reviewer also owns concrete
  functional defects on the changed paths. The catalog's `[review.reviewers]` now marks `bugs`
  advisory so that pipeline may leave it unbound; a pipeline that binds it counts its findings
  and its missing result as before, but its benchmark Demands no longer block convergence.
  `docs/tasks.md` ("The light default pipeline") gives its limits and Provider bindings
  ([ADR-0262](docs/adr/0262-offer-a-light-default-pipeline-for-small-changes.md)).

- This repository's `.af/af.toml` `[task.defaults]` names `default/implementation`, the default
  pipeline every Afactory change runs through, instead of `kernel/implementation-reviewed`: a
  Task file of this repository that names no pipeline plans on it, with limits sized for it
  (tokens 8000000, max_attempts 16, wall_ms 43200000; verification tokens 2000000, attempts 9,
  wall_ms 18000000), the limits of the default-pipeline example in `docs/tasks.md`, whose
  verification Attempts rise from 8 to 9: the planner reserves one verification Attempt for each
  judging node (checks, bugs, correctness, uix, evaluator) and one for each of the four Provider
  admissions it protects, and 8 refused every plan of `default/implementation`
  ([ADR-0253](docs/adr/0253-the-default-task-pipeline-lives-in-the-catalog.md)).

Full `make check` now runs the Python performance laboratory suite as a mandatory tests-stage
step after the genuine Rust no-run build and ordinary Rust suite, preserving both runner
modes, standalone `make test`, all coverage and the existing build/test deadlines. Lightweight
preflight, catalog/schema and source-integrity checks remain mandatory; selected class wiring,
native process ownership and `.af/` authority are unchanged. A focused regression exercises
the real native wrapper, Make graph and step receipts, including a build failure that prevents
suite execution.

- Integrate exact main `bdf17c2b` with the accepted independent performance executor. Retain
  upstream fast defaults for every PR, release provenance and selection v2, and the owned
  fixture-copy permission repair. Preserve upstream ADR-0239 and move only the executor
  decision to ADR-0240. Regenerate descriptions and protected pins with unchanged generators;
  record focused non-root ordinary/read-only checks in the executor verification note.

Repair macOS performance-laboratory fixture setup by canonicalizing newly created temporary
roots, using explicit Python no-op executables, modeling the Linux mount host explicitly and
exercising log preallocation with real dense allocation where the platform lacks
`posix_fallocate`. Preserve strict symlink refusal, allocation-before-launch, log overflow,
absolute deadlines and cleanup ownership assertions; production behavior and test-class
selection remain unchanged. Anchor the terminal stall fixture’s simulated clock jump to its
recorded start so setup duration cannot consume its declared boundary interval twice.

Make the telemetry collection interruption fixture reach verification, authority expansion,
authority retention, pruning and history rendering independently of preparation cost. A scoped
test clock separates real preparation from the unchanged one-second work/cleanup deadline;
real timer interruption, incomplete terminal accounting, partial-import checks and lock release
remain asserted. Production deadlines, telemetry semantics and test-class selection are unchanged.

Integrate upstream telemetry runtime compatibility and cross-filesystem private AF fixtures
with class-selected validation. The real AF contained runtime smoke now runs for selected perf,
is mandatory for full validation and fails both stable aggregates on absent or unsuccessful
selected work; fast without perf records an intentional skip. Preserve upstream serial corpus
preparation, versioned CLI oracles, all contained security and timeout limits, and the existing
portability, Make build ordering and five-boundary interruption repairs. Retain runtime smoke
costs separately from class shares and regenerate protected harness identities.

- Reconcile four-class validation with bounded upstream through `91f75edb`, retaining profile
  v6 and symbol archive protections, the replacement calibration cohort, guarded experiment
  fixtures and README changes. Preserve label/release selection, both perf smoke dependencies,
  macOS and interruption repairs, and Rust-build-before-Python ordering. Renumber only unmerged
  feature ADRs and regenerate protected harness hashes. Focused local checks prepare an
  unverified candidate for operator publication and GitHub CI; no full local validation or
  independent review pass is claimed.

## [0.13.0] - 2026-10-26

### Authority compatibility

Committed .af/ policy valid under 0.13.0-rc.2 needs no hand edit. Run af onboard --refresh-lock to pin 0.13.0 and its signed bytes. State written by other releases remains unsupported under ADR-0145.

### Changes

- release: v0.13.0-rc.2 (#337)
- chore(deps): bump actions/setup-python from 7.0.0 to 7.1.0 in the actions-minor-and-patch group (#339)

## [0.13.0-rc.2] - 2026-10-25

`0.13.0-rc.1` was tagged but never published. Its release notes are carried forward into
`0.13.0-rc.2` below. The latest published signed release remains `0.12.0-rc.5`, so `.af/af.lock`
continues to pin it until `0.13.0-rc.2` is published, as required by
[ADR-0138](docs/adr/0138-the-repository-pins-its-newest-release.md).

### Authority compatibility

Existing committed .af/ policy that validates under 0.12.0-rc.5 needs no hand edit. Run af onboard --refresh-lock to pin 0.13.0-rc.2 and its signed bytes; a pipeline opting into recovery_attempts uses af.pipeline/3 and needs its refreshed lock.

### Changes

- release: v0.13.0-rc.1 (#335)
- fix(perf): show verdicts and reports in PR checks (#330)
- Isolate CLI usage test from release pin (#336)

Show actual performance verdicts in the PR check list and render each planned comparison's
coverage and rounded case table in its Details summary, including bootstrap reports when the
full primary is unavailable. Link the retained HTML report artifact and annotate verdicts
without changing advisory enforcement or granting a workflow write token.
Valid `no-perf` exemptions show `EXEMPT (no-perf; not measured)`; failed scope decisions
remain unavailable and cannot appear as an exemption or a measured pass.

- Isolate the CLI usage-error fixture from the repository release pin so prerelease source
  checks preserve exact JSON and stderr assertions while the signed pin awaits publication
  ([ADR-0213](../docs/adr/0213-isolate-cli-usage-tests-from-the-repository-release-pin.md)).

### Changes carried forward from unpublished 0.13.0-rc.1

- release: v0.12.0-rc.5 (#300)
- Fix every finding of the 2026-10-20 GA and security audit (#299)
- Fix clock-skewed warm Cargo targets after PR297 light review (#301)
- Integrate the continuous performance laboratory into the SDLC (#304)
- fix: sanitize missing review keys in terminal errors (#306)
- Fix hosted performance artifact layouts and offline CLI fixtures (#308)
- perf: complete hosted suite coverage and calibrate mixed CPU shards (#309)
- perf: predeclare hosted calibration for 23–29 October (#311)
- Telemetry P2–P5: recording, spans, storage kind, accounting, ledger, bench (#294)
- State the lines a pull request adds per directory, and check them in CI (#312)
- Telemetry P6–P7: harness streams, turns and tools, content blobs (#313)
- Give the af task report tests' body the lines block the check now requires (#314)
- Count a capped stream's gaps by the observer's runs, not by one chunking (#315)
- fix: supersede stale unavailable optimization gaps (#318)
- build(deps): bump the actions-minor-and-patch group across 1 directory with 2 updates (#253)
- perf(store): avoid redundant plan dependency decoding (#326)
- feat: skip PR performance measurements with no-perf label (#325)
- ci: use latest Python and model-based Task independence (#329)
- feat: disable Providers temporarily with automatic expiry (#334)
- GA polish: provider detection, first run, one outcome model, agent loop and kernel resilience (#332)

- Telemetry, second package: the commands that run a kernel run (`af task run`,
  `af task start --execute`, `af review run`, `af provider doctor`, `af self optimize --execute`)
  now record `af.command > af.run > af.authority.load, af.plan` (one `af/TelemetryNode@1` record
  per plan node), `af.node > af.attempt` with the kernel's exact accounting, and the run's
  `af.sweep`; every other command, and every command at `off`, opens no telemetry directory. From
  the first `af.run` until the seal one consumer thread is the segment's only writer and makes
  every record visible within `flush_latency_ms`; the command's end and the seal are one request
  to it, bounded at 2 s, after which it is abandoned and publishes nothing, leaving the segment
  for the next reader to recover. Every lease that begins kernel execution now commits an
  execution marker to its Task's log, the event `TaskExecutionStarted@1`
  (`af/TaskExecutionStarted@1`) beside `TaskTransition@5`, at every telemetry level. `af telemetry runs`, `show`, `tail` and `gc`
  (`--json`: `af/telemetry-runs@1`, `af/telemetry-show@1`, `af/telemetry-tail@1`,
  `af/telemetry-gc@1`) report a run's executions — numbered by those markers, active time as
  their union, execution time as their sum, elapsed time, history `prefix:k` or `partial`, never
  complete, the open ones named beside the sealed ones in every label and total, the outcome the
  latest execution's own, by ordinal — its span tree and its live tail, which ends only at a
  published seal or a recovery (at once for a run whose every execution was already sealed,
  its sealed records printed), recovers a crashed writer's segment itself, fails naming a
  sealed segment it cannot read, a live one with interior corruption or a followed one gone
  without a seal (the `.corrupt` file another reader's recovery left), exits 1 for an unknown
  run before following anything (naming the unreadable segment instead when one could hold
  it), refuses naming a `.corrupt` segment that held one of the run's executions or exists
  while the run cannot be found, also one renamed after it started, before it ever saw it
  (checked at every look and before it exits 0), and follows a run in one Store, refusing with `--store`
  guidance, once the followed Store's pending records are printed, a second Store that starts
  the same run id while it is followed, even in a segment sealed during its startup or between
  two of its looks.
  Telemetry is the kind `telemetry` of the Storage Budget (`af/storage@4`,
  `af/storage-prune@4`, the Project Store, Survey and claim kinds' `@3` documents extended, both
  planned by the one sweep plan): every registered directory counted once, one entry per segment by what
  its eviction frees, a sealed one last used at its seal time, evicted under ADR-0144's rules
  past `[telemetry] max_bytes` or the whole budget, every file of an entry, its manifest
  included, checked again before either is unlinked and the whole entry left in place, reported
  `changed`, when one is no longer what the inventory found, with temporaries, unreferenced blobs
  and free index pages reclaimed by every applied sweep and an overlapping directory reported
  `overlapping`, never evicted as telemetry.
- Telemetry, third package: every phase of a run is a span of the crate that owns it —
  `af.admission`, `af.context.compose`, `af.harness`, `af.output.parse` and `af.usage.account`
  under an Attempt, `af.gate` with its `af.check` spans and `af.warm.restore`/`af.warm.save`
  under a check node, and `af.snapshot.capture`, `af.cas.materialize`, `af.store.append`,
  `af.store.read`, `af.git`, `af.remote_check` and `af.process` wherever the run does them — each
  named in the catalogue in `docs/architecture.md`. Every supervised process now carries its
  process id and its CPU time and peak memory through every `review-process` result, a
  timed-out, killed or cancelled one included, and its span records them (`af.rusage.*`, absent
  when the platform did not deliver a figure, never zero), read safely from the children totals
  around each reap because the workspace forbids the `unsafe` a direct `wait4` needs — every
  child reap of `af` now goes through `review-process`'s one reap lock, so a figure is never
  another child's. A check
  records `af.check.status` and its comparability key `af.check.fingerprint`
  (`af/check-fingerprint@1`, the environment only as a digest with a runtime path a placeholder
  only where a path equals it or lies under it, a relative `PATH` entry resolved against the
  check's directory, `unknown` when a part is unavailable); a kernel measurement is a run of its own (`af.run.kind = measure`,
  `af.measurement.id`). At `spans` every run an execution works on has its own configuration
  record (`af/TelemetryConfig@2`, as many 16 KiB parts as it needs, each naming its run, an
  environment-origin value as `<env>`, a file under the home as `~/…`), its `configuration` and
  `machine` sections written when the run opens and its `plan` section when the plan resolves,
  with `af.config.text` naming the pipeline's `pipeline.toml`, the Task file and `.af/af.toml`
  by the SHA-256 of their own bytes and their size;
  `af telemetry config RUN [--execution ID]` assembles it, saying per section `complete`,
  `incomplete` or `unknown` (`--json`: `af/TelemetryConfig@2`).
- Telemetry, fourth package: every recording command installs one post-commit observer on its
  Stores, told of each committed transaction once, after its commit, in committed order — a
  generic append, a Task transition, a Round publication, an atomic integration — and never of a
  rollback; from `spans` on each committed event is `af.store.event` (type, sequence, id,
  causation, artifact references, the payload's digest and size), every Report a Campaign admits
  and every change of a summarized Finding field is an `af/TelemetryFinding@2` record (with the
  admitting Worker's bound model when the kernel recorded it) and a status change an
  `af.finding.disposition` event, and its Demands are `af/TelemetryDemand@2` records keyed by the
  Demand id, naming the Demand's own Subject and its Snapshot, with `af.demand.opened`,
  `af.demand.evidence_satisfied` (an admitted reuse that satisfies a stale Demand again
  included), `af.demand.stale` and `af.demand.waived`; every summary carries the committed
  sequence of the event that caused it. From `metrics` on every committed accounting transition records the
  Attempt's charge as the Task projection holds it (`af.usage.state`, by the committed event's
  sequence) and every sidecar write its merged row (`af.usage.wall`, ordered within one
  execution only); `af telemetry runs` now sums the Attempts' latest charges. A mirror failure is
  one problem, never a Store error, and makes the run `af.ledger.coverage = incomplete`. The new
  `af telemetry ledger RUN` (`--json`: `af/telemetry-ledger@1`) prints a run's committed events,
  Finding and Demand summaries and each Attempt's charge beside its sidecar observations, from
  the telemetry directory alone, each Store log in its committed sequence, with the coverage and
  history markers.
- Telemetry, fifth package: the performance contract of design §12 is measurable.
  `make telemetry-gate` builds a release `af` and runs `scripts/telemetry-overhead.py`: `off`
  against `spans` on three pinned, credential-free bench fixtures under
  `fixtures/telemetry-bench/` (four concurrent Attempts, one Attempt streaming 50 MiB, a Review
  appending Store events), 20 randomized pairs each with private homes, the paired overhead's
  median and 95% bootstrap interval per fixture and the dense fixture's drain latency, failing
  (exit 3) past a 2% median, a 3% upper bound or a 10 ms drain difference (`--json`:
  `af/telemetry-overhead@1`); `make check` runs only its one-pair smoke.
  `scripts/telemetry-corpus.py` generates the deterministic read-latency corpus
  `telemetry-corpus-10k` into a directory the operator names and measures `af telemetry status`
  (fresh and unchanged index) and `show` on it, warm and, where the page cache can be dropped,
  cold (`--json`: `af/telemetry-read-latency@1`); an unchanged `status` now opens each blob
  prefix directory once instead of once per object. `docs/telemetry.md` gains a `Performance`
  section with the protocol and this machine's first numbers.
- Telemetry, sixth package: every Claude and Codex Attempt's streams are tapped as they arrive.
  The supervisor's drain offers each chunk to a bounded queue (`[telemetry]
  observer_queue_bytes`) without ever waiting — a full queue drops it and counts it — so the
  process, its bytes, status, deadline, held output and accounting are unchanged, and from
  `spans` on the consumer records validated structure only, timed by arrival: each Claude
  `assistant` message and each Codex turn is `af.turn` with the harness's own per-turn usage and
  stop reason, a Claude message's turn ending as soon as its line is read (a further line of the
  same message is `af.turn.continued` on that turn, which `turns` folds into its row), each `tool_use` block or Codex command and MCP item is `af.tool` with its input and
  output bytes, the other lines are events, every harness identifier is a correlation id
  (`af.corr`) and every untrusted string only a size. A frame too long to judge is withheld
  whole, a dropped chunk is `af.stream.gap` and makes the stream incomplete, and once the
  process has ended Telemetry takes its own release decision over the complete streams and a
  Codex Attempt's `-o` final message, judged for every observed process whatever its ending —
  login-challenge material, a final message that cannot be read whole, a replaced capture or a
  stream the output cap truncated withholds everything pending (`af.stream.withheld`), a
  successful reply's included — before
  `af.harness.ids` lists the originals that pass the credential rules, continued in
  `af.harness.ids.part` events past what one record holds; an identifier past the 4096 a
  process pends or longer than 256 bytes has no mapping and is counted in
  `af.harness.ids.omitted`, with `af.harness.ids.analysis = incomplete`. A Claude Attempt asks for `--output-format
  stream-json --verbose` at `spans` and `content` and keeps `json` at `off` and `metrics`, the
  invocation-cost gate (`scripts/telemetry-invocation-cost.py`, `af/telemetry-invocation-cost@1`)
  having failed; `claude --help` must declare `--verbose`. The Store now keeps of a Claude
  Attempt's stdout only its `result` line (under `stream-json` the only envelope there is), and of a Codex Attempt's its turn and error lines
  beside the `-o` final message — never the native text around them, which classification
  reads in memory — so accounting, classification and raw evidence are the same at every
  level. `af telemetry turns` and `tools` (`--json`: `af/telemetry-turns@1`,
  `af/telemetry-tools@1`) print one row per turn or tool call with its timing, usage, outcome
  and sizes.
- Telemetry, seventh package: at `[telemetry] level = "content"`, and only there, Telemetry
  keeps content as blobs, each redacted whole before any truncation with its source's digest
  and size intact and named by one event: the composed Worker input of `af.context.compose`
  (`gen_ai.content.input`, `gen_ai.content.system`); once Telemetry's release decision withheld
  nothing, a harness's assistant text and Codex agent messages (`gen_ai.content.output`), its
  thinking blocks and reasoning items (`af.content.reasoning`, with `content_reasoning`) and its
  tool arguments and results (`af.content.tool_input`, `af.content.tool_output`, with
  `content_tool_io`); a check's stdout and stderr (`af.check.output`); every mirrored Store
  event's payload (published without waiting for the consumer: a busy consumer delays no Store
  append and no lease renewal; a released stream published under the seal renews the 2 s
  shutdown bound with each content, so a release that outlasts it completes); an admitted Finding's body (`af.finding.body`); and `.af/af.toml`, the
  pipeline's `pipeline.toml` and the Task file (`af.config.text`). A document `af` composed
  treats its identities and counters as typed only in the positions its kind declares — in a Worker
  request's input payloads only where the schema of an artifact type `af` owns declares one, the
  Task's requirements always judged whole. Past `content_attempt_max_bytes` for an Attempt or
  `content_process_max_bytes` outside one, further content is dropped and counted with one
  `budget` problem (a piece publication drops is never charged), and nothing about the Worker
  changes. The index (now `af/telemetry-index@3`; an earlier one is refused until `af telemetry
  reindex`) keeps the FTS5 table `content_fts` at ingest when `content_index` is on and empties
  it when it is off. `af telemetry context RUN ATTEMPT
  [--raw]`, `reasoning RUN ATTEMPT` and `search TEXT [--since D] [--run RUN]` (`--json`:
  `af/telemetry-context@1`, `af/telemetry-reasoning@1`, `af/telemetry-search@1`) read it back;
  `search` reads a bounded number of matches and shows an excerpt only of a blob it verified,
  listing a missing or corrupt one as unreadable; below `content` the first two say the content
  was not captured and `search` is refused. No
  prompt, Warm Set, Worker Notes or optimization source reads any of it.
- Telemetry measures its bytes the way the Storage Budget measures every other kind (ADR-0159
  clause 13): the allocated bytes of regular files, a hard-linked file once, directories and
  symbolic links nothing. `af telemetry status`, `af telemetry gc`, `af storage` and
  `af storage prune` now report the same telemetry numbers on ext4 as on APFS; on Linux they
  are smaller than before by 4096 bytes for every directory under the telemetry root, which
  they no longer count.
- Telemetry merged with the 2026-10-20 security audit: `[telemetry] max_bytes` is enforced, not
  advisory — the Storage Budget's sweep evicts sealed segments past it, and `af telemetry status`
  over the cap warns that the next storage sweep evicts them (its help, `af help telemetry`,
  `docs/telemetry.md` and `schemas/telemetry-status-v1.json` say the same, and name no overhead
  gate). `af/storage-prune@4` carries the audit's `left` (what a removal left in place in a Store
  not proven af's) beside `telemetry`; `af/storage-prune@3` stays superseded and ships no
  schema. Every `review-process` result carries the capture cap's `truncation` beside the
  leader's process id and resource use, a check, an Attempt, a container command or a gate call
  past the cap fails naming it inside its `af.check`, `af.harness`, `af.process` or `af.git`
  span, which ends after that judgement: a capture rejected for its cap ends its process span as
  failed (`error.type = "failed"`) with the cap reason, whatever the exit code, its stream sizes
  and resource use still recorded, and the Linux subreaper's reaps of escaped descendants take the same reap lock. At
  `metrics` a recording command's segment header keeps `argv[0]` and the subcommand chain the
  argument parser matched, which `af task run` and the other recording commands now pass in.
- A blob published again is renamed over its existing file, so the file's age restarts with the
  publication: a sweep that runs while the new reference is still buffered — a detached Store
  mirror publication's, or an attached one's past the bounded wait — and evicts the segment that
  referenced the file before no longer collects it as an orphan before the reference is written.

- Security audit 2026-10-20, state, storage and policy parsing (H2, M6, M5, L10, L14, L4, I7). An
  explicit `--state` directory must be absent, empty or already an af Store: one holding anything
  else is refused before anything is written or registered, and a new Store carries the owner
  marker `.af-store`. The sweep, `af storage prune --apply`, `af review gc --state-root` and
  `af self uninstall --purge` remove a Store outside af's roots whole only while it is marked and
  holds nothing but af's entries, each known by its exact name (`notes.lock`, `backup.lock` or
  `events.sqlite.notes` is never af's), and a removal claim only when its name
  (`.af-removing-<pid>-<device>-<inode>`, as removals now name it) binds the very directory it
  holds, so a user's `.af-removing-1-2-3` is kept, reported and not measured, and the sweep
  finishes only such proven claims; otherwise they remove af's entries alone and name what they
  left (`left` in `af/storage-prune@4`), and such a Store counts only af's entries against the
  budget. af's state and telemetry directories are created `0700` and its files there `0600`
  (the SQLite `-wal` and `-shm` included) whatever the umask, and an open af-owned root is
  narrowed to `0700`; the checkout keeps the user's umask. Route patterns match in
  O(pattern × path) and are capped at 1024 bytes and 64 wildcards. Authority files are read
  by the path as named, never canonicalised first, without following a final link and within
  1 MiB each: a linked configuration layer is refused in one line, and a project's `.af/af.lock`
  that dispatch or the remembered pins read is refused, in one line on stderr, when it is a link
  or over 1 MiB, Worker packages within 256 files and 8 MiB,
  and a parse error quotes at most 200 bytes of its line. A Task cancelled or abandoned after its
  gate published is listed and cleaned up like a finished one. A Campaign label is at most 128
  bytes and refuses format, bidi-control and separator characters
  ([ADR-0144](docs/adr/0144-hold-afs-disk-use-to-a-machine-budget.md),
  [ADR-0035](docs/adr/0035-address-campaign-state-by-opaque-id.md)). Outside this package's
  files, minimal edits: the `--state` help in `crates/af/src/cli.rs`, the Task Store creation
  and `--state` admission in `crates/af/src/task_execution.rs`, the private `git-home/` in
  `crates/af/src/task.rs`, and the `nix` features of `review-store` and `review-telemetry`.

- Security audit package D (process capture, containers, Worker environments, the remote gate).
  Each captured stdout and stderr of a check, a Worker or a container command is kept to 64 MiB
  (`review_process::MAX_CAPTURED_STREAM_BYTES`); the rest is read and discarded so the child never
  stalls, the total is recorded, and a check whose output passed the cap fails with a reason
  naming it, as does a Worker Attempt. On Linux af is a child subreaper, and a shell Attempt or a
  local check ends every descendant that left its process group (`setsid`, or a `set -m` job in
  another group of the same session) but kept the `AF_PROCESS_TREE` value it inherited from its
  leader, before its tree is sealed: that value alone, never how many runs are live, tells it
  from any concurrent run's, so a run never ends a process another live run started; when the
  subreaper cannot be set, af warns once on stderr and every check (`reason`) and Attempt
  (stored stderr) records that descendant cleanup fell back to the process-group kill. A
  descendant that clears or replaces that variable and leaves its process group can still
  outlive the run under `trusted_local`, on Linux as on macOS, where any such descendant can;
  `trusted_local` is no security boundary, and untrusted code belongs in a container
  ([ADR-0118](docs/adr/0118-let-review-workers-execute-checks-in-an-ephemeral-clone.md),
  [ADR-0120](docs/adr/0120-give-a-source-writing-worker-a-shell.md), amended). Container checks
  run with `--pids-limit 4096`, `--cap-drop=ALL`, `--security-opt=no-new-privileges` and
  `--init`, and with `--memory`/`--memory-swap` and `--cpus` when the `[gate]` binding sets the
  new optional `memory` and `cpus` keys. Attempts and local checks get a `PATH` without empty or
  relative entries; a Codex Attempt's `HOME` is a private empty directory, not the candidate
  tree; a Claude Worker's `CLAUDE_CONFIG_DIR` is redacted from stored output like `CODEX_HOME`,
  in its canonical spelling too. The Remote Check gate streams each blob into `git fast-import`,
  runs `git` and `gh` from an allowlisted environment (no `GIT_CONFIG_COUNT`, `GH_HOST` or
  `GH_TOKEN`), calls `gh api --hostname github.com`, redacts any URL's user information, also
  refuses a candidate that changes `.github` itself, `.gitmodules`, `.cargo/` or a root
  `action.yml`/`action.yaml`, and cleans up through the mapping entry of the Task's
  `repository_id`; the docs now say the workflow *file* is protected and everything it runs is
  candidate code
  ([ADR-0140](docs/adr/0140-run-a-declared-check-through-a-gate-pull-request.md), amended). Two
  edits outside this package were unavoidable: the `[gate]` keys in `review-config` (with the
  struct literals in `af/src/onboard.rs` and the Integration tests, the two provider sites in
  `review-pipeline/src/review_domain` and the container Gate argv test beside them), and the
  cleanup lookup in `af/src/storage/gate.rs`.

- Self-management, the installer and the release tooling are hardened after the 2026-10-20
  security audit. An install a project's `.af/af.lock` asks for now needs the archive to match
  both the lock's digest and the release's signed `SHA256SUMS` (receipt
  `verified_by = "lock+signature"`); a release without signature material is refused under a lock
  as outside one. `[self] install_pins` is `"ask"` (the new default), `"always"` or `"never"`
  (`true` and `false` still mean `"always"` and `"never"`): under `"ask"` a pin that is not
  installed is installed only after a terminal confirmation naming the version, the lock, and
  whether the release is older than the running `af` or a pre-release; without a terminal nothing
  is installed and an older pin's command runs under the current `af` after a notice naming
  `af self install <version>`. `af review plan` never installs. `af self update` without
  `--version` refuses a listed newest that is older than the running release. Releases of a public
  repository are listed and downloaded anonymously over HTTPS with `curl` (pinned to HTTPS and
  TLS 1.2), so updates work without `gh`, which is used only when that is refused, and judged by
  the call it makes rather than by `gh auth status`. `af self uninstall` leaves
  `$XDG_BIN_HOME/af` in place unless it is af's link into its versions, and `af self remove` and
  `prune` delete through the same descriptor-based removal as uninstall, never following a link.
  `install.sh` pins `curl` to HTTPS, refuses without `minisign` unless
  `AF_INSTALL_ALLOW_UNSIGNED=1` (saying so on stderr), and verifies an installed binary again on a
  re-run. The PR-report check exempts a `release/` branch only from this repository itself, never
  a fork's. The release workflow installs `cargo-zigbuild` and `ziglang` from
  `scripts/release-toolchain.txt` with `--require-hashes --only-binary=:all:` (hashes of every
  published wheel, taken from PyPI), and a weekly, on-demand `cargo deny check advisories bans
  sources` workflow with `deny.toml` gates advisories, duplicate crates and sources.
  `SECURITY.md` states what the update check sends and the pinned projects `self.toml` keeps,
  and the release docs the `pin` job's blast radius
  ([ADR-0044](docs/adr/0044-af-manages-itself-and-dispatches-to-the-pinned-release.md),
  [ADR-0045](docs/adr/0045-one-release-train-and-a-pin-that-binds-bytes.md),
  [ADR-0142](docs/adr/0142-carry-the-af-task-report-in-every-pull-request.md),
  [ADR-0152](docs/adr/0152-push-the-release-pin-with-a-deploy-key-that-bypasses-mains-ruleset.md),
  amended in place). Outside this package's own files, the `af help self` text in
  `crates/af/src/topics.rs`, the `af self` and `af onboard` help in `crates/af/src/cli.rs`, and the
  TUI settings golden (`install_pins = "ask"`) change with the new default.

- Bare `af` no longer runs `git diff` against the working tree or `git hash-object` to mark
  drifted Pipelines and Workers. Both could run an fsmonitor or a clean filter that a checkout's
  own `.git/config` names. The browser now takes the committed blob ids from `ls-tree`, hashes
  each working-tree file in-process as git hashes a blob (`blob <len>\0`, then the bytes,
  streamed through one 64 KiB buffer), and compares the ids, so its drift check never holds a
  whole blob or a whole working-tree file. Every
  git call the browser makes, and the Task file advice's `git check-ignore`, now runs with
  capture's cleared environment and full `-c` override set
  (`review_source_git::git::isolated_command`). That advice still reads the global excludes file
  at git's default place
  ([ADR-0122](docs/adr/0122-show-committed-workers-and-their-recorded-attempts.md),
  [ADR-0115](docs/adr/0115-declare-the-af-layout-and-keep-task-files-out-of-git.md), amended).
- A tree that names a path git itself refuses is refused, with an error naming the path, at
  capture, materialization and Task binding. One shared predicate (`git_refuses_path`) covers
  `.git` in any ASCII case, its NTFS and HFS+ spellings (`.git.`, `.git` with a trailing space,
  `git~1`, HFS-ignorable code points) and a symlinked `.gitmodules`. On a sandbox volume that
  folds case or Unicode normalisation (probed once per root), materialization refuses two paths
  that would name one file, naming both. Committed capture streams `cat-file --batch` bodies
  through one 64 KiB buffer and no longer allocates a blob whole. Stored bytes and digests are
  unchanged
  ([ADR-0020](docs/adr/0020-stream-cas-materialization-and-clone-duplicates.md), amended).
  `review-source-git` gains the `unicode-normalization` dependency, already in `Cargo.lock`.
- A tree entry with a legacy regular-file mode such as `100664` is captured and reviewed as a
  file, executable when its owner bit is set, instead of failing the review.
- Text output of `af review plan`, `ledger`, `show`, `report` (text and Markdown), `render` and
  `run` shows every control character in a changed path, finding title or other repository- or
  model-authored string (pipeline node IDs, edges, reservation, input and provider lines of
  `plan`, Proposal paths and report JSON lines of `show`, the selectors and node of `render`) as
  a visible `\u{…}` escape. ESC, BEL and newlines no longer reach the
  terminal raw. `--json` output is unchanged.

- Security audit fixes (redaction, provider login, telemetry): the shared credential heuristic now
  also withholds a URL carrying a password or an `http(s)` user, `password <value>` after whitespace
  (`--password x`, `.netrc` lines), `mysql -u … -p…`, AWS access key ids, device codes beside
  `code`, `/login/device`, one-time codes and `#code=`, `Bearer: …`, JSON Web Tokens with a `+` or a
  short signature, hex runs of 20 or more mixing letters and digits, lower-case runs of 40 or more,
  the account a login names, and two long words that are one secret split by a space; a `sha256:`
  digest and a 40- or 64-hex git object id are no longer withheld. JSON values are judged whole
  whatever their member's name (`pw` now counts as a secret name), and a granted path is replaced in
  its home-relative, canonical, JSON-escaped, percent-encoded and non-normalised spellings, the
  last wherever the path starts (after `=`, `:`, a quote, a bracket or whitespace); blobs
  record `af-redact/2`. Provider login processes disable core dumps (non-dumpable on Linux) and zero
  the challenge and the returned code when dropped (new dependency: `zeroize`); every buffer of
  the private-host transport that holds a challenge or a code (the serialized frame, the read
  buffer and the pending input, each allocated once at its bound) is zeroed on every exit path. The terminal-only
  login is documented as protection against accidental capture, with a pseudo-terminal caller out of
  scope and a test pinning it ([ADR-0112](docs/adr/0112-refuse-agent-mediated-provider-logins.md),
  amended). At telemetry level `metrics` the segment header keeps only `argv[0]` and the subcommand
  path its caller's argument parser matched (`Start::command`; never guessed from leading
  lower-case words, so `af provider setup alice` records `provider setup`; `argv[0]` alone when
  none is passed in) and no working directory; `-p` and `--pw` values are withheld at `spans`. `sink = "otlp"`,
  `sink_endpoint` and `sink_headers_file` are refused at load as not implemented; `[telemetry]
  max_bytes` is documented as the cap the storage sweep enforces and `af telemetry status` warns
  when over it that the next sweep evicts; its `--json`
  paths (and `reindex --json`'s) are `~`-prefixed like the text output; no help or status text names
  an overhead gate; `docs/security/containment-probes.md` records the green `container-probes` job
  and closes live Gate routing. Fixtures outside this package's files changed only where they pinned
  a 40-hex run or a bare digest as a secret (`review-runner` CLI tests, the Claude and Codex
  auth-failure tests, one `record.rs` test), plus the `af telemetry` text output, the `af telemetry
  status` help in `cli.rs` and the `nix` features in `crates/af/Cargo.toml`.

- Native Task checks and measurements now refresh the mtimes of regular files in their private
  source trees before running. Reusing a warm Cargo target across Snapshots, including an
  A→B→A reversion, rebuilds workspace crates from the current Snapshot while keeping registry
  dependencies warm. Sources are ordered after the held target's actual mtimes without a future
  lead; future-dated targets run cold while Cargo home stays warm. Repeated Cargo invocations
  within a check reuse the units just built. Warm diagnostics still report available target bytes rather than a
  compiler cache hit or a previously built Snapshot (#266,
  [ADR-0161](docs/adr/0161-refresh-native-check-source-mtimes-before-reusing-cargo-target.md)).

- Performance laboratory P10 repair. The kernel receipts reader (`af.perf-kernel-receipts/3`,
  shape and schema unchanged) now refuses a Task result whose `evidence` or
  `missing_obligations` is not strictly ascending in the kernel's string order, as `unique_set`
  does when the kernel deserializes it. Before, it accepted the root's reversed evidence. An
  output's `artifact_ids` stays valid in any order. Four generated fixtures cover an unsorted
  and a duplicated entry in each set. A Rust test also checks eleven variants built at test
  time, and the laboratory's reader and `review_core`'s own deserialization agree on every one.
  The retained evidence is byte-exact. `checks/p10-repair-reconciliation.json` reconciles the
  current source with the measured commit through the earlier repair's record, using the new
  `fingerprint.py rerepair`
  ([ADR-0189](docs/adr/0189-read-a-task-result-s-sets-in-the-kernel-s-order-and-reconcile-a-second-repair-through-the-first.md)).

- Activation closeout of the performance laboratory. A new `Performance activation` workflow
  verifies a proposed activation with the base revision's own code and a read-only token
  scoped to that one step. When the manifest or a record it names changed, it runs `cli.py
  activate --verify-proposed`, which recomputes readiness and a bridge's evidence from the
  retained Actions evidence. An unchanged activation is verified locally, and `--fetch` is gone.
  Active plans carry their calibrated CPU/image groups. A run measured on any other host cannot
  satisfy the required check (`uncalibrated_cpu_group`). An equivalent-adapter bridge measures
  as active only with verified executions: a golden check of both product sources and a
  post-merge A/A, recorded by the new `cli.py equivalence-evidence`. Its protected diff now
  covers lock files, Cargo manifests, build scripts, the toolchain and Cargo configuration.
  Readiness binds each original's head commit and refuses another producer. It names
  history gaps from the listed numbers alone. Capped or inconsistent listings are refused.
  `cost-report` reads each run's cache from its build manifest, keeps failed attempts and needs
  five distinct completed comparisons per group. `shipping-report` refuses repeated runs and
  other policies, and keeps failed or missing samples visible. No real cohort, activation,
  bridge or demonstration has run (`af.perf-run/6`, `af.perf-readiness/5`,
  `af.perf-activation/3`, `af.perf-equivalence/1`, `af.perf-activation-verification/2`,
  `af.perf-cost/2`, `af.perf-shipping/2`;
  [ADR-0184](docs/adr/0184-verify-proposed-activations-in-trusted-ci-and-bind-bridges-groups-and-costs-to-retained-executions.md)).

- Calibration readiness now detects a deleted original. A cohort records the performance
  workflow's run number when it is declared, and readiness requires every later run number in
  the history it reads, so a deleted first dispatch refuses rather than letting a later one
  stand in. Readiness also counts only successful original attempts. It recomputes A0, loop costs
  and counts from the A/A and preparation originals and refuses other sealed parameters. It
  invalidates a member with two artifacts of one expected name and requires its measuring jobs on
  fresh hosted runners. An impossible timestamp is invalid evidence, not a traceback. New
  `cli.py activate --verify` verifies an activation manifest: every active plan rehashes its
  cohort, parameter and readiness records and recomputes the decision, and `--fetch` recomputes
  readiness from the cohort's retained Actions evidence. A full plan outside the calibrated
  environment and recipe is unavailable. An equivalent-adapter admission may change only its
  named adapter files and registry entries, and owner approval, golden checks and a post-merge
  A/A stay pending. New `cli.py cost-report` and `shipping-report` compute the cost and
  shipping-budget demonstrations from retained runs. No real cohort, activation or demonstration
  has run yet (`af.perf-cohort/4`, `af.perf-readiness/4`, `af.perf-activation/2`,
  `af.perf-activation-verification/1`, `af.perf-cost/1`, `af.perf-shipping/1`;
  [ADR-0183](docs/adr/0183-detect-deleted-originals-recompute-parameters-and-verify-activations-from-retained-evidence.md)).

- Calibration readiness now binds each cohort member to its first dispatch rather than to
  whichever of its artifacts can still be read. The performance workflow names a calibration
  run for its cohort's digest and member as the run is created. `cli.py readiness` and
  `calibration-prepare` read the complete workflow-run history and that run's attempt-1 record,
  so an original that failed, expired or became unreadable keeps its place and no later
  dispatch replaces it. Each member's plan must also be exactly the plan its authority freezes
  for it again (`--repo`). Also fixed: the authority probe gives each setup write a lease of its
  own and times its region through a fresh, cold authority. Three real-time tests run alone,
  and `make lint` now builds and runs the calibration builds of the probe and `af`
  (`af.perf-cohort/3`, `af.perf-readiness/3`;
  [ADR-0182](docs/adr/0182-bind-each-calibration-member-to-its-first-dispatch-and-its-authoritys-plan.md)).

- Calibration cohorts can now be declared, run and judged. `cli.py cohort-declare` fixes a
  cohort's logical members, seeds, days and CPU/image groups before any member runs; GitHub's
  run IDs are recorded beside it as provenance, so its bytes never change. Preparation and
  slowdown members build both sides with the default-off `perf-calibration` feature, and only
  the candidate runs a deterministic CPU loop inside its timed operation. Shipped builds refuse
  the loop's control. `cli.py calibration-prepare` seals A0 and the loop counts before any
  trial. `cli.py readiness` recomputes readiness from each member's original retained run. It
  refuses reruns and replacements and requires all 20 A/A members within tolerance and 9 of 10
  power trials valid in every critical case of the same trial. No real cohort has run yet.
  Also fixed: an unreadable or inconsistent claim from the trusted release handoff now stops a
  release measurement instead of allowing a second one. The authority probe's timed region takes
  a fresh lease of its own after setup. The supervisor kills again a process that a single group kill
  missed while it was being forked (`af.perf-run/5`, `af.perf-cohort/2`,
  `af.perf-calibration-parameters/2`, `af.perf-readiness/2`;
  [ADR-0181](docs/adr/0181-declare-cohorts-before-they-run-inject-only-the-candidate-and-count-whole-power-trials.md)).

- Published releases are now measured. `performance-release.yml` runs when a release run
  completes. Its read-only handoff checks that the run is this repository's `release.yml`,
  that the release is published under its exact tag and SHA, and that `sign and publish`
  succeeded in some attempt, so a later failed pin retry still counts. It claims the release's
  upstream run, tag and SHA once, before any sample, and measures only the first valid claim.
  A later run of the same release links that claim's result, and a claim without a result is
  reported incomplete and never measured again on its own; only a `remeasure_of` dispatch
  measures again, keeping the parent claim. The measurement calls the token-free
  `performance.yml` and stays advisory. A CLI trace that outgrows its evidence room is now
  always `trace_over_cap`, also when the watch cancelled the command while it was still
  running (`af.perf-schedule/2`, `af.perf-release-claim/1`, `af.perf-release-handoff/1`;
  [ADR-0180](docs/adr/0180-hand-off-published-releases-read-only-and-measure-each-claimed-identity-once.md)).

- Guarded kernel performance experiments. The new `cli.py measure --case ID --metric KEY` is
  one repetition of a kernel `measure`: it builds the native probe offline into the kernel's
  Cargo target, runs one golden-judged nonspawning library sample and prints one
  `af.measure-report/1` line, or exits nonzero with no report. Before importing the driver or
  building anything, the literal isolated bootstrap of the staged policy verifies the whole
  protected harness against the digest the captured policy holds. The harness is the driver,
  fixtures, probe, adapters, trace and calibration helpers, and every manifest, lock, build
  script, toolchain pin and Cargo configuration, with additions. The bootstrap refuses links and
  stray bytecode. `fixtures/performance/kernel-measure/` stages the measures for a reviewed
  human installation; `cli.py harness-digest --check` runs in `make check` and release
  preparation, `--write` re-pins. Objectives compare `elapsed_ms` until the guard is accepted. A
  real kernel integration proves tampered candidates never reach an improved receipt. A warm
  target never measures another revision's product. Costs count every retained execution, fail
  any with a failed sample, timeout or unhealthy sentinel, and observe real cold or primed warm
  compiled caches. Shipping keeps one target per binary and host group, with median and p95, and
  never demonstrates from unhealthy runs. A bridge's protected diff covers the instrument helpers,
  and fetched bridge runs are bound to the Performance workflow, attempt and hosted jobs
  (`af.perf-builds/6`, `af.perf-cost/3`, `af.perf-shipping/3`,
  `af.perf-activation-verification/3`, `af.perf-kernel-inventory/1`;
  [ADR-0185](docs/adr/0185-measure-guarded-kernel-experiments-through-a-literal-bootstrap-over-a-protected-harness.md)).

- Performance laboratory p8 closeout. The kernel receipts reader (`af.perf-kernel-receipts/3`)
  now binds each retained baseline, candidate and comparison to the artifact, type and Snapshot
  its Task's result names, and refuses a retained output the result does not name or a named one
  that is missing, as a failed Task leaves it. It recomputes every envelope's content and
  artifact IDs and every whole stream's ID with the kernel's canonical JSON and domains, so a
  changed run under its original IDs is refused. A stream cut to its first and last 32 KiB says
  so, and its omitted middle is never claimed rehashed; `/2` is refused. Reports list only failed
  or incomplete cases in their first view, keep passing improvements and non-regressions in the
  Cases table, and say every case passed, by status, instead of calling an improvement within
  tolerance. A measured run with a missing or failed slot states how many planned records it
  holds and what is missing or failed, never that every pair ran. ADR-0186 no longer asserts an
  unmeasured hashing time. `docs/performance-evidence/p8-local/` retains one real same-source run
  of the documented workflow on a macOS arm64 host, from the frozen plan and offline build to the
  report, its linked phase-trace child, archive, history, exact reproduction and link checks; it
  is functional local evidence, not a product speed claim
  ([ADR-0187](docs/adr/0187-bind-kernel-receipts-to-their-task-results-word-reports-by-what-was-admitted-and-retain-a-real-local-run.md)).

- Performance laboratory acceptance repairs. The guarded kernel measure's bootstrap now protects
  case variants of build inputs, such as `BUILD.RS` and `.CaRgO/config.toml`, that a
  case-insensitive filesystem hands to Cargo. A warm Cargo target is keyed by the content of the
  whole measured Snapshot, so a source below a directory named `target` or a file a package
  includes from outside its member is never measured stale. The probe's output is bounded while
  it is read: one that outgrows its bound or timeout is killed, a held stream fails, and the
  build log and failure tail are capped. A fetched bridge run must be exactly the plan the
  bridged authority freezes for its dispatch, so a widened tolerance or another changed frozen
  field is refused. The native kernel integration adds a case-variant tampered candidate. It
  exports schema-checked `af.perf-kernel-receipts/2` receipts with each output's envelope and
  every repetition's bounded public streams, and runs alone because it asserts real elapsed
  time. Test helpers keep an `af` process's real exit status and signal instead of `-1`.
  Reports lead with the verdict and the affected cases' baseline, candidate, absolute and
  relative change, keep exact statistics and provenance in expandable details, and word
  synthetic, measured, mixed and empty evidence by what it is. `docs/performance-acceptance.md`
  records what is implemented, unavailable and still pending
  ([ADR-0186](docs/adr/0186-fold-protected-paths-key-warm-targets-by-the-whole-snapshot-bound-measure-output-and-replan-bridge-runs.md)).

- Performance laboratory P9 repairs. The kernel receipts reader (`af.perf-kernel-receipts/3`,
  shape and schema unchanged) now refuses what the kernel itself refuses. That covers a blank
  producer run, node or operation (blank as Rust's `trim` defines it), a blank domain
  conclusion, satisfied acceptance without completed execution, evidence and outputs, an empty
  or over-cardinality output binding, and a retained stream part longer than 32 KiB once
  decoded, in either encoding. Seven self-consistent invalid fixtures each break one rule, and
  a Rust test deserializes them into `review_core`'s own types to confirm the refusals. The
  retained receipts are still admitted. The p8 local workflow's snapshot stage no longer
  inherits a checkout's `.git`, and every stage stops at its first failure. The retained
  history now holds the original run's page, regenerated byte for byte from its retained
  bundle. Its links are checked in the exported directory itself, and the original measured
  fingerprints are unchanged
  ([ADR-0188](docs/adr/0188-validate-kernel-receipts-as-the-kernel-does-and-restore-the-retained-history.md)).

- The performance laboratory's first package: a reviewed registry of the design's initial cases
  (`fixtures/performance/suite.toml`), closed versioned evidence contracts with generated
  schemas and golden fixtures, and `python3 scripts/performance/cli.py` `list`, `plan` and
  `compare`. `plan` resolves baselines and the measuring authority and freezes the seeded paired
  schedule; `compare` recomputes an exact `paired_median_tolerance_v2` verdict from retained
  evidence and refuses missing, duplicate or tampered records. Nothing executes a workload yet,
  and full plans stay unavailable until a calibrated activation exists
  ([ADR-0162](docs/adr/0162-freeze-performance-plans-and-judge-them-by-exact-paired-verdicts.md)).

- The performance laboratory's native probe: `crates/review-pipeline/examples/perf-probe.rs`
  times each library case's real production operation (canonical serialize and validate, CAS raw
  and typed reads, Git source capture of 100 and 10,000 files, cold and prewarmed projection of
  exactly 10,000 Task events, the current-plan check and first `TaskRuntime::new` at both issue
  #255 package sizes, and an advisory persistence round trip) on fixtures it generates through the
  product's own writers, with setup timed apart. Independent golden entries
  (`fixtures/performance/golden/native.json`) come from a reference generator that never runs the
  product, and `python3 scripts/performance/cli.py probe` and `judge` check each side against
  them. The registry is now `af.perf-suite/2`; its `/1` is refused. Nothing runs paired
  comparisons yet
  ([ADR-0163](docs/adr/0163-measure-native-workloads-through-a-public-api-probe-and-independent-golden-oracles.md)).

- The performance laboratory's `compare` now refuses evidence it used to pass: a missing advisory
  or sentinel record, a shard whose terminal record says failed or interrupted, records out of
  planned order, and builds whose recorded recipe settings or Cargo.lock differ from the frozen
  recipe and the digests `plan` now reads from each source's Git objects. A missed enabled budget
  fails a complete healthy case even when its interval is inconclusive. The plan, build and
  verdict contracts are now `af.perf-run/2`, `af.perf-builds/2` and `af.perf-verdict/2`, and their
  `/1` documents are refused. The required `lint` check now fails unless the laboratory's Python
  3.9 and 3.11+ legs succeed
  ([ADR-0162](docs/adr/0162-freeze-performance-plans-and-judge-them-by-exact-paired-verdicts.md)).

- The performance laboratory now writes the source capture and state projection fixtures once
  per side and shard through each side's own probe. Each writer's check is judged against its
  own golden entry before the fixture is sealed, and every sample copies it privately as
  untimed setup. How a recipe builds, its image included, is frozen in the plan's recipe
  identity (`cli.py plan --build-image` or `--trusted-host-build`), and a build never chooses
  another image. A `name@sha256:` image is compared by its full reference. The `review ledger`
  and `review report` oracles check every declared Finding and a findings summary consistent
  with them. The supervisor's host backstop covers a sample's setup as well as its child. The
  whole run is bounded by one execution start and total deadline, recorded when its build
  begins. The plan, build, shard, probe request, golden, CLI and registry contracts are now
  `af.perf-run/3`, `af.perf-builds/5`, `af.perf-shard/4`, `af.perf-probe-request/2`,
  `af.perf-golden/2`, `af.perf-cli/3` and `af.perf-suite/3`, and earlier versions are refused
  ([ADR-0170](docs/adr/0170-seed-native-fixtures-freeze-the-build-image-and-bound-the-run-by-one-deadline.md)).

- The performance laboratory no longer kills only a sample's supervisor when its backstop or
  the run's total deadline expires. The supervisor is sent SIGTERM and cancels the sample
  through the same supervision: a running child or setup is ended and verified gone, and a
  child not yet launched never is. A launch the deadline could not cancel in time is not made.
  When nothing confirms that a sample ended, the shard stops (`cleanup_uncertain`). It then
  keeps the sample's private scratch and the shard's seeds for recovery and names them in
  `shard.json`. A diagnostic `cli.py probe` keeps its scratch the same way. The run's total
  deadline now also bounds a shard's preflight: each Git read of the authority, the container
  runtime query and the scratch enforcement fill ends 30 s before it. A step the deadline ended
  refuses the shard as `run_deadline`, and no later step starts. The `task show` oracle now
  requires the Task history to be numbered exactly 0..9999, each once and in order, over the
  whole output, which the supervisor observes past any retained log. The supervisor request,
  supervisor result and CLI registry contracts are now `af.perf-supervisor-request/3`,
  `af.perf-supervisor-result/4` and `af.perf-cli/4`, and earlier versions are refused
  ([ADR-0171](docs/adr/0171-cancel-samples-through-their-supervisor-carry-the-deadline-through-preflight-and-observe-history-order.md)).

- The performance laboratory's native probe driver now refuses what it used to pass or damage:
  `cli.py judge` refuses a recorded request whose case, contract, parameters or repetitions
  differ from the registry, `probe` and `judge` refuse a golden document the reference generator
  does not derive, a persistence sample without exact `logical_bytes` fails, and an explicit
  `probe --timeout` outside 1 to 120 seconds launches nothing. The driver bounds a probe's
  stdout and stderr while reading them and kills and reaps the direct child on overflow or
  timeout; the probe removes `probe-work` only while it is the directory it created, and the
  state persistence sample refreshes its production lease immediately before its region
  ([ADR-0164](docs/adr/0164-judge-only-declared-probe-requests-against-a-reference-checked-golden.md)).

- The native performance probe no longer removes anything: it creates `probe-work` in the
  scratch it is given and leaves it for its caller. `cli.py probe` runs each sample in a private
  0700 namespace that it holds by a directory handle, below a `--scratch` parent owned by you or
  root and not writable by others unless sticky. It removes the namespace only through that
  handle, confirms the removal, and fails the sample when cleanup is not confirmed; it no longer
  ignores cleanup errors. A lease-bound sample is `lease_expired` only when the Store reports the
  lease expired or fenced. A SQLite, decoding or clock error keeps the operation's own failure,
  with both diagnostics. The state persistence sample finishes its Store reads before the lease
  refresh that starts its region
  ([ADR-0165](docs/adr/0165-own-probe-scratch-in-the-driver-and-take-lease-expiry-only-from-the-store.md)).

- The performance supervisor bounds every wait. If it cannot observe a child's exit without
  reaping it, it still enforces the deadline and cancellation and reports the exit as
  `unobserved` or reaped by polling, with no timed interval. A failed process enumeration, reap
  or kill makes the cleanup uncertain and keeps the original error; it is never `clean`. The
  shared `review_process::sample` refuses PID-namespace containment unless it runs as a
  namespace's PID 1. The supervisor result is now `af.perf-supervisor-result/2` and the
  capability report `af.perf-capabilities/2`. `cli.py capabilities --verify-scratch-enforcement`
  verifies a scratch bound only by the filesystem's own ENOSPC or EDQUOT after progress, with
  the filesystem then reporting itself full; I/O and permission errors, no progress, the fill's
  time bound and a failed cleanup refuse it. `cargo test --test perf_supervisor` builds the
  example it tests. On macOS, cache metadata normalization no longer goes through `/dev/fd`,
  whose lookup could fail intermittently when many processes ran at once
  ([ADR-0167](docs/adr/0167-bound-every-supervisor-wait-and-verify-only-what-was-observed.md)).

- The performance laboratory builds and supervises its samples. `cli.py build --plan run.json`
  builds a frozen plan's two products and one authority-built `perf-supervisor` from detached
  worktrees under `target/performance/<run>/`, using a credential-free private repository,
  locked offline builds and an allowlisted environment. It verifies each AF binary's embedded
  commit, overlays the authority probe from `fixtures/performance/adapters.toml` in fixed
  priority order, and writes `builds.json` (`af.perf-builds/3`) beside hashed, read-only
  artifacts. The supervisor times each child from launch to its observed exit, drains capped
  output, forwards termination signals and establishes descendant lifecycle. In a Linux sample
  container it is PID 1 and kills and verifies every escapee. `cli.py capabilities` reports what
  the host can run and why. `cli.py probe` now needs `--trusted-local`, runs under the
  supervisor, refuses spawning cases and removes its scratch only through verified tombstones.
  A failed sample keeps its original diagnostic ahead of a bounded cleanup note
  ([ADR-0166](docs/adr/0166-build-frozen-plans-and-supervise-samples-with-one-authority-instrument.md)).

- The performance laboratory's shards and scratch enforcement fills take one machine lock,
  `/tmp/af-perf-machine.lock`, before touching anything shared. It does not depend on `TMPDIR`
  or `HOME`, and is held until the shard's terminal record. `review ledger` and
  `review report` are now measured over a 10,000-event Campaign: each side's own
  `af review run` writes it, and that side's Findings Ledger writer tops it up. Large Task and
  Campaign state is written once per side and shard as a sealed seed. Every sample copies the
  seed privately, and a changed seed stops the shard. Linux recipes build in a pinned build
  image (`cli.py build --build-image`): no network, only the run's directories mounted, and the
  authority closure read-only. Host builds need an explicit `--trusted-host-build`. Every
  recipe, environment and case is executable where its host provides it; elsewhere the run
  refuses with the host's reason. The CLI registry, shard and build records are now
  `af.perf-cli/2`, `af.perf-shard/3` and `af.perf-builds/4`, and earlier versions are refused
  ([ADR-0169](docs/adr/0169-coordinate-a-machine-seed-each-side-once-and-build-linux-recipes-in-a-pinned-image.md)).

- The performance laboratory runs frozen plans. `cli.py run` executes exactly one shard of a
  plan from its verified build, in planned order with its start and end sentinels. Nothing is
  rebuilt, retried or reordered. Each binary is rehashed before each launch. Whatever happens,
  the shard writes a terminal `shard.json`; slots past a deadline stay unstarted, and a cleanup
  that is not confirmed stops it. `cli.py aggregate` imports shard bundles from other hosts and
  recomputes the verdict. `fixtures/performance/cli.toml` declares whole-CLI commands and
  independent oracles. They check each side's package version from its own Cargo.lock, help
  tokens, a captured Task, a `task run` whose check(`true`) is proved to have run, and exact
  counts over `task show --json` on 10,000 Task events. Each side writes its own fixtures in an
  untimed setup step. `review ledger` and `review report` stay unavailable until a Campaign
  fixture writer exists. Samples and shards are now `af.perf-sample/2` and `af.perf-shard/2`,
  recording identity, metric scopes, execution and host observations with reasons for every
  unknown. The supervisor's request and result are `/2` and `/3`, adding the setup step and
  whole-stream pattern counts. Earlier versions are refused. The local macOS environment runs
  discovery and nonspawning library cases as `partial_scope`; Linux environments stay
  unavailable until validated on a host with a verified scratch. A container sample now binds
  only its own `sample/` directory, never the scratch filesystem's root. A build refuses when
  the overlaid probe closure changes during a compile, and `cli.py build --zigbuild-bin` builds
  the musl shipping recipe with exactly its pinned cargo-zigbuild and Zig.
  `cargo test --test perf_supervisor` finds its target from cargo's own layout, so a precreated
  target directory works
  ([ADR-0168](docs/adr/0168-run-frozen-shards-with-whole-cli-oracles-and-only-a-per-sample-scratch.md)).

- The performance laboratory now bounds its work by absolute deadlines that a slow step cannot
  stretch. A scratch filesystem check fixes one deadline before its first step. A capacity
  refusal that arrives after the fill's bound no longer verifies the scratch. A fill still
  blocked at the deadline is abandoned, and its file is kept and named. A sample container is
  removed once, within one 60 s allowance that also ends by the run's deadline. A seed's
  directories are refused while they are read, as soon as they exceed the entry bound. Each
  HTTPS request of the archive collector, its redirects included, is refused at its deadline
  however slowly the server sends, with TLS verification unchanged. A cancellation admitted
  before a sample's launch now always prevents the spawn; one that arrives during it cancels the
  launched child. The supervisor's integration test runs its own copy of the example, so a
  parallel test's rebuild can no longer remove it mid-run
  ([ADR-0173](docs/adr/0173-own-the-supervisor-a-test-runs-and-bound-admission-collection-scratch-and-cancellation-by-absolute-deadlines.md)).

- The performance laboratory admits files a measured side wrote only through held, non-following
  descriptors, within declared entry, depth, logical-byte and deadline bounds checked before
  anything is read. A seed with a symlink is refused before any mode changes, and a sparse
  oversized file before it is read. A build output that is a symlink, lies under a symlinked
  directory or exceeds the artifact budget is never copied. An AF binary without its own commit
  is never published. A shard also fixes its run's deadline before it rehashes any artifact. The
  `task show` oracle now judges the whole output as one complete JSON document: the Task's
  identity, every history entry numbered 0..9999 in order and 9,997 lease renewals. Fractions,
  exponents, misplaced entries and unclosed documents fail, and equivalent whitespace and member
  order pass (`af.perf-supervisor-request/4`, `af.perf-supervisor-result/5`, `af.perf-cli/5`).
  `cli.py report` writes a run's self-contained offline report, its JSON and a job-summary table.
  `cli.py archive` keeps run evidence in a content-addressed filesystem archive with retention,
  pins, capacity health and a read-only Actions collector. `cli.py history` shows compatible
  history across runs
  ([ADR-0172](docs/adr/0172-admit-candidate-files-through-bounded-descriptors-and-report-archive-and-trend-runs-offline.md)).

- The performance laboratory's diagnostic child runs (`cli.py profile`) now run in the contained
  Linux mode: `--mode linux_container --image … --scratch-fs …` takes a shard's preflight, then
  runs every execution in its own sample container, with only the run's own directory of the
  verified disk-bounded scratch filesystem writable. Outputs staged there are admitted into the
  evidence. CLI cases are diagnosed through each side's own AF binary, each execution in a
  private HOME and XDG. A state read uses that side's own seed, and every command's whole
  output is judged by its oracle. Musl shipping diagnostic recipes sit beside the GNU and macOS
  ones. A supervised run whose stdout was truncated fails before any oracle, even when its
  retained prefix parses. A step whose files together outgrow the evidence room is cancelled
  and refused, with every byte it wrote kept and counted. A seed tree is admitted and sealed
  before its confined copy into each repetition. Each trace states its region's coverage, so a
  setup-only trace is never complete (`af.perf-profiles/4`,
  [ADR-0176](docs/adr/0176-diagnose-cli-cases-and-contained-linux-runs-and-bound-every-step-and-seed-before-it-is-used.md)).
  The `af` browser now flushes typed keys before it shows a finished command's exit line, so an
  Enter pressed as the line appears is never discarded.

- The performance laboratory's diagnostic child runs (`cli.py profile`) now run every tool and
  candidate as a request to the build's authority supervisor under the machine lock. The
  execution mode is explicit (`--mode`), recorded beside what the plan's environment declares,
  and the contained Linux mode is refused as not implemented. Each repetition of a profiled
  probe is a fresh execution of its image within one recording, and its message is judged as it
  arrives. Every file a tool or candidate wrote is admitted as a confined, bounded regular file
  before it is read. The byte usage recorded is the evidence's actual size, with an
  administrative reserve inside the cap. Lost events and potentially lost samples are decoded
  apart from the recording itself, and are unknown, never zero, when it cannot be decoded.
  Sanitized flamegraphs keep only the SVG namespace and a parsed safe CSS subset. Explicit zero
  bounds are refused (`af.perf-profiles/3`,
  [ADR-0175](docs/adr/0175-supervise-every-diagnostic-execution-admit-what-it-wrote-and-record-what-it-used.md)).

- `report --diagnostic` now admits a child run's views against the trusted renderer, not their
  hashes. The child page must be exactly the page drawn from its admitted profiles and traces.
  Each sanitized flamegraph must be what the sanitizer makes of its original, and each Perfetto
  export must be its trace's. The frozen child plan must carry the parent's sources, selectors
  and authority, and the profiles must name that plan's sources, recipe, capture bounds and
  cases. An inconsistent child, or one with active HTML or SVG, is refused, and no child bundle
  is rewritten. A dispatched `refs/heads/NAME` now resolves where the workflow's checkout
  fetched it, `refs/remotes/origin/NAME`, in the control step and the scheduler alike, and is
  refused as ambiguous when a local branch of that name disagrees
  ([ADR-0178](docs/adr/0178-admit-linked-diagnostic-views-by-their-renderer-and-read-dispatched-branches-where-the-checkout-fetched-them.md)).

- A diagnostic child's page now links and embeds only sanitized flamegraphs. inferno's original
  SVG, which may hold a script, stays archived byte for byte in the child bundle, named by path
  and hash but never linked. `report --diagnostic` now refuses a child whose selected cases are
  not the parent's workloads, whatever IDs they share. Each case must keep the parent case's
  parameters, seed, timing, cache, oracle and AF environment; only its pairs, rank, alpha,
  orders and shard may differ. The report also refuses a child whose profiles claim another
  recipe kind than its frozen plan states, or whose evidence is not of that kind. Children are
  classified by the plan's kind, never by a recipe ID. Diagnostic plans now freeze the recipe's
  kind, base recipe and tools (`af.perf-run/4`), and earlier plans are refused. The comparison
  fixtures commit only their golden verdicts and generate their run bundles at test time
  ([ADR-0179](docs/adr/0179-link-only-sanitized-views-and-bind-a-diagnostic-child-to-its-parent-workloads-and-frozen-recipe-kind.md)).

- The performance laboratory now runs continuously through `.github/workflows/performance.yml`:
  pull requests to `main`, pushes to `main`, a nightly schedule and explicit dispatch all use one
  planner, runner, comparator and report, every script running from the trusted control
  revision. Gate branches are skipped, pull requests run only on ephemeral hosted runners with
  read-only permissions and no secrets, and enforcement stays advisory; before an activation
  exists the full check is unavailable and an advisory control bootstrap runs, and a policy
  change adds both proposed-policy bootstraps (`af.perf-schedule/1`). One credential-free job
  builds each run once and packs it with its modes for verified shards (`af.perf-build-pack/1`);
  shards upload their evidence failed or not, and the aggregation keeps missing shards
  incomplete. The report links validated diagnostic child runs and its rerun command keeps the
  frozen configuration (`af.perf-report/2`). Diagnostic runs now keep the scratch of an execution
  whose end was not confirmed, and count a raw trace against the evidence room while it is
  written
  ([ADR-0177](docs/adr/0177-schedule-continuous-runs-from-trusted-control-and-move-builds-once-to-bounded-shards.md)).

### Added

- Integrate the performance laboratory with advisory PR, main, nightly and release comparisons,
  a stable final check, verified toolchain image provisioning and bounded continuous evidence
  collection. Enforcement remains disabled until hosted calibration establishes readiness.

- `af review show` escapes control characters in a missing Finding key before printing its error,
  so the key cannot split or restyle the stderr line (#298).

### Fixed

- Admit the pinned artifact action's flat single-download layout for performance shards and
  reports, retaining run/plan identity checks and missing-shard failures. Run benchmark CLI
  setup, samples and diagnostics with `AF_SELF_OFFLINE=1`, preventing a detached update check
  from invalidating otherwise completed fixture setup.

Reduce repeated performance-fixture setup by writing admitted authority Tasks once per side
and shard, then restoring a private copy with a cold validator and a fresh production lease
for every sample. Distribute the complete quick suite over sixteen schedules, four at a time,
with up to 25 sampling minutes per shard inside the unchanged 60-minute total limit.
Keep the pair counts, coverage, performance thresholds and per-sample limits unchanged. Require complete full-suite
bootstrap evidence before calibration; enforcement remains advisory.

Authority compatibility: committed `.af/` policy is unchanged. The performance authority,
authority probe contracts and staged protected-harness digest change; earlier calibration
evidence does not activate this harness.

Seed readers construct the cold production validator with a non-executing host; the full
execution host is captured by the seed writer. This removes unused per-sample setup while
keeping the timed Store checks and runtime construction unchanged. Reader contracts advance
to version 3, and earlier contracts are refused.

Make diagnostic seed-reuse and flamegraph tests request exactly three fresh executions, so
FIFO scheduling delays cannot change the exercised repetition count. Production capture
bounds and the separate recording-cap tests are unchanged.

- Calibrate each performance case against the CPU group observed by its paired shard,
  allowing a hosted trial to use different allowed CPUs across shards. Keep whole-trial
  acceptance and all thresholds unchanged; unknown hosts still invalidate the trial.
  Readiness records advance to version 6 and refuse earlier versions
  ([ADR-0194](docs/adr/0194-bind-calibration-to-each-cases-observed-shard-cpu-group.md)).

- Predeclare a seven-day hosted performance calibration cohort for 23–29 October 2026,
  with 20 A/A comparisons, 16 preparation runs and 40 slowdown trials. Freeze its authority,
  cases, pairs and six observed CPU/image groups before execution. Retain every original;
  trials require separately sealed parameters and enforcement remains advisory.

- Every pull request description states the lines the pull request adds per directory, in a
  `Lines added` block that `python3 scripts/pr-lines.py` prints: a title with the total and a
  table with one row per directory — its figure, and its share as a bar and a percentage (a
  file under a `tests` directory counts as tests, a root file under its own name, figures
  rounded past 1000) — and the `PR report` check renders the block again from the pull
  request's commits and refuses a description whose block is missing or differs
  ([ADR-0195](docs/adr/0195-state-the-lines-a-pull-request-adds-per-directory-and-check-them.md)).

Fix self-optimization economics projections so a later complete capture clears earlier
unavailable gaps for the same declared source. Still-unavailable sources, incomplete
recaptures, and newer failures remain visible; retained capture history and
execution accounting are preserved.

- A pull request to `main` labeled exactly `no-perf` is not measured by the `Performance`
  workflow: adding the label cancels the running measurement, removing it measures again, and
  the stable `Performance check` reports the exemption as `exempt (label no-perf), not
  measured`, never as a measured pass. Pushes to `main`, the nightly schedule, dispatches,
  calibration, release handoffs and reruns ignore the label. Agents apply it only to a pull
  request whose whole diff is plainly prose with no performance impact. A Remote Check
  mapping entry may list `no_perf_paths`; a gate pull request whose whole change from the
  Task's source lies in them gets the label, which af removes before a head update that no
  longer qualifies and never creates in the repository
  ([ADR-0196](docs/adr/0196-skip-pull-request-measurements-only-for-an-explicit-no-perf-label.md)).

- `af provider detect` finds the `claude` and `codex` CLIs (on `PATH`, then in the usual install
  directories) and every auth directory on the machine — the CLI variables, `~/.claude` and
  `~/.codex`, their sibling names, the registry and `--dir` — asks each logged-in-looking
  directory's CLI what `af provider status` asks, and prints the one command that registers it;
  `--apply` registers every logged-in directory through `af provider add`'s publication, `--json`
  prints `af/provider-detect@1`, and with nothing found it prints the install commands. A directory
  without a login marker is never handed to its CLI, in `detect` or `status`, so neither creates
  `~/.codex` any more. `af provider add` refuses a directory that is not logged in (exit 6) unless
  `--unverified`; `af provider setup` creates a missing `--auth-dir` only with `--login`; its lock
  moved to `$XDG_STATE_HOME/af/locks`; each status row names one `setup … --login` fix
  (`--verbose` adds the CLI's own login command); `af help providers` explains the order of first
  use; and the Codex private-host login accepts the device prompt of codex-cli releases after
  0.159.2 (#305) ([ADR-0206](docs/adr/0206-detect-provider-logins-and-register-them-through-add.md)).

- Task plan dependency reference checks reuse the validated typed CAS envelope, avoiding a
  repeated decode and identity validation while preserving lock checks, reference sets and
  existing errors ([ADR-0076](docs/adr/0076-decode-and-verify-typed-cas-reads-once.md)).

- An Attempt survives one failed call inside its own wall and token reservation
  ([ADR-0208](docs/adr/0208-recover-an-attempt-from-a-transient-provider-failure-and-a-reply-that-does-not-parse.md)):
  a typed reply that does not parse is read tolerantly and then re-asked once, with both replies
  kept and named (#283); Codex typed calls pass their reply contract as `--output-schema` (#33);
  a network, capacity, timeout or silent-exit failure is waited out and retried up to three
  times, each wait recorded as a `TaskProviderEvent@1` that `af task show` names while it lasts
  (#295); an identity probe that times out or answers malformed is re-probed instead of read as
  an account change, and a Provider CLI update with the same account passes (#289); a refused
  admission probe is sent once more in other words, and every admission is decided before any
  gate starts; a report draft is validated for shape before sealing and the author is
  re-dispatched with the validation (#167). The shipped reviewer and evaluator slots allow two
  Attempts, and `af task show` prints each failed node's cause and first line. A sealed report
  whose verification missed the plan deadline still cannot be verified later (#166).

- The first run says what to do next
  ([ADR-0210](docs/adr/0210-make-the-first-run-say-what-to-do-next.md)).
  `install.sh` ends with the next steps and the PATH line for your shell, takes
  `AF_INSTALL_CHANNEL=rc` (or `--rc`) for the newest pre-release, and names the `minisign` install
  line for your package manager. Bare `af` without a terminal prints first-run hints before its
  usage; at a terminal with no Provider registered it opens on the Providers pane, and the
  Settings pane says `absent  <- af onboard` for a repository without `.af/`. `af onboard` picks
  the runner from the Provider kinds you registered, prints a `providers` block with the
  `--provider` binding for every model Worker (`--probe` adds their login state), and says what
  happened when it cannot fetch a release's checksums. New `af doctor [--json]` (`af/doctor@1`)
  checks the binary, PATH, shell, updates, tools, Providers, storage and the repository,
  token-free. `af help start` and `af help concepts` are new topics, `af --help` lists the
  commands once in first-use order, every flag of every command is documented, and
  `af task output` writes to stdout without `--output`. `af self setup-shell` gains `--remove`
  and says what is left to do; `af self uninstall` names the completion files and man pages it
  leaves, and `--purge` removes them. The README Quickstart is four steps with a first Task.

- One Task state behind every rendering: `af task list`, `af task show`, `af task report` and the
  last line of `af task run` print the same `phase/outcome/cause` (`finished/gate_failed/check_failed`),
  in text and under `--json` (`state`), with the one command to run next (`next: af task run ID
  --retry-gate`); `af help task-states` and [docs/tasks.md](docs/tasks.md#task-states) list every
  phase, outcome and cause. A failed gate is `gate_failed`, never `changes_requested`, and
  `af task run`, `af task start --execute` and `af task explain` exit 5 for it, 6 for a Provider
  failure and 7 for an expired deadline, while `af task show`, `list`, `report`, `status` and
  `findings` exit 0 (`af help exit-codes`). The documents are new versions:
  `af/task-inspection@13`, `af/task-list@3` of `af/task-list-entry@3`, `af/task-report@2`,
  `af/task-collected-inspection@2` and `af/task-selection@3`; the previous ones are refused.
- `af task show ID --checks` (`af/task-checks@2` under `--json`) prints the gate's last check
  receipt with each check's failing and flaky tests and the end of its stderr; `af task list
  --json` rows carry `gate`, the run log names the failing tests after a failed gate, and
  `af task show` names each failed node's cause, first error line and diagnostic artifact.
- `af task list` prints a header row with ID, state, round, tokens, age and the next command's
  verb, and shows a delivery only once there is one.
- A refused plan prints its reason on stderr, and an infeasible one the smallest limits that fit,
  computed from the reserve each verification slot protects (issue #250); `af task plan --fit`
  plans with them and prints what it raised, and `--json` carries
  `planning_diagnostic.required_limits`.
- A Task file without `strategy` takes its kind's (`implement`: `reviewed`, `review`,
  `facts.standard`); planning the same file again shows the existing plan, and `af task plan
  --replace` re-plans an unstarted Task in place.
- A Task's wall clock starts at its first `af task run`, not at `plan`: the preview says
  `deadline starts when you run`, and the run prints the deadline in local time
  (`deadline 17:41:18 +03 (2 h 59 min from now)`).
- Not-found errors name the Task, the Store's path and the Tasks it holds; an unreadable Task file,
  a missing output port and Task state inside the repository name the path, the ports or the
  repository root.
- A non-zero exit always says why on stderr: `af task explain`, `af task refresh`, a plan
  decision and `af task run` of a Task that already finished end with the run log's last line,
  `Task ID: phase/outcome/cause; next: …`, on stderr beside their result on stdout.

- A review Pipeline may leave an `advisory` reviewer of the captured review policy unbound.
  `[review.reviewers]` can name a reviewer only some Pipelines run (the `uix` reviewer of
  `kernel/review-light`) while the stock `kernel/review-code` Pipelines still plan on the same
  policy; before, the review reduce refused any Pipeline that did not bind every reviewer. A
  bound reviewer with no runtime result is still missing evidence and the round stays
  incomplete; a `required` reviewer must still be bound. Compiled signatures carry the allowed
  names in a new optional `unbound_allowed` field that older plans read as empty.

- The gate reruns the tests that failed in its parallel run once each, alone, before it fails: a
  test that passes alone is printed `flaky:` and no longer fails the step; one that fails twice
  does, as before. More than 25 failed tests, or 15 minutes of reruns, fail with the whole list
  ([ADR-0205](docs/adr/0205-rerun-a-failed-test-alone-report-the-gate-and-retry-a-failed-gate-on-the-same-candidate.md)).
  `make test-repeat` (`scripts/nextest-gate.py --repeat N`) runs a selection N times in a row to
  prove a flake fixed.
- Every Task check records `af/TaskCheckReport@1` beside its receipt: the host's 1-minute load
  average at the check's start and end, its CPUs, and what the check wrote to `AF_CHECK_REPORT`
  (`af.check-report/1` lines: its steps by stage, its test threads, its failed and flaky tests).
  `af task show` and `af task run` print where a gate stopped, with its fix (a stale
  protected-harness pin names `python3 -I scripts/performance/cli.py harness-digest --write`),
  the flaky tests and the tests that failed twice, each on its own line.
- `af task run ID --retry-gate` runs a finished Task's failed gate again on the same sealed
  candidate, in a new check Attempt of the same round, under the confirmed plan, with nothing
  re-planned or re-admitted; the Task continues into review when the check passes. A Task that
  ended at a failed gate prints `next: af task run ID --retry-gate`. The Task log gains the event
  `TaskGateRetried@1`; a release before this one cannot read a log that holds it.
- A Task whose source Snapshot pins a Rust toolchain that its `[warm]` checks cannot resolve on
  this machine is refused before its plan is admitted, before any implementer Attempt, naming the
  code policy file and the field, instead of building cold after the implementer ran.
- Two `af task plan` into one Store no longer collide in the content store: every object is
  staged under a temporary name of its own and a lost race is retried (#159).
- The heavy review, starter repair, interrupted repair, source capture, concurrent pipes and TUI
  tests no longer fail under load, the gate's fixtures pass under umask 0077 and with Rust
  coreutils, the real Rust build finds `cc` through `CC` and `~/.local/bin`, the protected
  harness pin made in a Worker sandbox equals a checkout's, and `cargo test` without nextest no
  longer meets `Text file busy` (#121); the reflink cache materialization of #149 has its
  regression test.

- New Worker package `kernel/implementer-long` 1.0.0: `kernel/implementer` with a six-hour attempt wall
  (the stock package keeps three hours, which the stock Task limits are sized for). The GA polish
  campaign's `kernel/implementation-ux` 1.1.0 runs its implementer slot on it after two packages
  were killed at the three-hour wall under host load with nothing sealed.

- Help that runs and refusals that name the fix. Every example in every `--help` page and
  `af help <topic>` now runs as written in an onboarded repository, or says what it needs first
  with `# needs: …`; a test runs them all. `af review plan` refuses, at exit 1, a
  `--provider NODE=ID` whose Provider this machine has not registered or whose node is no model
  Worker of the pipeline, in the words `af review run` uses, and ends with a `next` line, the
  exact `af review run` command once the plan is ready. A repository without `.af/`, an unknown
  `--policy-rev`, a missing binding and an empty diff each say what to do next. Things af cannot
  find are said in one shape, `<Thing> <name> not found in <where>; <fix>`, and a malformed
  Task file names the field path and the shape it takes. `docs/README.md` gains a
  troubleshooting table of the messages people meet most.
- A Store names the af release that wrote it. Every Store records each release that opens it
  for writing (`af/store-writer@1`, beside the event log), so a release that cannot replay
  another release's Store, which it still refuses (ADR-0145), says `Store … was written by af
  <v> (this is af <w>); fix: AF_VERSION=<v> af …`; `af task list`, `af review campaigns`, the
  browser and `af storage` list such Stores in one row by release. A Store from before this
  release is named as an older release's.
- The canonical Document text escapes only what is Markdown markup where it stands, so paths and
  ordinary punctuation read as written; its payload is now `af.document/2`, and a Document of
  `af.document/1` is not read. `af task output --format markdown` writes the readable
  presentation of a Document or report; `--format canonical-markdown` writes the recorded bytes.
- `af provider list` and `af providers …` work, `af review tui` points at the browser, `af
  provider doctor` shows only its own flags and requires `--campaign`, `af self --help` leads
  with `status` and `update`, `af review --help` groups its commands by a Campaign's life, and
  `af onboard --help` reads as four steps for a person. The roots af keeps state under are
  resolved once, so a home under a symlink (macOS `/tmp`) no longer prints `skipped … is a
  symlink`, and a path `af storage` cannot measure is a note of the new `af storage --verbose`
  rather than a warning after every run. Human text shows sizes, durations and local times in
  units; `--json` keeps the raw figures.

- The release check cannot stall: `curl` runs with `--connect-timeout 5 --max-time 30` (its
  retries within the limit), `gh` under a 30 s deadline, and af ends a client that outlives
  them. The cache is `af/self-check@3`: it records the last attempt and why it failed, which
  `af self status` prints (`last check: <time> · last attempt <time> failed: <reason>`); a check
  that has held `latest.lock` for over an hour counts as none and is reported with `rm <lock>`.
  `af self status` schedules a due check itself, `af self status --refresh` runs it at once, and
  `--json` prints `af/self-status@1`. A pre-release af asks for pre-releases whatever the channel
  and hears `latest stable X · latest pre-release Y (you run R: af self update --rc)`; a release
  older than the running one is never shown as simply `latest`. `af self update --check` honours
  `AF_SELF_OFFLINE` (`offline: check skipped`, exit 0) and says the anonymous route's HTTP status
  or curl error before any `gh auth login` hint; neither it nor `install.sh` needs `gh` for a
  public repository ([docs/self-management.md](../docs/self-management.md)).
- The Storage Budget keeps what it ate before: the newest warm key of a project checked in the
  last 7 days is never evicted, nor a key a check holds; caches go before telemetry and records;
  a finished Task younger than `[storage] keep_days` or behind a delivered Workspace stays; a
  Store with a live writer lease is judged in use before the sweep plans; a Project Store another
  release wrote is never collected, with or without Workspaces (#302). The default `[storage]
  max_bytes` is `"auto"`: 20 GiB, or 40 GiB when the cache volume has more than 100 GiB free, and
  `af storage` and the run say once when a warm key does not fit the budget, with the budget that
  does.
- A Task command prints one sweep line, `storage: freed 1.2 GiB (2 warm keys)`, instead of every
  `af storage:` removal; `af task run --verbose` and `af task start --execute --verbose` print
  them all. `insufficient_disk` names the volume by mount point and type with both numbers and
  the way out (`/tmp (tmpfs): 1.9 GiB … free, floor 10.0 GiB …; the sandbox root is /tmp; set
  TMPDIR or [storage] sandbox_root to a volume with room`); `[storage] sandbox_root` and
  `build_cache_root` move sandboxes and warm keys, and the floor measures those volumes.
- The Rust toolchain mapping is configured: `[task] rust_toolchain_policy` in the user's
  configuration or a project's `.af/af.toml`, with `AF_TASK_RUST_TOOLCHAIN_POLICY_FILE` as the
  override, and `af config show --origin` names where it came from. `af self optimize --execute`
  runs under the interrupt watcher like every Task-running command (#158). `make prereqs` checks a
  contributor's machine, one line per tool with its install command, and changes nothing (#161).

- A Task whose `af task run` died mid-Attempt (a lid closed on battery, SIGTERM, a reboot, a
  killed process, a lost lease) resumes with `af task run TASK_ID`: the lost Attempt is settled
  as abandoned, charged only the usage its Provider reported (never its reservation, which goes
  back to the Task's budget), and its node is dispatched again without using one of its
  Attempts, once per node unless its slot declares `recovery_attempts` (`af.pipeline/3`, compiled
  as `af.compiled-task/2`). SIGINT and SIGTERM settle the interrupted Attempt the same way, so the
  advertised resume now runs the node again. The resume's first line says which node runs again,
  or `cannot continue Task X: node N lost its writer 2 times (recovery allowance 1); fix: …`
  with exit 1; a dead run's lease is waited out with a line saying so instead of refused
  ([ADR-0209](docs/adr/0209-recover-a-lost-or-interrupted-attempt-without-charging-its-reservation.md)).
- The writer lease is 60 s, renewed by its own heartbeat thread once a third has passed; a writer
  that loses it stops its Workers at once and says `lost its writer lease (writer_lost: …)` with
  the Store's observed time and the lease's expiry. On macOS `af task run` and
  `af task start --execute` hold a power assertion (`caffeinate -i -s -w`) while they run, and
  `af task run --verbose` says so.
- An interrupted Task's state reads `abandoned/cancelled/writer_lost` (or `host_cancelled`) with
  `next: af task run TASK_ID`, or `af task start --file TASK_FILE` once a node used up its
  recovery allowance, and `af task show` adds `why: node N stopped at T`. The refusal `Task reservation is not
  dispatchable` names the guard that fired and its numbers (`reservation 40 > remaining 129`).
- The performance laboratory follows the production lease: its `product_constraints` and golden
  constants say `task_lease_ms = 60000`, its probe takes the 60 s lease, and the protected
  harness digest is re-pinned.

- A Task that ended at a failed gate is `finished/gate_failed/CAUSE`: `af task run` (gate retry
  included), `af task start --execute` and `af task explain` exit 5 for it, while `af task show`,
  `list`, `report`, `status` and `findings` exit 0 once they read the Store (`af help exit-codes`),
  and its one `next:` line is `af task run ID --retry-gate` only when the kernel would run that
  gate again on the same candidate; otherwise it is `af task show ID --checks` (ADR-0205).
  `af task show ID --json` carries the gate's check reports (`gate.check_reports`, each check node's latest `af/TaskCheckReport@1`) and its retries
  (`gate.retries`, every `TaskGateRetried@1`) in `af/task-inspection@13`; `af task report` counts
  each `af task run ID --retry-gate` as a run of the Task and an `af task refresh` as none. The
  run log's last line on stderr, the Task's state and next command, now comes after what the
  stale sandbox sweep and the Storage Budget sweep that end a run print.

Validation runs the performance laboratory once on the latest stable Python, with required
Tomli/tomllib parity and fail-closed propagation to the required lint check. Other validation
jobs select the same latest-stable policy before running Python and Make commands.

This repository opts into distinct-model Worker independence under the owner-approved policy,
allowing one Codex Personal account with explicit Sol implementation, Astra correctness/evaluation
and Terra bug review bindings. Engine defaults and generic catalog Provider defaults are unchanged;
fresh sessions, distinct packages, role-scoped inputs, required checks/review and exact-plan
approval remain required. Different models do not establish different accounts (ADR-0198).

`af provider disable ID --for 2d` now suspends a registered Provider on this machine until an exact
wall-clock expiry; `af provider enable ID` restores it immediately. Positive durations accept
seconds, minutes, hours and days up to 30 days. Separate private versioned state leaves registry
v1 unchanged, survives restarts and refuses new probes and Task private sends while disabled.
Status JSON advances to `af/provider-status@3` with expiry and the enable action. Already-running
calls may finish, and older pinned releases do not honor suspension. Provider documentation also
explains how the trusted independence knobs retain model diversity or restore strict principal
separation without a general bypass.

- `af self --help` lists `status` with a one-line summary that no longer wraps into a phantom
  `release` command; `af self status --help` keeps the full description. The examples of `af
  provider add --help`, `af task run --help` and `af task show --help` that need existing state
  now say what they need (`# needs: …`), as every other help example does. `af provider doctor`
  keeps `--campaign NAME` required: its admission evidence belongs to a Campaign that `af review
  run --campaign` reuses.

Provider disable now preserves long registered IDs within the existing 64 KiB aggregate state
bound, and `af provider enable ID` can clear a retained disable entry after registry removal to
recover the 32-entry capacity. Unknown IDs and unsafe or malformed state still fail closed;
updates remain private, atomic and token-free. Command, status and refusal diagnostics show the
exact expiry as a UTC calendar date and time while persisted Unix seconds and nanoseconds stay
unchanged. Provider documentation now correctly describes `distinct_providers` as comparing
adapter families, preserving the existing trusted principal/model policy knobs.

Admit an explicitly configured 90-minute check Attempt without changing the 60-minute explicit
per-process cap, aggregate multiplication or configured defaults. Provider disable schema fixtures
now resolve through the runtime workspace root. Copied Command-worker catalogs explicitly use
package independence while asserting production model diversity, and Project collection failures
report raw exit status and Unix signal. Telemetry corpus facts query a private database/WAL copy
to avoid native SQLite's sidecar-free read-only failure while preserving the measured index and
committed WAL rows. Provider suspension retains its private sidecar, exact
expiry, long-ID lifecycle, orphan cleanup and pre-invocation checks.

- A warm check layer is reused by content, not by modification times: af records, per Cargo
  package, the content each layer last built and stamps only the packages whose content differs,
  so a crate another Snapshot compiled can no longer be linked (#266) and unchanged crates keep
  their build. A check that finds the layer busy waits for it until its deadline, saying every
  minute whom it waits for (`[warm] clone_when_busy = true` builds in a private copy instead), and
  the Storage Budget never evicts a layer a check holds. `[warm] build_wall_ms` gives the build
  its own deadline, ending at the gate's `build` step, so `check_wall_ms` is left for the tests; a
  layer evicted under a running build is named as the cause. An `offline = true` check runs with
  no network from the layer's `npm_cache`, its `npm_packages` pinned by SHA-256 and filled once;
  this repository's markdownlint gate now runs that way (#230). Sealing leaves out the generated
  files a Worker's runs left (`__pycache__/`, `*.pyc`, `/target/`, `node_modules/`, the tree's
  `.gitignore` and `.af/seal-ignore`), lists them in `af.seal-ignored/1`, and refuses a FIFO,
  socket or device file by name (#160). `af task show --checks` prints each check's layer, lock,
  source groups and phases; its `--json` document is now `af/task-checks@2`
  ([ADR-0207](docs/adr/0207-key-warm-check-layers-by-content-lock-them-split-the-build-deadline-and-seal-without-generated-files.md)).

- The agent loop's verbs
  ([ADR-0211](docs/adr/0211-give-the-agent-loop-its-verbs-and-deliver-a-verified-verification.md)):
  `af task findings ID [--round N]` prints a review round's findings per reviewer — severity,
  confidence, title, location, evidence and fix, grouped by severity — and the evaluator's
  verdict (`af/task-findings@1`); `af task diff ID` prints a candidate's change as `git diff`
  would, touching no worktree (`af/task-diff@1`); `af task materialize ID --into DIR` makes a
  worktree's tracked tree equal to a Task's candidate, refusing uncommitted changes without
  `--force` and an unverified candidate without `--allow-unverified` (`af/task-materialized@1`).
- `af task run ID --detach` runs a Task in the background and returns with its pid and its log,
  `runs/<ID>-<N>.log` in the Store (`af/task-detached@1`); `af task wait ID [--timeout S]` blocks
  until the Task settles and exits with its code (124 on timeout); `af task status ID` prints one
  line now (`af/task-status@1`); `af task cancel ID` stops the run its lease names, by its
  recorded pid only, records who asked, and leaves the Task `abandoned/cancelled/host_cancelled`
  and resumable (`af/task-cancelled@1`). Every run records its process in `runs/<ID>-<N>.json`.
- `af task run` prints one stderr line per node that starts or finishes, with the elapsed time
  and the tokens so far, and a heartbeat every 5 minutes (`--quiet` keeps them back); its last
  stderr line is the state and the next command in text as under `--json`.
- A verified `verification` Task of another Task's candidate delivers that candidate on the
  other Task's source, recording both Tasks (`af/TaskDeliveryProof@1`); `af task deliver`'s
  other refusals name `af task materialize`.
- `af task report IDS… --pr-body [--template FILE]` prints the whole pull request description,
  the report and the `scripts/pr-lines.py` block spliced into the template, which
  `scripts/check-pr-report.py` accepts; `af help agents` and [docs/agents.md](docs/agents.md)
  walk the loop.

Stabilize Provider disable verification fixtures by waiting for the complete project TUI frame,
scheduling heavy starter repair exclusively under the existing realtime nextest policy, and
using the existing debug-only fixed Store clock for the telemetry-level invariance comparison.
Guarded measurement failures now include bounded nested Task inspection, invocation, feedback
and diagnostic artifacts with their exact scenario. Preserve all Provider behavior, checks,
assertions, internal budgets and the approved 90-minute whole-check allowance.

Run targeted starter repair exclusively within the existing CI nextest realtime override,
alongside heavy starter repair, preserving its five-second Workers, 15-second lease and every
assertion. Captured-admission accounting/replay failures now report debug and raw Unix exit
status and the Unix signal while retaining exact exit-code checks; the earlier signal remains
unknown. Preserve Provider disable behavior, the authorized gate-local four-thread command,
all gate targets and internal budgets, and the approved 90-minute whole-check allowance.

- `af task run NEW --from TASK [--round N] [--goal FILE]` plans a new Task from a finished
  reviewed Task: its source is the candidate that review round reviewed, not the base, and its
  implementer receives the round's reviewer findings and the evaluator's verdict as one
  `af/TaskReviewFindings@1` document on the Pipeline's optional `findings` input; nothing is pasted into
  the goal. A Task file says the same with `"continue": {"task": "TASK", "round": N}`. `af task
  show` prints `continues TASK round N`, `--json` carries `continues` in
  `af/task-inspection@13` (`@12` is no longer written or read), and `af task report` names it in
  the row
  ([ADR-0212](docs/adr/0212-continue-a-task-from-its-reviewed-candidate-and-give-judging-workers-the-base.md)).
- The kernel's `kernel/implementer` and `kernel/implementer-long` take the optional `findings`
  input and list each finding by ID as `fixed`, `disputed` or `out of scope`;
  `kernel/implementation-reviewed`, `kernel/implementation-ux` and `kernel/review-light` declare
  it, re-pinned in `.af/task-catalog.toml`.
- Every reviewer, evaluator and verifier gets the tree before the change read-only at `../base`
  and `../diff-subject.json` (`af/diff-subject@1`, each changed path with its digest on each
  side). The base is a sealed candidate's parent or a bound tree's; a Task file may name it with
  `"base": {"commit": "SHA"}`.
- A Task file needs only `task_id`, `kind` and `goal`: `[task.defaults]` of `.af/af.toml` supplies
  `limits`, `pipeline` and `fallback`, and `af task plan` prints what came from it. `context`
  names files the Worker reads first and `.af/rules.md` holds standing rules; both are listed at
  the end of the Worker's requirements with the digest of the bytes the Task captured. `af help
  task-file` describes the shape.

- The browser shows review Campaigns and every Task Store. Bare `af` gains a `campaigns/` folder
  that lists every review Campaign on the machine: the default Campaign root, the Store a plain
  `af review run` keeps for each repository under `review/local/`, and every `--state` Store
  and `--state-root` directory `stores.toml` records. Each row shows the Campaign's newest
  Round, its state, its verdict, what it spent, when its Store was last written, and its
  reviewer nodes as chips. The rows update once a second while a Round is open. Opening a
  Campaign shows its Ledger by reviewer. Enter on a row puts the matching `af review report`,
  `ledger`, `show` or `run --restart-round` command on the `:` line. The `tasks/` folder also
  lists every `--state` Task Store the registry records, each under its path, and `:state DIR`
  adds one for the session; `r` and `D` name such a Store with `--state`. `?` opens a help
  overlay naming the panes, the keys and `: <af command>`, so backward search is now `/` then
  `N`. While no key comes, the status line takes turns with `? help - : run a command - q
  quit`. An ambient Provider says how it got there and how to make it go: through
  `CLAUDE_CONFIG_DIR` or `CODEX_HOME`, or the CLI's default directory, with the
  `af provider add` command that registers it. Stores other releases wrote are one row in both
  panes. `af review campaigns` text is now a table in 100 columns (Campaign, Round, state,
  verdict, tokens, wall, last update); `--format json` is unchanged.

- The documentation index names what the merged packages added: the `docs/README.md` row for
  `tasks.md` lists Task states, resuming an interrupted run, retrying a failed gate, continuing a
  reviewed Task and warm checks (`af help task-states`, `af help task-file`), and
  `docs/task-execution.md` gains a contracts row for continuing a reviewed Task
  ([ADR-0212](docs/adr/0212-continue-a-task-from-its-reviewed-candidate-and-give-judging-workers-the-base.md))
  and links `af/task-collected-inspection@2`, the version af writes. The release notes of the
  one-outcome state model and the gate evidence name `af/task-inspection@13` and
  `af/task-checks@2`, the versions this release prints.

- The Storage Budget keeps every Task a delivered Workspace was made from. The delivery records the
  Task ID as data in a new Project Store event, `WorkspaceDelivered@1`, so the protection holds
  when the label was suffixed because the Task ID was taken. Every Project Store is read for this
  without the discovery ceiling. While one cannot be read, a sweep collects no finished Task and
  names that Project Store. A campaign whose writer leases cannot be read is in use for the sweep
  and `af review gc`
  ([ADR-0158](../docs/adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)).
- `af storage --json` prints `af/storage@5`. Its `volumes` name each root the free-disk floor
  measures (`sandbox`, `cache`, `build_cache`) with its volume, `free_bytes`, `below_floor` and
  `next_action`. Its `unreadable_store` entries carry the `writer_release` and the `next_action`
  from the Store's provenance. A version-1 `stores.toml` is replaced by the first write that
  meets it, said once, instead of a warning on every run.
- `af self update --check --rc` on the stable channel records the pre-release only as
  `latest_prerelease`, and status keeps naming `af self update --rc`. A failed explicit check is
  recorded as the last attempt with its cause. `af self status --json` prints `af/self-status@2`,
  with `check_lock` and `next_action` (`rm <lock>` for a stalled check). The update row of
  `af doctor` warns of a failed or stalled check with the same fix. On macOS its storage row warns
  when Spotlight indexes the warm build cache, the warm Workspaces or the sandbox root, and
  [docs/README.md](../docs/README.md#macos-spotlight-and-gatekeeper) gives the exclusion.
- `af provider detect` prints `af/provider-detect@2`. Each auth probe waits 10 seconds at most,
  and an unknown login carries `auth_cause` and `auth_detail`. A directory that cannot be listed
  is probed by its marker names. An unreadable registry makes every row's `registration`
  `unknown`, and `--apply` refuses it with exit 1. `--apply` checks a registered row again under
  the registry lock, and leaves a login whose CLI is off `PATH` unregistered with the PATH line
  (exit 4). A conflict names `conflict_with` and suggests the retry with a free ID. The closing
  `next:` line follows the outcome, and `--kind claude` gives no Codex advice
  ([ADR-0206](../docs/adr/0206-detect-provider-logins-and-register-them-through-add.md)).
- `af provider status --json` prints `af/provider-status@3`, with `found_unregistered` and
  `next_action`. `af doctor` and `af onboard` list the same directories from the same scan. A
  quota window without a reset time says `Claude does not report when this window resets`
  (`reset_reported: false`). The browser's ambient row now says that unsetting `CODEX_HOME` lists
  `~/.codex` instead, rather than that it stops the listing.
- A Claude reply that is the account's usage-limit refusal now says `the Claude account's usage
  limit is reached; it resets at <time>` (cause `provider_capacity`). It no longer reports the
  internal model-bound error. `make prereqs` reports rust missing when the pinned toolchain lacks
  `clippy` or `rustfmt`, with the `rustup component add` command. Its report wraps at 100 columns
  and spells `$HOME` and `$TMPDIR` short.

- A failed gate names `af task run ID --retry-gate` only when the kernel would run it: a Task
  whose budget leaves no Attempt for a new check, whose plan approval expired or whose deadline
  passed names `af task show ID --checks` instead, and `--retry-gate` refuses it with the reason
  and `af task plan --file TASK_FILE --fit`. A failed paid Worker that ran beside the gate, with
  no edge to it, refuses the retry too (`a paid node ran beside its failed gate`).
- While a gate retry is pending, `af task show --json` keeps the `gate` object, with the checks
  of the receipt the retry superseded and the pending retry under `retries`.
- An Attempt abandoned by SIGTERM or by a lost writer is charged the usage its Provider reported,
  incomplete counters included, never its reservation; the rest returns to the Task's budget
  ([ADR-0209](docs/adr/0209-recover-a-lost-or-interrupted-attempt-without-charging-its-reservation.md)).
  An Attempt its own answer or failure ended still keeps the reservation floor.
- An interrupted `af task run` whose node used up its recovery allowance names `af task start
  --file TASK_FILE`, the next command `af task show` names, instead of a resume that refuses.
  Under `af task run --verbose` the resume line comes first and the power assertion line after
  it, each wrapped at 100 columns.
- A verification Task delivers another Task's candidate only when its output is the very
  Snapshot it verified; another Snapshot with the same tree is refused
  ([ADR-0211](docs/adr/0211-give-the-agent-loop-its-verbs-and-deliver-a-verified-verification.md)).
- A judging Worker that restores write permission on `../base` or `../diff-subject.json` and
  changes them has its Attempt refused at seal, naming the path
  ([ADR-0212](docs/adr/0212-continue-a-task-from-its-reviewed-candidate-and-give-judging-workers-the-base.md)).
- A Task Worker that misses its wall is named by its slot (`implementer did not answer within
  …`), not as a reviewer. A check line whose warm directory was evicted ends `; the next check
  runs cold`. The deadline refusal lists each node on the longest path as `1 × wall`, the
  verification reserve, their total and the Task's wall.
- Concurrent content-store writers never replace an object another one already published; the
  existing object is verified and kept. A sandboxed macOS check whose `sysctl` lookup is refused
  reads the load average through `uptime`. The gate's own preflight gives its child builds a
  private `TMPDIR`.

- A usage error under `--json` is the one `af/error@1` document `af help json` promises, with
  clap's message, `exit_code` 2 and `cause: usage`, beside clap's own lines on stderr; `--help`
  and `--version` stay what they are. `af/error@1` now has a schema (`schemas/error-v1.json`), and
  a refusal af classifies adds typed fields a script branches on: `cause`, `next_action` and
  `details`. A node past its recovery allowance is `recovery_exhausted` with the node, how often
  it was abandoned and its allowance; a zero `limits.wall_ms` is `task_file_invalid` naming the
  file and field instead of `--timeout-secs`; an unreadable `--goal` file is `input_unreadable`
  and says how to fix it.
- Every next command af prints for a Task carries the `--repo`, `--state` or `--workspace` the
  command was given, as typed: the `next:` lines of `af task show`, `run` and `list`, the
  `state.next_action` of every `--json` document but `af task report`'s, the preview's approve and
  `Details` commands (no more "use the same selectors" line), a refused plan's `--fit` command and
  a recovery refusal's fix. Run as printed, each acts on the same Store; under the default Store
  nothing is added.
- A refused plan is `af/task-selection@3` (version 2 is refused): it adds `error`, `exit_code` and
  `next_action`, the `--fit` command for an infeasible plan. A refused `af task refresh` says why
  on stderr, and under `--json` is one `af/error@1` with `cause: refresh_refused`, exit 4.
- `af review plan --json` carries `next_action`, the command its text prints, or null; its text
  wraps at the terminal's width, prose under its label and a long command continued with a
  backslash between its arguments. `af task list` moves each row's next command to an indented
  line of its own when the table is wider than the terminal.
- Every `--help` page and `af help` topic fits 100 columns, and every example fits 80: a note
  that did not now sits on its own `#` line above its command. `af task --help` names `run
  --from`, and `af task report --help` counts a gate retry's lease as active time.
- The human Markdown of a Document or report escapes a line's first word only where it could
  open a block, so `-foo`, `+1` and `!wow` read as written; the canonical `af.document/2` bytes
  are unchanged.

- `af task run --detach` no longer claims a run it did not see start: its document is now
  `af/task-detached@2` with `admitted` and `next_action`, and a run that neither took the Task
  nor admitted its plan within 2 minutes exits 4 with `admitted: false` and `af task status ID`
  next
  ([ADR-0211](docs/adr/0211-give-the-agent-loop-its-verbs-and-deliver-a-verified-verification.md)).
- A second `af task cancel` of one run reports the first request, its requester and time, and
  waits for the same stop instead of signalling again. `af task status` names the run that holds
  the Task's lease and prints the next command on its own indented lines, broken between its
  arguments, within 100 columns (the terminal's width when narrower). `af task run` prints a
  `started` line for every node, the kernel's own (`seal`, `check`, `review.reduce`, `accept`)
  included, before its `finished` or `failed` line.
- `af task report --pr-body` exits 1, naming `--base REF`, when the checkout's
  `scripts/pr-lines.py` cannot print its lines added block, instead of printing a body the pull
  request check refuses; the new `--base REF` is passed to the script. `af task report` warns on
  stderr when two Tasks' candidates add the same `docs/adr/NNNN-*.md` number, naming both.
- `af task findings --round N` and a continued Task's `af/TaskReviewFindings@1` are built by one
  function and carry the same findings; a refused `--round` of a Task without a review round
  ends with the Task's next command.
- A Store gets this release's writer marker in the transaction of its first appended event, never
  at an open: a Store another release wrote and this one refused stays named by that release, and
  a marker that cannot be written fails the append. The summary of Stores several releases wrote
  names one `AF_VERSION=…` command per release instead of the newest for all, within 100 columns.
- The browser's Campaigns pane reads the Stores every 5 seconds while no Round is open, so a new
  Campaign appears without a key; shows a Campaign Store it cannot look at as an error naming the
  path; shows an open Round's own reviewer chips, none before its first Attempt, and a node's
  latest Attempt by its start, not its ID. Two unavailable registered Task Stores are two rows.
  `af review campaigns --state-root R` with no Campaign names
  `af review run --campaign NAME --state R/NAME`, within 100 columns.

- A failed gate's next command is the one the retry eligibility chooses, with the Store
  selectors the command was given: `af task show ID --checks --state DIR` when the kernel would
  refuse `--retry-gate` (no Attempt left, deadline passed, a failed paid node beside the gate),
  `af task run ID --retry-gate --state DIR` when it would run it. The message of a run stopped by
  SIGINT or SIGTERM and of one whose writer lease was lost now name their `af task run ID` or `af
  task start --file TASK_FILE` with the `--repo`, `--state` or `--workspace` it was given, the
  same command `af task show` names. `af help json` lists `af/task-detached@2`, the version af
  prints, among the documents that carry the Task's `state`. A Store path wider than the
  terminal keeps a line of its own in a printed command, alone or with its `--state`; it is never
  broken.

- `af provider detect` recognizes the default Claude context `af provider status` accepts, a
  `~/.claude` with no marker inside it and a regular `~/.claude.json` beside it: both commands ask
  one predicate, so detect lists it (marker `~/.claude.json`), probes it and `--apply` registers
  it as `claude-main`, and status probes the registered Provider instead of calling it
  `not_probed`. `af provider detect --json` prints `af/provider-detect@3`
  (`schemas/provider-detect-v3.json`; versions 1 and 2 are neither printed nor read), whose next
  actions are typed fields: `install`, one `{kind, command, docs}` per kind whose CLI was not
  found, and `next_action`, the scan to run again with its own `--kind`, `--dir`, `--id` and
  `--all` when no CLI was found
  ([ADR-0206](docs/adr/0206-detect-provider-logins-and-register-them-through-add.md),
  amended).
- `af task findings ID --round N` shows round N's own evaluator verdict, the one the Task log
  recorded after that round, instead of the last one the current execution holds, and a
  continuation (`af task run NEW --from TASK --round N`) hands its implementer that verdict, not
  the verdict of another round that reviewed the same Snapshot.
- `af task report --pr-body` refuses a lines added block that `scripts/pr-lines.py` printed
  and `scripts/check-pr-report.py` would refuse, with exit 1 and a message naming what is
  missing. A whole block is the begin marker, then the title `**Lines added: <figure>**`, the
  header `| Directory | Added | Share |`, its separator and at least one directory row, each
  directory once, or `**Lines added: none**` alone, then the end marker; `af task report --help`
  and `docs/tasks.md` say the same.
- `af help start` binds its review command to the Providers registered on this machine, as
  `af onboard` binds them, and prints `PROVIDER` with the reason when none is registered; the
  README shows the placeholder form and says that `af onboard` prints the exact command.
  `af help agents` teaches `af task run NEW_ID --from TASK_ID [--round N]` for another round,
  keeping the hand-made source binding only as the form that carries no findings.
- `af doctor`'s rows fit 100 columns, or the terminal's width when narrower (at least 60): a long
  detail or path continues on indented lines, broken after a `/` and never cut short, and each
  fix command stays whole on its line or is broken between its arguments.
- `af task report --pr-body` accepts only a lines added block that `scripts/pr-lines.py`'s own
  parser reads back: the title, then the table header, its separator and at least one row, each
  directory once, or `**Lines added: none**` alone. A title without its table is refused with
  exit 1, naming what follows the title, instead of printing a body `scripts/check-pr-report.py`
  refuses.
- A continuation from an earlier review round (`af task run NEW --from TASK --round N`) records
  the provenance of that round's own candidate: its source origin names the `af/TaskOutput@1`
  record that published the candidate, not TASK's result when the result holds a later Snapshot.
  A round whose candidate no recorded output holds is refused with `af/error@1`, and binding a
  source refuses any reference whose output holds a Snapshot other than the bound one
  ([ADR-0212](docs/adr/0212-continue-a-task-from-its-reviewed-candidate-and-give-judging-workers-the-base.md),
  amended).
- `af doctor`'s fixes are commands a shell runs as given, and what a command cannot say moves to a
  new hint: `af doctor --json` prints `af/doctor@2` (`schemas/doctor-v2.json`; version 1 is
  neither printed nor read), each check with `fix` and `hint`, and the text prints a `hint:` line
  under the fix. The shell check names the shell `$SHELL` names (`af self setup-shell --shell zsh
  --write`), or `--shell SHELL` with the choices in its hint; the project check's fix is `af
  onboard --repo PATH`, its hint says it is a token-free preview; the PATH fix is the line for
  the shell `$SHELL` names, its hint where it belongs. A problem no single command fixes (no
  known package manager, Spotlight indexing, an unreadable lock) has a null `fix` and a hint that
  says what to do ([ADR-0210](docs/adr/0210-make-the-first-run-say-what-to-do-next.md), amended).
- `af doctor`'s PATH fix runs in the user's own shell and keeps the directory literal: `export
  PATH='DIR':"$PATH"` for bash, zsh and sh (a `'` written `'\''`), `fish_add_path 'DIR'` for
  fish, `set paths = ['DIR' $@paths]` for elvish and `$env:PATH = 'DIR' +
  [IO.Path]::PathSeparator + $env:PATH` for pwsh, each in that shell's single quotes, so a `$`,
  `"`, backquote or `$(…)` in the directory is never expanded when the line is pasted. Another
  shell, or a directory with a `:` or a control character, gets a null `fix` and a hint naming
  the directory. `af self setup-shell --write` writes completions and man pages and leaves PATH
  alone, so it is never the PATH fix.
- `af doctor` offers a fix only when running it can clear the check, never when the error the
  check reported would stop it. A `.af/` that does not validate (`af onboard` would stop on it),
  a machine `config.toml` that does not load (`af config show`, `af self` and `af storage` would
  stop on it) and an unreadable Provider registry have a null `fix` and a hint naming the file,
  the parse error's line and `af doctor` (with `--repo PATH` for the project) to check again;
  another check's fix that would run one of those commands moves into its hint, after the file
  to correct first. A `.af/` that does not validate is shown by its error's first line.
- Binding a continuation's source checks the referenced output's artifact, not only its port: the
  `af/SourceTree@1` the port names must hold the Snapshot the port names, and the bound one, or
  the binding is refused with `af/error@1` and nothing is recorded.
- The pseudo-terminal test helpers pass the test process's `TMPDIR` (and, for `af provider
  detect`'s, the fixture's home and XDG directories) to the child they start after clearing its
  environment, so the tests pass in a sandbox whose `TMPDIR` is private.

Reconcile the Provider disable feature with current repository authority: preserve upstream
ADRs 0196–0198, renumber the feature decisions to 0199–0203 and update their references. Keep
the experiment, report and remote-twin planning fixtures under distinct-model policy, retaining
isolated Provider probes, exact Worker identities and admission reservations; cover the
Command-only policy helper separately on a disposable catalog (ADR-0204). Provider disable,
status and registry contracts, the approved ninety-minute check allowance, all internal budgets
and required checks remain unchanged.

### Fixed

- `install.sh` no longer stops with `SHELL: parameter not set` where `$SHELL` is unset (containers,
  CI runners, cron). It prints the generic PATH line instead of a shell-specific one.

## [0.12.0-rc.5] - 2026-10-21

### Authority compatibility

Committed .af/ policy keeps working as is relative to 0.12.0-rc.4; no authority migration is required. Every existing pipeline stays `af.pipeline/1`; only a pipeline that declares a Project Brief root port is `af.pipeline/2`, pinned like any new pipeline by `af onboard --refresh-lock`. Machine state needs no hand edit: `$XDG_STATE_HOME/af/stores.toml` is now version 2, and a version-1 file is refused with its way out (delete it; Stores register again as commands use them); `af storage --json` is `af/storage@3` and a Survey record is `af/ProjectSurvey@2`, their superseded versions refused; telemetry records under `$XDG_STATE_HOME/af/telemetry/` at level `spans` unless the machine's `[telemetry]` table sets `level = "off"`, and nothing leaves the machine unless an OTLP sink is configured.

### Changes

- release: v0.12.0-rc.4 (#269)
- fix: reject explicit zero unknown usage in collected tasks (#273)
- fix: reject PR report content hidden by HTML, comments and code (#275)
- fix: preserve copyable preview commands for maximum-length task IDs (#274)
- fix(tui): preserve error reasons for paths with spaces (#276)
- docs: align setup help with current CLI behavior (#277)
- ci: push the release pin with a deploy key that bypasses main's ruleset (#281)
- docs: record the 0.12.0-rc.2 Task startup profile from issue #255 (#282)
- Telemetry P1: the review-telemetry crate, levels, index and status (#286)
- fix: check for updates in headless and JSON commands (#285)
- Project: identity, Workspaces, Surveys and their collection (#291)

- A `task_collected` tombstone (`af/TaskCollected@1`) that spells `unknown_usage_attempts: 0`
  is now refused on admission, event validation and replay, as its schema already refused it;
  a tombstone without the field still reads as no unknown usage, and written bytes are
  unchanged ([#194](https://github.com/PakhomovAlexander/afactory/issues/194)).

- `af task start` and `af task explain` no longer wrap a suggested `af task run` action or
  `Details` hint inside a Task ID. With a 128-character Task ID, the copied command keeps every
  shell token, the exact `--confirm-plan` ID and a valid `\` continuation. Prose rows still wrap at
  96 columns, and command rows are still sanitized
  ([ADR-0149](docs/adr/0149-never-wrap-a-suggested-command-inside-a-shell-token.md)).

- The `PR report` check no longer accepts an `af task report` block GitHub does not render as
  the report: a block wrapped in a raw HTML block (`<pre>`, `<script>`, `<style>` or
  `<textarea>`, indented or not, closed or left open), whose markers are its text, and a
  pipeline line or round table, between visible markers, that sits in a code block, inside an
  HTML block, which a fence inside it does not end before its blank line, inside an HTML
  comment, or inside the quoted attribute value of a tag an HTML block leaves open, or a
  pipeline line that starts inside a code span opened on a paragraph line above it. A comment
  stays hidden from its `<!--`, in an HTML block or spanning the lines of a paragraph, across
  blank lines to the first `-->` of raw HTML. A raw block ends at the closing tag of any of the
  four names, a `<pre>` nested in another HTML block opens none, and a `<!--` in an attribute
  value, a code span or escaped hides nothing, as GitHub renders them; so do steps or a Task cell
  in a code span. The block-level tags that interrupt a paragraph are GitHub's: `<source>` is
  one, `<search>` is not (issue #193,
  [ADR-0142](docs/adr/0142-carry-the-af-task-report-in-every-pull-request.md)).

- `af` browser: `:scope project` from a long start outside any repository and `:cd` into a
  repository whose configuration file does not parse now keep their reason visible on the
  status line at 80 columns. Before, a path with spaces could hide the reason. The error carries
  the exact span of the path it names, so a path with spaces is shortened from the left as one
  path. The error text is unchanged, and a message that fits is unchanged (#232,
  [ADR-0150](docs/adr/0150-name-the-path-a-status-line-error-carries.md)).

- Setup help and guides now describe what the CLI does. `af onboard --help` and the generated
  `.af/README.md` say that `--refresh-lock` re-pins every route and oversized-policy pipeline as
  well as the selected one, with their Workers, and drops stale pins. The Task prerequisites say
  that `install.sh` checks the release signature only when `minisign` is on `PATH`, apart from a
  checksum-only install. The preflight guide separates a successful empty-Diff `af review plan`
  from the `af review run` refusal and the helper's `empty_intended_diff` conflict. The
  shared-catalog guide lists all eight installed Task-kind profiles. `af catalog --help` and its
  `--destination` flags say the destination must be an absent, safe project-relative path. No
  behaviour changes.

- `af project`: a repository now has one Project identity, derived from its root commits and never
  from a path or a remote URL, with a Project Store under `$XDG_STATE_HOME/af/project/`. Its
  checkouts are Workspaces, each with its own Task Store, Task files and bindings file. `af
  project show` and `af project workspaces` print them (`--json`: `af/project@1`,
  `af/project-workspaces@1`). `af project workspace new LABEL` makes a worktree, a branch and a
  Workspace directory without a commit, filling the worktree the way `af task deliver` does, so no
  checkout, filter or hook of the repository runs; it refuses a `--path` inside the checkout,
  another Workspace or af's state (exit 2) and a `--from` commit of another history before it
  makes anything, and undoes what it made when a later step fails, deleting only what it can
  prove it made: the worktree directory its own `create_dir` made, only while it keeps that
  identity, every entry in it, an empty directory as much as a file, is a path of the captured
  commit equal in kind, mode and content or a directory above one holding nothing else, its
  `.git` is absent or names this add's entry and the index the add wrote is unchanged, otherwise
  keeping the worktree and naming the first differing path; only the parent directories it
  created itself, each only while it is still that directory by device and inode, a replacement
  at its path being left and reported; administrative entries whose `gitdir` names its
  worktree; the branch only while
  it still holds the commit it was created at and no kept worktree is on it. Every other new
  entry is reported as left behind with one fixed recovery line, also when the undo's final check
  fails, and `git worktree prune` never runs. `workspace add PATH` adopts an existing checkout,
  and `workspace remove LABEL` unregisters one and never removes a Store; `--delete-worktree`
  removes a worktree only when its index and its files both equal its commit, the index through
  delivery's cached-index comparison and the files through the committed capture rather than
  `git worktree remove`, so no clean filter runs and a staged or unmerged entry is refused. It
  goes by identity, never by name: before it moves anything it writes a machine-local removal
  record in the Project Store (`removals/<workspace id>.toml`) holding the checkout path, the
  device and inode of the checkout and of its administrative entry, the container it makes for
  each and the step each reached; it claims each directory into a container it creates
  exclusively beside it (mode 0700, through that container's own descriptor, never over a taken
  name), judges the checkout there through descriptors without following a link, deletes only
  what it claimed and then the container with `rmdir`. A replacement at the checkout's path is
  kept and reported, a container holding anything else keeps it and is reported with the first
  such path, and a directory merely named like a container is reported and never touched. An
  interrupted or failed removal says where what is left remains, keeps the Workspace registered
  and is finished by the same command from its record, which unregisters the Workspace exactly
  once. The rerun never takes a recorded step as proof: whatever the step, it first checks the
  administrative entry now, opened without following a link and read only while its device and
  inode are the ones the record holds, so another directory put at its path is a replacement,
  reported and never read; while the entry is replaced or locked or its `gitdir` names another
  checkout it touches nothing, a checkout already in its container staying there, reported by
  its claim name, and a failed check never deletes the removal record, so the next run goes by
  the recorded identities rather than inspecting afresh; then it checks that step's
  precondition on the file system, so a checkout moved back out of its container is claimed and
  judged again and a replacement at its path is kept, and an entry is claimed or deleted only
  while its `gitdir` names the checkout and it holds no `locked`, whatever the step; an entry that
  is locked, names another checkout or lacks its `gitdir` stays where it is, reported, and so does
  the Workspace's registration, as while an entry's `gitdir` cannot be read; a plain `workspace
  remove` is refused meanwhile. Automatic Workspace labels follow one stated rule within 128 bytes. `af
  onboard --apply`, `af task plan|start`, `af review run` and `af project` register the Project
  and the checkout lazily (`af task plan|start` before resolving `--workspace`), refuse a shallow
  clone with `git fetch --unshallow`, and never change a command's result; every git process they
  start runs supervised under a deadline. `af task deliver` registers the worktree it makes.
  `--workspace LABEL` on every `af task` command that takes `--state` selects a Workspace's Store
  and bindings. `af storage --json` is now `af/storage@2`, with the entry kind `project_store`,
  and `$XDG_STATE_HOME/af/stores.toml` is version 2: a version-1 file is refused until it is
  deleted, and Stores register again as commands use them
  ([ADR-0158](docs/adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)).
- PJ1b close-out: this branch did not have it yet, so it is added here. Every `*-moved` step of
  `af project workspace remove --delete-worktree` checks its original path: stopped after
  `entry-moved` (or `checkout-moved`), a directory found at the entry's (or checkout's) original
  path is a replacement that stops the removal, the recorded directory staying in its container,
  nothing deleted and the Workspace registered, reported as `a new administrative entry appeared
  at <path> since this removal moved the recorded one; clear it or move the recorded entry back,
  then run the command again`; cleared or moved back, the same command finishes
  (`a_directory_at_the_original_path_after_any_moved_step_stops_the_removal`,
  [ADR-0158](docs/adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)
  clause 5).
- Second close-out: a rerun of `af project workspace remove --delete-worktree` checks the
  administrative entry as its recorded step needs. Identity, `gitdir` and lock are checked before
  a live checkout or entry is claimed or deleted; an entry whose deletion is recorded resumes in
  its container without the `gitdir` that deletion may have removed; and one gone from its
  container and its path, or recorded deleted, advances to done once its recorded container is
  verified. So a crash right after the entry's unlink, part way through its deletion or after its
  container's removal finishes on the rerun and unregisters the Workspace once, also beside a new
  entry another add made at its path, which is kept
  (`a_rerun_after_the_entrys_unlink_or_part_of_its_deletion_finishes_beside_a_new_entry`, and the
  stop points `entry-unlinked`, `entry-partial`, `entry-rmdir`, `checkout-unlinked` and
  `checkout-rmdir` of
  `an_interrupted_removal_is_recorded_by_identity_and_a_rerun_finishes_it_unregistering_once`).
  Every identity the removal records carries the directory's birth time beside its device and
  inode, since ext4 hands a freed inode number to the next directory at once: the removal record
  is `version = 2` and a version-1 record is refused, an identity at the same inode born later is
  refused, and a file system that reports no birth time refuses the removal with nothing changed
  (`a_file_system_without_birth_time_refuses_a_removal_and_changes_nothing`); the undo of
  `workspace new` compares the same identities. The Project ADR is renumbered ADR-0158, after
  the numbers main took
  ([ADR-0158](docs/adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)
  clause 5).
- Third close-out, Workspace removal: a completed `--delete-worktree` removal record now outlives
  the Workspace's unregistration and is deleted only after `WorkspaceRemoved@1` is appended and
  its paths dropped. A crash before the unregistration, or after it and before the record's
  deletion, is finished by the rerun from the record, never by inspecting the path again, so a
  clean worktree created at the same path since is left untouched and exactly one
  `WorkspaceRemoved@1` is recorded; registering that path again settles the finished record first
  (`a_completed_removal_record_outlives_the_unregistration_and_a_replacement_survives_the_retry`)
  ([ADR-0158](docs/adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)
  clause 5).

- `af task output --format human-markdown` writes a readable presentation of a Document or
  report for a person: its sections with lists and examples, sources and citations, ordinary
  punctuation and non-ASCII text as written, the Task's result in plain words
  (`accepted`, `changes requested`, `incomplete`) and the reviewer's summary when an exactly
  matching receipt exists, recorded under the Task revision's own plan, verifier policy and
  source Manifest, and whose verifier received any captured sources; stale evidence refuses the
  export. Its closing note names only the checks and review that actually judged the canonical
  report. It is derived from the draft that renders exactly to the recorded report and is never
  recorded or reviewed itself. Authored Markdown, HTML and links stay text; an authored example
  keeps a fence line indented four columns, or padded by a no-break or other non-ASCII space,
  as content. Only ASCII spaces and tabs are layout: a no-break, em or ideographic space stays
  as written in prose, lists, headings and after the indentation of an indented example. A
  captured source's link opens exactly its captured URL: a query such as `?q=&copy;` is never
  decoded to `©`.
  `--format markdown` and `--format json` are unchanged
  ([ADR-0151](docs/adr/0151-export-a-human-presentation-of-a-report-beside-its-canonical-markdown.md)).

- Telemetry, first package: a new leaf crate, `review-telemetry`, records what `af` does in its
  own store under `$XDG_STATE_HOME/af/telemetry/`, never in a Task or Campaign Store, and the
  kernel never reads it. The machine-only `[telemetry]` table (`level` = `off`, `metrics`,
  `spans` or `content`, and its bounds; `AF_TELEMETRY__<KEY>`) is ignored and reported in a
  repository's `.af/af.toml`, and `af help telemetry` documents it. `af telemetry status` and
  `af telemetry reindex` (`--json`: `af/telemetry-status@1`, `af/telemetry-reindex@1`) show and
  rebuild the store; `status` accounts every byte beneath it, a path it does not recognize
  under an `unrecognized` entry it never reads or removes, and rechecks each registered
  directory's overlap, `unknown` when the Store registry cannot be read. The credential rules for Provider-authored text moved into the crate
  unchanged, with key-aware JSON redaction added; only a kernel identity in an identity position
  escapes them, and `status` re-reads a sealed segment changed under its name. No command records
  spans yet
  ([ADR-0153](docs/adr/0153-record-telemetry-in-its-own-store-and-never-let-it-steer.md)).

- `af project survey|refresh|history`: the token-free Surveyor measures a Project's head into a
  Survey, `af/ProjectSurvey@2` in the Project Store, with the sections identity, tree, history,
  contributors, decisions, vocabulary and checks, every number decimal text, shares basis points
  rounded down (`3333` for one third of three), and each section complete, partial or unavailable
  with the bound it reached. A complete Survey is reused only while its survey key is unchanged (the
  head commit, the digest of one bounded `for-each-ref` observation of `refs/heads` and `refs/tags`,
  which also yields `history`'s tags and branches, the policy digest and Surveyor version 8), taken
  from the record; replay binds every `SurveyRecorded@1` to its record, or a collected Survey's to
  its tombstone, which copies every identity field of the record (head, refs, cutoff, completeness,
  policy, Surveyor version and previous Survey) once the event was verified against it, and `af
  project history`, `af project survey` with and without `--section` and `af project refresh` refuse
  a mismatched event, an older one included, naming its sequence and field, before any of its fields
  is used. The fold refuses before it reads: a record of an uncollected Survey that af cannot read
  back, gone or corrupt, refuses replay naming the event's sequence, the Survey and the read error
  and none of the event's other fields, and collection refuses and reports a Survey whose event
  disagrees with its record. `unchanged:` names the key in one line; a new tag or branch, a policy
  change or a partial newest Survey records a new one, and `af project refresh --force` records one
  regardless. It reads the head only through supervised git plumbing, the history from objects alone
  in a private bare repository attached to the object database (so untracked or `.git/info`
  attributes, local configuration and diff drivers change no count), every stream as it arrives and
  no record past 64 KiB, under one absolute `[survey] max_wall_ms` deadline that starts before
  `rev-parse`, covers the survey key (a key not computed in time records `SurveyFailed@1`, and so
  does every other way a refresh of a registered Project stops without a Survey: a newest Survey
  that does not replay, a record the Project Store cannot take, a deadline before `rev-parse`
  answered, whose head one more one-second `rev-parse` names), bounds every git process at the
  lesser of its own limit and the time left (its process group ended at the deadline, a silent git
  included), and is checked at every item of every stream, every declaration and every match of
  every pattern list, `[survey.languages]` included, and after every section's finishing step, so a
  slow section stops partial, never late and complete. The Tree Digest comes from a digest-only path
  equal to the committed capture's digest: no blob written to any CAS, at most 16 MiB of manifest
  buffering and 256 MiB of temporary manifest data, and absent with `deadline`, `max_record_bytes`,
  `manifest_bytes` or `temp_bytes`, never the digest of a part; its spilled runs live in an
  `af-tree-digest-<pid>-*` directory that the crash sweep of sandboxes and check runtimes reaps
  under the same liveness and preservation rules, and every refresh sweeps a killed one's first,
  before it decides to reuse a Survey, and again after its Tree Digest on every way out, within its
  deadline and never touching a live process's directory. A Survey is published through a
  pending-publication entry beside the Project Store's lock (`af/survey-pending@1`, at most 4 KiB:
  the Survey ID and its length, written and synced before any byte enters the CAS, then the device
  and inode of the file at the Survey's CAS name, recorded and synced once the bytes are durable
  there and before the event), cleared only once `SurveyRecorded@1` committed, so a crash between
  the record and its event leaves the entry, which collection counts and recovers, and the next
  refresh of the same bytes finishes it; debug builds stop at both crash points
  (`AF_TEST_SURVEY_STOP_BEFORE_IDENTITY`, `AF_TEST_SURVEY_STOP_BEFORE_EVENT`). A complete Survey is
  byte-identical for the same head, refs, policy, Surveyor and git versions, cutoff and previous
  Survey, and one that is not complete records where it stopped (`stopped`: the section, the item
  index, the commit or path, the reason), which `af project survey` prints. The history walk
  includes merges with `--diff-merges=off`, so a merge counts as a commit and a merge with no churn,
  and reads `git log -z` in NUL-separated fields with the commit ID repeated, so an author name or
  subject holding 0x1f is read whole and a record that does not parse, or a log that ends before its
  last record's NUL, stops the walk with `malformed_record` naming its commit, never a guessed
  identity, never complete history and never `SurveyFailed@1`; a malformed first record leaves
  `history` and `contributors` partial with zero counts, naming the head, and both sections name the
  record that stopped the walk by its ordinal (`stopped_record`, the one after the commits counted),
  a record git is still writing being awaited until its own terminators and only the stream's end
  cutting one. A gitlink is one file of zero bytes and lines, language `other`, never fetched or
  opened, and left out of the Tree Digest as the committed Manifest leaves it. `max_paths`,
  `max_entries` and `max_survey_bytes` are ceilings a layer may only lower, every pattern list holds
  at most 64 patterns, the history walk tracks at most `max_paths` paths, and every list is ranked
  before `max_entries` cuts it with `seen` and a reason, while display strings are cut to 256 bytes
  and marked `truncated` and identity strings stay exact. Every `[survey]` pattern uses the one
  grammar of `.af/af.toml` (brackets literal, `?` one byte), a decision's status and date come from
  its `**Status:**` or `Status:` line alone (the first status named, `amended` a flag, the first
  date that is a day of the calendar), terms are listed by name, `[survey.languages]` patterns give
  each file one language, the bytewise-first ahead of the built-in map, checks come from
  `.af/code-policy.toml` and every `.af/pipelines/*.toml` as `<source>:<name>` with the eight listed
  toolchain files, and the measurement policy is stated. Contributors carry a `key` they are grouped
  and ranked by beside their bounded display `name`, and are split into human and agent-assisted
  commits, each counted once; an author email is never stored, and an author name carrying an email
  address, blank or holding a control character anywhere in the whole name is `h:` and the hash of
  the name under both identity policies. `af project survey --section NAME` picks sections of the
  text; with `--json`, which prints the complete record, it is usage error 2. `af onboard --apply`
  records the first Survey without changing its own exit code, and `af project show --json` stays
  `af/project@1`
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md)).
- PJ2 round 9 re-verified round 8, which had no code review, item by item: (i) a log that ends
  inside a record is `malformed_record`, partial with the counts before it and zero counts for the
  first record, `unavailable` kept for a walk that never ran: fixed, adding the record's ordinal and
  the stated, tested difference between a record still being written and a cut one
  (`a_record_git_is_still_writing_is_awaited_and_only_the_streams_end_cuts_it`,
  `a_log_stream_cut_before_its_final_nul_is_partial_history_naming_the_cut_commit`); (ii) the spill
  sweep on every refresh, before and after the Tree Digest, sparing a live Surveyor's directory:
  fixed, the sweep after the digest was missing
  (`the_spill_sweep_runs_after_the_tree_digest_on_every_way_out`); (iii) a gitlink as one file of
  zero bytes and lines in `files_without_lines`, language `other`, never fetched or opened:
  complete, its fixture now also proving no `cat-file` asks for the target
  (`a_gitlink_is_one_file_of_no_bytes_or_lines_never_fetched_and_digests_as_the_manifest`); (iv)
  `previous_survey_id` and the partial stopping point as reproducibility inputs: complete
  (`forced_refreshes_at_one_cutoff_differ_only_in_the_chain_and_a_partial_one_in_where_it_stopped`);
  (v) the ceilings: `max_paths` complete
  (`the_fixed_maxima_cut_with_their_reasons_and_identity_strings_stay_exact`,
  `a_historical_commit_over_max_paths_leaves_history_partial_and_the_survey_recorded`), the 64 KiB
  `max_record_bytes` fixed with its missing end-to-end fixture
  (`every_streamed_record_over_64_kib_stops_at_max_record_bytes`), while the discovery ceilings and
  the activity CAS-read budget belong to the `activity` section, which is PJ5's and not on this
  branch, so neither was found complete nor fixed here and ADR-0159 clause 12 states them for PJ5;
  (vi) every persisted shape at its version with its schema and parity fixture: complete, every
  Survey shape still unreleased at `@1` (this round's `stopped_record` changes
  `af/ProjectSurvey@1`'s schema and parity in the same change) and Surveyor version 8 so no earlier
  build's record is reused. The writer's publication order was fixed too: the CAS made durable
  before the identity, every entry write's directory synced, the identity only of a regular file of
  the record's length, the 4 KiB bound and the second stop
  (`the_writers_pending_entry_is_what_collection_reads_at_either_crash_point`), and every early stop
  now records `SurveyFailed@1` (`every_refresh_that_stops_without_a_survey_records_its_failure`).
- PJ2 close-out, the writer: the Survey record is `af/ProjectSurvey@2`, since round 9 added
  `stopped_record` to `@1` without a new version; `ProjectSurveyV2`, its schema
  (`schemas/project-survey-v2.json`) and parity fixtures replace `@1`, whose schema is gone, and
  the label `af/ProjectSurvey@1` is refused by type with ADR-0145's message
  (`the_superseded_survey_label_is_refused_by_type_and_schema`). A record of it already in a
  Project Store is never deleted for its version: `af project history` lists it by ID and time as
  `unreadable: superseded version` (`--json` is now `af/project-history@2` for that entry),
  `af project show` says so, `af project survey` refuses it naming the version, and a refresh
  never reuses it (`a_superseded_survey_record_is_listed_unreadable_kept_and_never_reused`). A
  refresh tries `project.lock` only until its `max_wall_ms` deadline and stops with the bounded
  failure `store_locked`, recorded while the holder still holds the lock
  (`a_held_project_store_lock_stops_a_refresh_with_store_locked_within_its_deadline`). A retry of
  a Survey whose pending entry already names an object keeps that identity and goes on only while
  its CAS name holds that object, so a retry whose CAS write fails leaves the entry naming the
  first object for collection to reclaim
  (`a_retry_whose_put_fails_keeps_the_first_objects_identity_for_collection`), and the writer
  refuses a `pending-surveys` that is a symbolic link or no directory of the Store, naming it and
  writing nothing through it
  (`a_pending_directory_replaced_by_a_link_refuses_the_refresh_and_nothing_is_written_outside`)
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md) clause
  15).
- Second close-out, the writer: a Survey's bytes are staged in the writer's own
  `pending-surveys/<64 hex>.object`, its identity recorded in the pending entry, and only then
  renamed to its CAS name, never over a taken name, so nothing is ever at a CAS name no entry
  describes and every state between has its recovery: a refresh stopped before the identity
  (`AF_TEST_SURVEY_STOP_BEFORE_IDENTITY`) leaves staged bytes and an empty CAS name, one stopped
  after it (the new `AF_TEST_SURVEY_STOP_BEFORE_LINK`) an entry naming the staged object, and the
  next refresh of the same bytes finishes either
  (`the_writers_pending_entry_is_what_collection_reads_at_either_crash_point`). The entry is now
  `af/survey-pending@2` (`schemas/project-survey-pending-v2.json`), whose `object` carries the
  birth time `born_unix_ns` beside device and inode, since ext4 hands a freed inode number to the
  next file at once; `@1` is refused naming its recovery, and a file system that reports no birth
  time refuses the publication. The Surveys ADR is renumbered ADR-0159, after the numbers main
  took
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md) clause
  2).

- Surveys join the Storage Budget: every Survey is an `af storage` entry of kind `survey` with its
  allocated CAS bytes, last used at its cutoff (`af/storage@3`, `af/storage-prune@2`; the
  superseded `af/storage@2` schema is gone and both earlier versions are refused, while the Task
  sweep record keeps its kinds and counts a Survey's removal without listing it). An explicit `af
  storage prune --apply`, or the sweep after a run when `[storage] auto_gc = true`, collects the
  Surveys of each Project beyond the newest `[storage] keep_surveys` (50,
  `AF_STORAGE__KEEP_SURVEYS`), oldest first and idle at least `keep_days`, and the budget may
  take any Survey, oldest first, while af is over `max_bytes`; neither takes the newest complete
  Survey, one the Project Store's lock holds or one used within the hour, and `af project
  refresh` collects nothing. Collection appends a `SurveyCollected@1`
  tombstone with the Survey's head, cutoff, completeness and tree and history totals before it
  deletes the record. A sweep plans once over one inventory snapshot: `af storage prune` prints
  that plan, every removal in order with the bytes it frees, its rule (`recovery`, `collection`,
  `keep_surveys`, `budget`) and the total after it, and under `left` what it leaves (`held`,
  `foreign`, `oversize`, `unreadable_name`, `too_deep`, `unmeasurable`); `--apply` runs the same plan entry by
  entry, keeps an entry of any kind whose removal failed (the lock lost, what it names replaced
  or gone since the inventory, an I/O error) in its place as `outcome` `failed: <reason>` with
  nothing freed and the running total unchanged instead of choosing again, while a deletion that
  stopped part way, a failed final `rmdir` included, reports the bytes that actually left the disk,
  accounted from the removal's own start (what the directory held immediately before anything was
  unlinked less what its claim still holds), and so stops where its preview stops, a pending recovery's bytes
  counted once and its totals what af then holds. A directory nested deeper than the removal
  walk's 128 levels is left `too_deep` by preview and apply alike and listed in use by `af
  storage`. The claims dead processes left (`.af-removing-*`) and the containers of dead passes
  are in that one inventory, `claim` entries under `recovery` that the preview and the applied
  sweep list alike with the same bytes, a container that held a moved record planned after it,
  and nothing is removed beside the plan; every one is an `af storage` entry of kind `claim`,
  `state` `abandoned`, with its measured bytes, so the listing's claims are the preview's claim
  recoveries, and its bytes are counted once: in its kinds and total as the preview counts it,
  or, for a claim inside a Project Store, in the Store's bytes, the claim saying so with
  `counted_in`, while one the inventory
  cannot measure is left `too_deep` or `unmeasurable` with no bytes and never touched. A registration whose path holds no Store is dropped by the plan
  (`registry_dropped`, the same in preview and apply), after the inventory reached its parent's
  claims, so a registered Store a dead process renamed into its claim is recovered alike by
  both. Each uncollected Survey's `SurveyRecorded@1` is verified against its record once, in the
  Project Store's one read, and the plan and the inventory read only what that verified: an event
  whose cutoff its record disproves is never the Survey's last use, and the Survey is refused and
  kept. A Survey's record is measured once by device, inode and bytes, and one replaced between
  inventory and the plan is `refused (replaced since inventory)` and never adopted. A record is reached and read only through directory descriptors that follow no link, and
  deleted inside a container each job creates for itself, `cas/removing/<pass-id>/` (mode 0700, a
  fresh random ID), where it is stated again relative to the container just before the unlink, so
  only the inode found before the tombstone is deleted and a replacement is refused, put back,
  and the Survey reported `refused (replaced during collection)`; the next sweep collects it. The
  next sweep also settles a dead pass's container the same way: a file that took a collected
  Survey's CAS name after its record was moved, or that holds bytes other than the record's, is
  `foreign`, listed with its bytes, never counted as the Survey's and never deleted; once a
  Survey's record has left the CAS the Project Store's `settled.json`
  (`af/ProjectSurveysSettled@1`) says so, so a byte-identical file at its name stays `foreign`
  sweep after sweep, and a settlement whose directory sync fails puts the earlier record back and
  deletes nothing, for the next sweep to retry. A crash between a Survey's bytes and its
  `SurveyRecorded@1` leaves the writer's pending-publication entry
  (`pending-surveys/<64 hex>.json`, `af/survey-pending@1`) that `af storage` counts as a Survey
  `pending` and recovery settles: cleared when the event committed, otherwise only the object it
  describes (device, inode and length, checked again under the lock, `skipped: object changed`
  otherwise) is reclaimed, the entry cleared only once that object is gone, so a reclamation
  interrupted inside its pass's container is finished by the next sweep, never left `foreign`;
  any object nothing names is `foreign`; and a
  leftover whose name, or whose container's name, is not UTF-8 is walked with its raw name, listed
  `unreadable_name` (its `--json` path percent-encoded) and left with its container. A CAS prefix directory replaced by a symbolic link
  refuses its Survey, which is reported and keeps its record and its place in the log; the
  Surveyor, the reader of a Survey and collection share one 1 MiB ceiling, and a record over it is
  left as `oversize` with its size, while a corrupt record within it is collected with an
  `unreadable` tombstone in place of its totals and its bytes freed, shown as `collected
  (unreadable)` by the sweep and `af project history`; one the file system will not let af read
  is refused and left as it was. The preview and the sweep decide `held` by one predicate,
  `project.lock` taken as the sweep takes it: the Surveys of a Project Store a refresh or a plan
  holds, or whose lock af cannot open (`lock unavailable: <error>`), are left `held` with the
  same reason by both, and nothing is collected. `af project history` marks a collected Survey
  `collected` from its tombstone, and `af project survey` says that a collected newest Survey was
  collected and names `af project refresh`. `.af/af.toml` patterns, the routes' and the
  Surveyor's alike, now match by dynamic programming with the same grammar, `?` one byte of the
  canonical encoded spelling, so a match costs at most (pattern length + 1) × (path length + 1)
  cells and `*a` thirty times then `b` no longer hangs; a `[survey]` pattern is at most 256 bytes
  and a list at most 64 patterns, and the Surveyor checks its deadline before each pattern it
  matches ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md)).
- PJ2c close-out, collection: a pending entry whose event never committed is cleared only once no
  file with its inode remains at its Survey's CAS name or in a pass's container, whatever its
  length; an object truncated or grown in place, or moved so, keeps the entry (`failed: … kept:
  object changed, still present`) and is listed `foreign` until it is gone
  (`a_pending_entry_stays_while_its_changed_object_is_present_and_goes_once_it_is_deleted`).
  When the directory sync after `settled.json` is installed fails, the put-back is synced too
  before the pass goes on, and when that fails as well both failures are reported and the
  Survey is left `unverified settlement`, its record not deleted until a later sweep reads a
  consistent `settled.json` (`a_settlement_whose_rollback_sync_fails_too_is_left_unverified_and_deletes_nothing`).
  Where the inventory walks Stores it holds to the Store discovery ceilings: the Surveys of at most
  1,000 Project Stores, and each Store's log read through one cursor of at most 100,000 rows, 1 MiB
  per row and 16 MiB over all rows; a Store past one is reported naming the ceiling and its
  Surveys are kept, one fixture per ceiling
  (`project_stores_beyond_the_store_discovery_ceiling_are_reported_and_their_surveys_kept`,
  `a_project_store_log_beyond_the_row_ceiling_keeps_its_surveys`,
  `a_project_store_row_beyond_the_row_bytes_ceiling_keeps_its_surveys`,
  `a_project_store_log_beyond_the_buffered_bytes_ceiling_keeps_its_surveys`). The 64 MiB
  per-Store activity CAS-read budget is out of scope here: it bounds the `activity` section, which
  does not exist yet and belongs to PJ5
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md) clause
  15).
- Second close-out, collection: before its tombstone a collection records the object it selects,
  its device, inode, birth time and length, in `settled.json`, now `af/ProjectSurveysSettled@2`
  (`selected`, `schemas/project-surveys-settled-v2.json`; `@1` is refused naming its recovery),
  and recovery follows that identity, never a hash: a byte-identical copy put at the name after a
  crash that followed the tombstone, another inode or the same one born later, is `foreign` sweep
  after sweep (`a_byte_identical_replacement_after_a_tombstone_survives_two_sweeps_as_foreign`,
  `a_record_replaced_before_its_rename_is_refused_and_its_copy_stays_foreign`). Objects the writer
  staged are reclaimed under `recovery` before their entries
  (`a_survey_stopped_before_its_cas_name_leaves_staged_bytes_a_later_prune_reclaims`), and a file
  system that reports no birth time refuses collection and deletes nothing
  (`a_file_system_without_birth_time_refuses_collection_and_deletes_nothing`). Every byte count
  of `af storage` and `af storage prune` is the allocated bytes of regular files, directories and
  links counting nothing, so the numbers agree on ext4 and APFS. The prune's running total
  reconciles a claim that grew since inventory, what its removal measured at its start taking the
  place of the inventoried bytes before what left is subtracted (inventoried at 10 MiB, grown to
  20 MiB, 8 MiB freed: 12 MiB retained, `a_grown_claims_partial_deletion_reports_the_bytes_it_retains`),
  and reports the total and `stop` `unknown` when what a partial deletion left cannot be measured
  (`a_partial_deletion_whose_remainder_cannot_be_walked_reports_the_total_unknown`), so its
  document is now `af/storage-prune@3` (`schemas/storage-prune-v3.json`) and `@2` is refused
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md) clause
  13).
- Third close-out, collection: a corrupt record collected `unreadable` whose pass stopped after
  its tombstone and before the record's move is reclaimed by the next sweep under `recovery` by
  the object its collection selected (device, inode, birth time and length) alone, since its
  bytes never hash to its Survey ID, while a file that took its name since, the same bytes and
  length included, stays `foreign`
  (`a_corrupt_record_interrupted_after_its_tombstone_is_reclaimed_by_its_selection`). The sweep
  that ends a Task's run is now recorded on the Task whenever it removed or failed anything, its
  total after it unknown included: `af/TaskStorageSweep@2` (`schemas/task-storage-sweep-v2.json`)
  spells `total_after` as its bytes or `unknown`, adds the stop `unknown` and `freed_bytes`, the
  bytes that left the disk, and `af task show` prints `→ unknown`; `af/TaskStorageSweep@1` is
  refused as a superseded version, so a Task log holding one does not replay
  (`a_sweep_whose_remainder_cannot_be_measured_leaves_a_replayable_receipt_on_its_task`)
  ([ADR-0159](docs/adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md) clause
  13).

- `af` checks for a newer release after eligible headless and `--json` commands too, not only on a
  terminal: a detached `af self refresh-check`, at most once per `[self] check_every`, a failed
  query or a self state that cannot be written included, that never changes the command's output
  or exit status, and that a command whose versions lock is held by a prune, an installation or
  an uninstall skips rather than waits for. Inside a pinned project
  the dispatching `af` schedules it once. The cached notice still reaches stderr only on a
  terminal and never under `--json`, and clearing it never overwrites a concurrent check's cache;
  a check that another one answered while it waited asks nothing, and an installation, `always`
  included, no longer holds the versions lock while it downloads, so a pinned command never waits
  for it, nor does `always` overwrite a default the operator changed meanwhile, an update then a
  rollback to the same version included; a seen pin is never recorded without the versions lock;
  `af self remove` and `af self prune` recheck the default and the pins under that lock and delete
  under it, so a concurrent activation never leaves the default pointing at a deleted release; an
  "updated the default" notice a later update or rollback made stale is cleared unshown; a pinned
  command on a terminal shows the cached notice before it dispatches, and the notice is bound to
  the activation that made it, so an update back to the same version after a rollback drops it too
  (the cache is now `af/self-check@2`; an earlier release's cache is read as none);
  `af self uninstall`, with or without `--purge`, refuses while a background check runs, and
  neither a check nor an installation that was under way recreates what it removed; a dispatch
  rechecks the pinned release's bytes and records its pin in one versions-lock critical section,
  so `af self remove` or `prune` can no longer delete it in between, and runs the release only once
  that pin is written, failing closed when the self state or the versions lock cannot be used; a
  command still running when `af self uninstall --purge` ran recreates nothing it removed; an
  "updated the default" notice is printed only once clearing it is written, so a failed write never
  shows it twice; a killed installer's staging
  counts
  against the Storage Budget until the next installation recovers it; `CI`, `AF_SELF_OFFLINE`,
  `update_check = false` and `auto_update = "never"` still turn the check off ([ADR-0154](docs/adr/0154-check-for-updates-after-headless-and-json-commands.md)).

- The identity-recheck deadline test's fixture shell now publishes its PID marker by writing a
  temporary file and renaming it, so a deadline kill leaves no marker or a complete one, never
  the empty file that failed a kernel gate with `ParseIntError`; a new regression pins it
  (issue #278, [ADR-0155](docs/adr/0155-publish-a-fixture-marker-whole-or-not-at-all.md)).

- `make test`: two runs in one checkout, even overlapping ones, each print the test-time
  summary of their own tests. Each run writes its JUnit into a private store under
  `target/nextest-reports/`. It then copies that JUnit to `target/nextest/ci/junit.xml`, which
  CI uploads, in one rename, or removes that file if it wrote none; runs take turns, so the
  file is the last finished run's. Before, a run could print the totals of another run that
  wrote the shared file first. Exit statuses are unchanged (#219,
  [ADR-0156](docs/adr/0156-give-every-make-test-run-a-private-junit-store.md)).

- Project Briefs: a pipeline's root port `root_default = "project_brief"`, `brief = "<variant>"`,
  declared in an `af.pipeline/2` pipeline (the new version of the pipeline shape; an
  `af.pipeline/1` pipeline carrying the port is refused, and every other pipeline keeps
  `af.pipeline/1`), carries `af/ProjectBrief@1`, a bounded selection of the Survey the Task pinned
  when it was planned, into the Workers that wire it and no other, each listing it in its context
  manifest (`required_by` `port:<name>`). Variants are `[brief.<name>]` tables of `.af/af.toml`
  (`sections`, `max_bytes` 1,024 to 262,144, `decisions`, `hot_paths`; built in: `orient` and
  `none`), refused at policy load outside their closed schema. Whole sections are dropped,
  last-declared first, until the exact canonical bytes fit; a Brief that cannot fit fails the plan.
  The initial capture pins the Survey of the Project of the resolved source Snapshot (a `source`
  bound from another repository gets that repository's Survey or an empty port, never the invoking
  checkout's) and records `af/ProjectSurveyPin@1` and `af/ProjectBriefCapture@1`, so a refresh, a
  removed Project Store or a deleted checkout changes nothing; each plan receipts its Brief ports
  (`af/ProjectBriefReceipt@1`) with `behind_commits` observed at capture, which `af task plan` and
  `af task explain` print. A plan whose Worker request, serialized as the runner renders it, would
  exceed the 1 MiB cap with the Brief is refused before dispatch. No author email enters a Brief,
  while repository text such as a decision title stays verbatim. A Task file may bind the port to a
  recorded Brief output, which reads no Survey and pins none; a Brief the kernel did not
  construct, a Worker output among them, is refused (`not_kernel_constructed`). An empty port's
  `no_survey` receipt names the source commit. `af project brief [--variant NAME] [--survey ID]
  [--json]` prints the exact bytes a plan would bind (`af/project-brief-preview@1`), recording and
  registering nothing: it opens the Project Store strictly read-only, so it changes no byte there
  and reads a Store nobody may write
  ([ADR-0160](docs/adr/0160-carry-a-bounded-project-brief-on-a-declared-port.md)).

- `af catalog digest PACKAGE_DIR` prints the digest a catalog pin records for one local Task
  package: one `sha256:` line, from the same recipe and validation Task capture uses. Every
  regular file under the directory contributes its relative path and bytes. An absent, incomplete
  or malformed package prints nothing on stdout, says why on stderr and exits 1. The command
  writes nothing, runs no Worker, contacts no Provider and is never dispatched to a pinned
  release nor followed by an update check, so it installs and activates nothing. It refuses a
  package past capture's 4,096 files or 16 MiB by each file's size before reading it. Package
  reads now open every entry descriptor-relative without following symlinks, a registry's
  package root included, so an entry swapped mid-read is refused rather than read from outside
  the package, and a package root replaced after its check, even by another valid package, is
  refused rather than digested; a symlinked package root is refused however it is spelled,
  `LINK/` and `LINK/.` included (#150,
  [ADR-0157](docs/adr/0157-print-a-task-package-digest-with-the-pin-recipe.md)).

## [0.12.0-rc.4] - 2026-10-16

### Authority compatibility

Committed .af/ policy keeps working as is relative to 0.12.0-rc.3; no authority migration is required. Model bindings are now validated before any Provider process starts: a binding that names an alias (opus, fable), an effort level the model does not list, or a misspelt ID is refused with the exact spellings to use (af provider models <id>); custom IDs that pass the spelling rule are accepted as unverified.

### Changes

- release: v0.12.0-rc.3 (#261)
- ci: authenticate gh in the release pin job (#262)
- Stop the Claude model fallback and name the model that answered (#264)
- Model discovery: af provider models, one validation authority, hints and TUI (#268)

- Claude Task Attempts now run with `CLAUDE_CODE_DISABLE_REFUSAL_FALLBACK=1`, so Claude Code no
  longer answers with another model when the bound model's safety classifier flags a request. A
  refusal is classified `model_refused`, charged what it reports and not retried; a reply from a
  model the Worker did not bind is still refused, now naming both models, their output tokens,
  `safety_stops` and `num_turns`; a model ID Claude Code does not know is `model_unavailable`.
  `af task run` and `af review run` print the reason and the next step on stderr for each such
  failed Attempt, the switch first even when the result's usage is also malformed or lists more
  than 32 models, with those accounting reasons after it in the diagnostic; an entry for another
  model that reports no activity, or only malformed counters, is never a switch. An error result whose `result` carries Claude
  Code's safeguards text is `model_refused` whatever its `errors` holds. A model or effort binding
  outside the one spelling af prints (an ASCII letter or digit, then at most 127 letters, digits,
  `-`, `.`, `_` or `:`) is refused before any process starts, naming only its byte length, ahead
  of the versioned-model rule, and every Worker's binding is checked before the first Provider is
  probed; a reported model ID outside it reads `[not printable]`
  ([ADR-0147](docs/adr/0147-stop-the-claude-model-fallback-and-name-the-model-that-answered.md)).
  The Provider admission probe, which `af provider doctor` also sends, now says what it is for (a Provider admission
  check by the af review tool that needs no file and no tool) before asking for exactly `OK`,
  because Claude Fable 5.1's safety classifier refused the bare instruction every time from an
  empty directory.

- `af provider models [ID …] [--json] [--resolve SPELLING[/EFFORT]]` lists each Provider's model
  catalog token-free, from the harness's own protocol (Claude Code's `list_models` on a
  stream-json session closed before any turn, Codex's `model/list` on a bare app-server), with
  its source, harness version and freshness, one row per exact ID with its display name, aliases
  and effort levels, and what the list proves; only the charged `af provider doctor` proves that
  an account can run a model. `--resolve 'Fable 5.1/xhigh'` names the exact ID, checks the effort
  level and prints the `reviewer.toml` `[runner]`, the `worker.toml` `[runner]` and the bindings
  `[providers]` blocks, each a TOML document that parses on its own; `--json` prints
  `af/provider-models@1`; exit 4 when a CLI cannot serve af, 7 when a catalog is unavailable. One validation module now checks every model and effort level before
  anything is charged: an alias is refused with the exact ID it resolves to, an effort level the
  Provider or model does not list with the levels it lists, a misspelling of a known ID with the
  nearest IDs, and a custom ID that passes the spelling rule is accepted as `unverified against
  the catalog`. `af task plan` and `af review plan` print a `model` line per Model Worker and
  refuse before any Provider process starts; both adapters refuse such packages too, so a
  reviewer package naming `--model opus` must name `claude-opus-5-5`. Every refusal names the
  Provider, the rule, the nearest accepted spellings and `af provider models <id>`. The TUI's
  Providers pane shows each Provider's own models and the Workers pane each runner's verdict
  once per Provider of its kind, named by its ID
  ([ADR-0148](docs/adr/0148-discover-provider-models-and-validate-every-binding-before-a-charge.md)).

## [0.12.0-rc.3] - 2026-10-14

### Authority compatibility

Committed .af/ policy keeps working as is relative to 0.12.0-rc.2; no authority migration is required. `af provider status --json` now emits `af/provider-status@2` (new state `incompatible`); readers of the @1 document need updating.

### Changes

- release: v0.12.0-rc.2 (#238)
- test: replace redundant stale-view repair process case with contract coverage (#242)
- Remove dormant session protocol and obsolete compatibility code (#256)
- Detect incompatible Claude Code and Codex CLIs before dispatching Workers (#260)

- Tests: the real-process `task_repair` case for a fix verifier that names a stale Finding view is
  replaced by the `stale_snapshot_view` contract case, which applies the same mutation to the
  shared `validate_context` predicate behind `validate_fix_output` and `repair_acceptance`; exit 4,
  8 Attempts and an unchanged replay stay asserted by the stale-subject case. The claim-less receipt
  case stays real-process, because the Worker output schema rejects it before `validate_context`.

- A release now reads only the state, configuration and flags it writes itself: no reader,
  migration or fallback is kept for anything an earlier release wrote, and a changed persisted
  shape takes a new version whose predecessor is refused
  ([ADR-0145](docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)).
  Finish or discard in-flight Campaigns and Tasks before upgrading. The Warm Set is now
  `review.kernel/WarmSet@2`, selected by `WarmSetSelected@2`, with no session layer; a Campaign
  that recorded `WarmSetSelected@1` is refused by its replay error. The never-hosted Claude
  session layer and Cold Closeout are removed with their events, so a pipeline that sets
  `warm.session`, `warm.session_max_age_secs` or `convergence.cold_closeout` no longer loads:
  delete the key. A Campaign the pre-Task executor wrote is refused by the same replay error as
  any other record this release does not write, instead of a dedicated message. The `.af/`
  layout no longer declares `task-compat/`, so a tracked copy is reported as undeclared.

- af now checks, token-free, that the installed `claude` or `codex` accepts its invocation before
  `af provider status`, `af provider setup` or Task Provider admission asks about a login
  ([ADR-0146](docs/adr/0146-refuse-a-provider-cli-that-does-not-accept-afs-invocation.md)). It
  reads `claude --help` or `codex exec --help` and refuses a CLI that does not declare every
  option af passes, such as Claude Code before 2.1.248, which has no `--restricted`. No isolation
  flag is ever dropped to make a CLI run. The report names the Provider, the path, the version,
  every missing option and the upgrade command. `af provider status` shows the new state
  `incompatible` and exits 4, and `--json` now emits `af/provider-status@2`. Task admission
  refuses before any Worker runs or any token is charged.
- The Codex app-server is started without `--stdio`, so codex-cli 0.121.0 works again. For Codex
  the check also starts the bare `codex app-server` and asks it to `initialize`; only an answer
  whose `result` is a JSON object proves it. An app-server that exits first, rejects the request,
  answers `{"id":1}`, or writes a line that is neither a response (an `id` and exactly one of
  `result` or `error`) nor a notification or request is `incompatible` at once on plain status,
  `--usage`, setup and admission alike, reported with its exit status (or `was stopped by af`) and
  the line it answered with. The identity and usage probes judge every line by the same grammar
  and accept only an answer read after af wrote the request, so a response written early never
  binds an account or shows limits.
- A Worker that exits without a parsable result (for Claude, anything but an object with a
  boolean `is_error` and its `result`; for Codex, anything but the `-o` final message after a
  clean exit) now reports its exit status and a bounded stderr excerpt whatever its failure is
  classified as, and one whose CLI refused af's arguments is classified `unsupported_invocation`
  whatever its exit status, even beside an authentication hint or after unrelated Codex events.
- One shared filter replaces any Provider-authored line that looks like credential material
  (`API_KEY=…`, `Bearer …`, `Authorization:`, `sk-…`, 32 or more hex characters, 32 or more
  base64 characters mixing cases and digits, a JSON Web Token of three whole base64url segments)
  with `[line withheld: looks like credential material]`, the Codex rate-limit names shown by
  `status --usage` included.

## [0.12.0-rc.2] - 2026-10-09

### Authority compatibility

Committed .af/ policy keeps working as is relative to 0.12.0-rc.1; no authority migration is required.

### Changes

- chore: pin af 0.12.0-rc.1 in .af/af.lock (#227)
- Keep a long path's reason on the TUI status line (fixes a test that failed every Task gate) (#233)
- Report slow tests and suite totals from every nextest run (#218)
- Run only the self-optimizer's timed phase alone (#222)
- Wait once, not per case, in looping lease and deadline tests (#204) (#234)
- Judge the same Task writer at its later recorded time everywhere (#231) (#235)
- Fix main: check the real nextest config against its own text, not a pinned exclusive list (#236)
- Give non-timeout tests a load-safe wall so a loaded machine cannot fail them (#206 part 1) (#237)

- `make test` now prints where test time goes after every nextest run, passing or failing:
  nextest's wall time and test count, summed test-seconds, achieved parallelism, the time spent
  in the exclusive block that `.config/nextest.toml` runs alone
  ([ADR-0124](docs/adr/0124-run-tests-in-parallel-processes-and-link-them-once.md)), failures,
  a duration histogram and the slowest tests. CI also writes it to the step summary. A Task
  gate (`scripts/verify.sh`) records every `make check` step's time beside its nextest reports
  and ends its output with the same summary. The JUnit an earlier run left is removed before
  nextest starts, and a JUnit whose testcases do not add up to its declared counts gets a
  warning instead of totals; the report never changes the test step's exit status. It runs
  under Python 3.9 and reads `.config/nextest.toml` without `tomllib`. `scripts/test-time-report.py compare BASE_JUNIT... -- HEAD_JUNIT...` compares runs
  by their per-side medians and lists per-test changes of at least 1 s and added or removed
  tests, as a Markdown table for a pull request description. `--base-nextest-config PATH` and
  `--head-nextest-config PATH` give each side its own nextest config (each defaults to
  `--nextest-config`, which still sets both), so each side's exclusive block counts exactly the
  tests its own config runs alone, and the output names both configs when they differ.

- The self-optimizer light-strategy test no longer holds every test thread for its whole run
  (#203, [ADR-0124](docs/adr/0124-run-tests-in-parallel-processes-and-link-them-once.md)). It
  is split into two tests in `crates/af/tests/it/self_optimizer.rs`. Each builds its own
  repository and Store with the same `af` commands through shared helpers. Of the two, only
  `light_cache_candidate_measures_real_latency_and_grounds_later_adoption_evidence` stays in
  the exclusive override of `.config/nextest.toml`. It first runs, delivers and adopts the
  light candidate without asserting on it, then runs every phase from line 719 to line 1277
  of the original test in order: the cache latency comparison (8 trials, 3 s baseline) with its
  replay, delivery, adoption and ordinary cache-consuming Task (719-1090), the unknown-toolchain
  comparison and refused delivery (1092-1228), and the light adoption observed with the cache
  Task as evidence (1230-1277).
  `light_strategy_generates_one_candidate_without_exposing_source_to_author_workers` runs in
  parallel and keeps every other phase in the original order on one repository: plan review
  without source (186-259), the approved five-Attempt run and its replay (260-376), delivery and
  adoption observations (378-530), source invalidation (532-571), the uneconomic recommendation
  (573-669), the unexecuted binding (671-717) and, after the same cache configuration and
  toolchain removal, the unsupported recipe (1279-1322). Every assertion of the original is in
  exactly one of the two, unchanged. The original repeated its `git` exit-status checks inline;
  they now live in one `commit` helper, so both tests check the setup commits they both make.
  No sleep, trial count, budget, retry or slow-timeout changed. The previous seven-test split
  had dropped the original's restore of the baseline worker without its sleep before the
  unknown-toolchain comparison. That comparison slept 3 s on every baseline trial and took
  20.2 s instead of 8.1 s. `remove_cache_toolchain` now restores the baseline as main does.
- Measured with temporary per-phase timers, since removed. Each test ran alone under
  `cargo nextest run --profile ci` on a 14-core macOS host after one warm-up launch of `af`.
  Figures are medians of three runs unless marked otherwise.
  - Main's single test took 60.3 s. Setup up to the adopted light candidate took 8.8 s:
    fixture 0.2, plan review 4.0, approval and run 3.5, delivery and adoption 1.1. Phases that
    read no comparison state took 13.3 s: replay 0.1, adoption observations 0.7,
    invalidation 2.2, uneconomic 5.7, binding 2.2, unsupported recipe 2.5.
  - The two real comparisons took 28.4 s: the cache `task run`, with its trials and 3 s
    baselines, 20.2 s, and the unknown-toolchain `task run` 8.1 s. Their configuration, plan
    and signed approval took 5.5 s.
  - The non-timed work that only reads the comparisons' state took 3.7 s: cache assertions 0.1,
    replay 0.1, delivery and adoption 1.5, the ordinary Task 1.3, unknown-toolchain assertions
    and refused delivery 0.1, and the light observation with cache evidence 0.6.
  - The previous split's exclusive test took 60.2 s: light setup 9.6, plans 5.5, cache
    comparison 20.5, unknown-toolchain comparison with the sleeps 20.2, reads 4.0. Its seven
    moved tests, each run once alone, took 37.0 s together: 10.7, 7.8, 6.0, 5.7, 2.4, 2.2 and
    2.2 s.
  - In the chosen pair, the exclusive test takes 45.5 s: light setup 9.6, cache plan 2.4,
    cache comparison 19.7, its reads 2.8, unknown-toolchain plan 2.5, its comparison 7.6, its
    reads 0.7. The parallel test takes 19.8 s.
- The decision uses the expected wall time W(T) = E*(T-1)/T + S/T, where E is the exclusive
  seconds and S the sum of all the light-strategy tests:

  | Variant | E (s) | S (s) | W(4) (s) | W(7) (s) |
  | --- | --- | --- | --- | --- |
  | Main's single test | 60.3 | 60.3 | 60.3 | 60.3 |
  | Previous seven-test split | 60.2 | 97.2 | 69.4 | 65.5 |
  | Chosen pair | 45.5 | 65.3 | 50.5 | 48.3 |

  The pair beats the single test by 9.85 s at T = 4, clearing the 5 s bar, so the split is kept
  in this form.
- `setup_repairs_auth_directory_and_lock_modes_under_a_restrictive_umask` stays in the
  exclusive override. Its work takes 0.37 s, but running first and alone it pays the first
  launch of a freshly linked `af`, which macOS assesses before it runs: 11.2 s measured
  straight after relinking, and every Task gate starts from a fresh build. Outside the override
  that cost lands on whichever parallel test launches `af` first, under the 15 s provider status
  probe deadline. In a before/after bench (one warm-up, then three alternating full-suite runs
  per side, 7 threads, 14-core macOS host), one of three runs without it failed that test and
  `status_keeps_a_default_context_whose_status_probe_failed` with "provider status probe timed
  out after 15 seconds"; no run with it failed. Its gain outside was about 1.3 s. The reason
  is written beside the exclusive override.

- Tests that loop over cases bound by a real lease or deadline now prepare every case, wait once
  on the real clock until every case's lease or deadline has passed, and then run each case,
  which first asserts that its own lease or deadline has passed (issue #204). No production
  timing constant, real clock or assertion changed; tests whose subject is the wait are untouched.
  `task_runtime::usage_recovery::worker_and_provider_cas_failure_recover_full_reported_usage_without_another_call`
  and `incomplete_native_observation_survives_cas_outage_and_both_admission_and_worker_recovery`
  went from two real lease waits each to one (about 30.5 s to 15.5 s), and each case now also
  asserts that the Task's absolute deadline has not passed when it recovers.
  `task_campaign_review::host::an_expired_review_records_incomplete_without_inventing_unstarted_gate_facts`
  went from three real deadline waits to one (5.2 s), and each mode now asserts the exact
  dispatch refusal `Task plan deadline expired` instead of any error. In review-store,
  `recording_resume_rejects_revoked_decision_or_replaced_latest_report` first gained exact refusal
  causes for every case: the expired decision and the revoked decision each refuse with the
  approval conflict, pinned to expiry or revocation alone by the decision's state; the replaced
  report's resume refuses for carrying no publication failure; and its stale-report append refuses
  at the expired-pause gate, whose other conditions the preceding refusal proves. A temporary
  variant without the wait then failed: the expired-decision and replaced-report resumes refused
  with `Recording recovery requires the exact expired admitted publication pause` instead. The
  revoked case refuses the same way with or without the wait, because revocation is checked
  before the deadline, so its own past-deadline assertion is what catches a missing wait. Only
  then were its three deadline waits coalesced into one (9.2 s to 3.2 s). No target was left
  unchanged.

- `af` browser: a message on the status line that names a long path, such as the `:cd` refusal
  `<path>: not a directory`, keeps its reason visible. The path is shortened from the left with
  `...`, whole leading components first and then, when its final component alone is too wide,
  inside that component, instead of the line being cut before the reason. A quoted path with
  spaces is shortened as one path. A message that fits is unchanged (#229).

- A live Task writer is no longer fenced when its own heartbeat records a renewal between one of
  its operations reading the clock and that operation observing its lease or writing (#231). Each
  place that compares the current writer's clock with the last recorded time now judges the same
  writer and epoch at the later of the two: the heartbeat's lease observation
  (`EventStore::task_lease_state`), the projection's clock check when it applies a transition
  (`TaskProjection::apply`, which also records that time and ends a released lease there), and the
  review integration append (`append_integration_atomic`), which now stamps its transition before
  it is persisted, as every other Task append already did. The lease check of each Task write
  (`TaskProjection::check_lease`) and the append stamp already used this time. Another writer or
  epoch, a premature takeover, Task collection's own clock check, an expired lease and a finished
  Task are refused as before
  ([ADR-0128](docs/adr/0128-renew-a-live-task-writer-lease-through-its-own-connection.md)).

- Tests: a test whose subject is not a deadline now gives its fixture processes a named,
  documented two-minute wall, `LOAD_SAFE_WALL`, instead of a short fixed one, so a loaded gate
  (seven nextest threads, load 7-28) no longer fails it on a timeout its subject never asked
  about. Only a hung fixture waits for the larger wall; a passing test takes as long as before.
  Tests whose subject is a timeout keep their exact walls, every elapsed-time assertion keeps its
  bound, and no production constant or nextest setting changes. A debug-only, raise-only test
  setting lifts the provider probes' timeouts, and one fixture grows its reserve with its walls;
  no reserve shrinks (#206,
  [ADR-0114](docs/adr/0114-budget-cli-task-fixtures-for-loaded-machines.md), amended).
- Changed, `review-runner-codex` (5 s provider wall): `task_auth_failure::` all seven tests
  (`authentication_failure_survives_missing_usage_without_retaining_challenges`,
  `non_auth_native_failures_keep_their_evidence_and_classification`,
  `plaintext_auth_failure_is_private_even_without_a_json_event`,
  `network_failure_does_not_publish_device_challenges_from_either_stream`,
  `successful_output_about_device_authentication_is_unchanged`,
  `model_text_about_revoked_credentials_cannot_replace_a_network_failure`,
  `a_failure_event_without_usage_names_its_classified_cause`);
  `task_capture::held_output_retains_reported_overrun_without_admitting_the_message`;
  `task_final_message::native_final_message_objects_are_bounded_and_keep_exact_usage` (also its
  15 s child-harness wall); `task_worker::review_role_keeps_the_legacy_workspace_write_sandbox`,
  `execute_checks_runs_workspace_write_rooted_at_the_sandbox`,
  `typed_document_and_malformed_or_failed_results_retain_the_same_provider_usage`,
  `multiple_native_turns_retain_exact_components_and_uncached_charge`,
  `malformed_native_usage_refuses_message_and_survives_raw_capture_outage`;
  `task_cancellation::native_cancellation_retains_full_turn_usage_and_reaps_owned_process`
  (shared fixture: 10 s wall, 5 s readiness window).
- Changed, `review-runner-claude` (5 s provider wall): `task_auth_failure::`
  `refresh_contention_survives_missing_usage_without_retaining_challenges`,
  `non_auth_native_failures_keep_their_evidence_and_classification`,
  `successful_output_about_authentication_is_not_classified_as_failure`,
  `network_failure_does_not_publish_device_challenges_from_either_stream`,
  `model_text_about_revoked_credentials_cannot_replace_a_network_failure`;
  `task_capture::held_output_retains_reported_overrun_without_admitting_the_message`;
  `task_worker::review_role_keeps_the_legacy_read_only_tool_grant`,
  `execute_checks_grants_bash_and_ends_shell_children_with_the_attempt`,
  `typed_document_and_malformed_or_failed_results_retain_the_same_provider_usage`,
  `malformed_native_usage_refuses_message_and_survives_raw_capture_outage`;
  `task_model_usage::title_suppression_reaches_the_child_without_replacing_personal_auth_grants`,
  `top_level_and_model_usage_charges_persist_and_reopen_exact`,
  `a_breakdown_above_the_top_level_summary_keeps_the_reply_and_is_charged_in_full`;
  `task_structured::` every test through its `invoke` helper
  (`typed_native_command_preserves_input_schema_and_role_permissions`,
  `execute_checks_command_derives_bash_from_the_access_alone`,
  `typed_reply_never_falls_back_and_failed_outputs_keep_accounting`,
  `malformed_or_oversized_typed_requests_do_not_spawn_and_legacy_stays_textual`,
  `nested_payload_references_keep_their_own_roots_and_literal_values`);
  `task_cancellation::native_cancellation_retains_full_usage_and_reaps_owned_process`.
- Changed, `review-runner` `model_supervision::`
  `controlled_capture_preserves_redacted_evidence_after_cancellation` (10 s wall, 5 s readiness),
  `a_model_descendant_holding_output_is_charged_not_empty_evidence`,
  `a_model_descendant_holding_only_stderr_preserves_the_complete_answer`,
  `settled_held_output_retains_redacted_bytes_without_admitting_a_message` (1 s),
  `a_worker_may_ignore_its_stdin`, `large_stdin_and_stderr_are_drained_concurrently`,
  `a_briefly_lingering_descendant_cannot_truncate_a_large_answer` (5 s),
  `a_granted_secret_is_redacted_from_everything_kept`,
  `an_ungranted_variable_never_reaches_the_child` (10 s).
- Changed, `review-process`: unit tests
  `a_descendant_holding_only_stderr_does_not_destroy_complete_stdout` (1 s),
  `capture::tests::stream_input_failure_keeps_both_outputs_and_its_error_type` (5 s),
  `capture::tests::held_stdout_capture_and_compatibility_wrapper_keep_the_same_failure` (1 s),
  `drain::tests::a_read_failure_retains_the_prefix` (5 s grace) and
  `drain::tests::cancelled_drain_waits_for_buffered_prefix_and_keeps_cancellation_primary`
  (1 s readiness and grace), which assert a read failure or a cancellation, never a timeout;
  `cancellation::cancellation_retains_prefixes_and_stops_running_stdin_and_each_held_drain`
  (5 s readiness, 10 s wall).
- Changed, `review-sandbox` `container::tests`: the runtime-fixture writer takes its wall, so
  `an_installed_but_broken_runtime_is_unusable_not_usable` and
  `cancellation_still_confirms_container_removal_without_cancelling_cleanup`, which assert no
  timeout, write their fake runtime under the load-safe wall instead of 5 s; the deadline tests
  keep the writer's 5 s.
- Changed, `review-source-task` (5 s deadline): `transport::`
  `native_transport_owns_protocol_flags_and_keeps_credentials_off_argv`; `sources::`
  `jira_refuses_incomplete_changed_or_unsupported_sources_without_leaking_response_text`,
  `adf_list_continuations_preserve_nesting_and_ordered_marker_width`.
- Changed, `af` unit tests: `providers::task::currentness_tests::`
  `sandbox_environment_passes_the_identity_recheck_before_it_can_reach_the_native_client`
  (5 s Attempt wall); `providers::auth_handoff::adapter::tests::` the 5 s synthetic-login waits of
  `synthetic_claude_process_accepts_exactly_one_code_and_reaps`,
  `synthetic_claude_callback_completes_without_returned_code`,
  `native_nonzero_exit_never_presents_a_stale_challenge`,
  `synthetic_codex_device_cli_is_reaped_on_successful_exit`,
  `dropping_device_login_reaps_the_owned_native_cli_without_json_requests`,
  `codex_native_failure_cannot_complete_or_publish_a_stale_challenge`,
  `private_guard_codes_are_decoded_only_for_owned_guard_children`,
  `native_stderr_never_enters_the_private_challenge_buffer`,
  `native_output_limit_is_cumulative_and_never_a_diagnostic`.
- Changed, `review-pipeline`:
  `review_domain::integration::tests::legacy_check_order_and_one_writable_clone_survive_the_shared_sequence`
  (10 s Check wall and 10 s deadline option), which runs the same two successful Checks three
  times and asserts only their order and equal receipts, never a timeout or a deadline refusal;
  `task_runtime::control::captured_command_cancellation_retains_both_streams_and_never_retries`
  (3 s readiness),
  `task_runtime::domain_observes_started_attempt_and_persists_through_the_runtime_store` (2 s
  Store wait), `review_domain::integration::tests::`
  `controlled_check_sequence_retains_interrupted_raw_result_and_stops_before_the_next_check`
  (20 s Check wall, 3 s readiness).
- Unchanged, subject is a timeout or deadline: each test here asserts a timeout, a deadline
  refusal or an elapsed-time bound, and keeps every wall it sets, including the
  fixture-preparation walls inside it. Codex and Claude `task_worker::`
  `timeout_and_cas_failure_preserve_reported_overrun_without_admitting_the_message`, which now
  also asserts that its message error names the 500 ms wall's `TimedOut`; Claude
  `task_model_usage::synthetic_native_multi_model_usage_survives_refusal_timeout_and_cas_outage`,
  whose message error is the model-identity refusal, so its timeout scenario now asserts it
  returns before the fixture's 10 s sleep could end it; `model_supervision::`
  `a_hung_reviewer_is_killed_at_the_deadline`, `a_killed_reviewer_keeps_what_it_wrote_so_far` and
  `a_model_parent_exit_cannot_leave_the_stdin_writer_unbounded` (`TimedOut` and elapsed);
  `review-source-task` `native_source_cancels_inflight_process_and_bounds_output` and
  `replacement_sources_have_equivalent_requirements_and_exact_field_provenance` (`TimedOut`);
  `review-check` `deadline::` `a_hung_check_is_killed_and_recorded_not_run`,
  `a_backgrounded_grandchild_does_not_hang_the_deadline` and
  `a_passing_check_with_a_backgrounded_child_returns` (elapsed); `review-source-git`
  `git_deadline` (deadline error and elapsed); `review-process` `concurrent_pipes` (`TimedOut`
  and elapsed) and `drain::tests::held_pipe_cleanup_keeps_a_chunk_delivered_after_group_termination`
  (its 1 s grace ends in a held stdout, and the shared cleanup deadline); `review-sandbox`
  `container::tests::` `runtime_detection_stops_at_the_callers_deadline`,
  `a_wedged_runtime_is_bounded_and_unusable` and `a_wedged_container_execution_is_bounded`
  (deadline error and elapsed), and `a_failed_reap_is_distinct_from_a_safely_stopped_timeout`
  and the live-runtime `a_timed_out_container_is_removed_before_execution_returns`, which now
  also assert that their container command did not finish; `af`
  `providers::installation::a_working_cli_and_a_slow_or_cancelled_check_are_not_installation_failures`
  (elapsed) and `identity_rechecks_use_remaining_attempt_deadline_and_prespawn_cancellation`
  (timed out and elapsed); `review-pipeline`
  `an_absolute_attempt_deadline_refuses_setup_and_bounds_the_running_check` (deadline refusal
  and elapsed) and `unconfirmed_container_cleanup_preserves_the_writable_sandbox_and_stops_checks`,
  whose container is ended by its 100 ms Check wall and which now also asserts that its Check's
  reason names that timeout.
- Unchanged, no process starts under the wall: `model_supervision::`
  `a_missing_provider_is_unavailable_not_silent`,
  `an_untrusted_option_is_refused_before_the_model_starts`;
  `cancellation_before_spawn_cannot_execute_the_command`;
  `capture::tests::spawn_failure_does_not_invent_output`;
  `a_removed_executable_with_no_installed_client_refuses_by_name_before_any_probe`;
  the 1 s execution wall of `an_installed_but_broken_runtime_is_unusable_not_usable`, refused
  before launch; `drain::tests::cleanup_retains_a_prefix_even_when_its_reader_failed`, whose
  in-process reader fails at once under the production 5 s grace of `collect_after_kill`, the
  function it tests, so no test parameter sets that bound; and `task_model_transport`, whose
  1234 ms is a sentinel forwarded to a fake adapter.
- Unchanged, the bound is the asserted promptness: the elapsed-time assertions of the changed
  capture, final-message, held-pipe and cancellation tests; the waits in which a killed process
  must disappear (`native_cancellation`, claude
  `execute_checks_grants_bash_and_ends_shell_children_with_the_attempt`, `review-process` and
  `review-source-task` cancellation); `review-sandbox`
  `cancellation_still_confirms_container_removal_without_cancelling_cleanup`, whose readiness
  window is its 3 s elapsed assertion; `review-graph` `independent_reviewers_run_concurrently`;
  the lease and heartbeat tests of `task_runtime::control`, `review-store` and `af`
  `campaign_loop::heartbeat`, `common_review_summaries::recovery` and `task_interrupt`.
- Unchanged, the wall is already long: `af` `tui` (30-300 s), `provider_auth_handoff` (30 s),
  `task_report_command` (60 s), `task_command_process_group` (30 s) and the container probes'
  60 s execution wall.
- Changed, `af` integration tests (15 s Codex, 10 s Claude usage and 30 s Claude status
  provider probes): a debug build's provider probes now honor `AF_TEST_PROVIDER_PROBE_TIMEOUT_MS`, which can only raise
  their timeouts (a value at or below production, outside 1 ms to ten minutes, or not a number
  changes nothing), never reaches a Worker or provider CLI, and is never read by a release
  binary. The shared `crate::common::af()` helper, and the PTY spawns of `provider_registry` and
  `tui` that clear the environment, set it to the two-minute load-safe value, so
  `provider_registry::status_keeps_a_default_context_whose_status_probe_failed` and every other
  `af` integration test that meets a probe without being about its timeout no longer race it.
  The probe-deadline unit tests (`providers::installation`) keep the production value.
- Changed, `af` `provider_auth_handoff`: `Fixture::command_kind`, `Fixture::begin_kind` (through
  its Python host) and the inline `af` spawn of
  `duplicate_stdout_and_named_fifos_are_not_private_capabilities` clear the environment, so their
  `af` never got the setting and a completed handoff's fake Codex or Claude status probe ran
  under the production 15 s or 30 s. Each now sets it again after `env_clear`; no test there is
  about a probe's timeout. The fake CLIs record the setting if it reaches them, and
  `Fixture::no_secrets` and `claude_private_code_and_callback_paths_complete_without_task_dispatch`
  assert it reached neither a status probe nor a login.
- Checked, no other change needed. Every other `env_clear` or `env_remove` before `af` or a
  provider probe in a test: `tui`'s `af()` helper and `Browser` PTY spawn, and
  `provider_registry`'s `in_terminal` (through `setup_in_terminal` and the umask setup test),
  already set it after clearing; `common::af()` callers that only remove other names
  (`task_warm_checks`, `task_experiment`, `task_remote_checks`, `campaign_loop`, `cli_surface`,
  `storage_budget`, and `provider_registry`'s status runs) keep it; the umask `provider add`
  runs of `provider_registry`, `onboarding_quickstart` (`af onboard`, `af review plan`) and
  `common::Layout::command` (self-management) reach no provider probe and clear nothing; the
  `af` unit-test `env_clear`s (`providers::auth_handoff::adapter` and `guard` synthetic logins,
  `tui::panes::pipelines` git) start neither `af` nor a probe; and no other crate's tests start
  `af` or a provider probe.
- Changed, `af` `task_file` native-model tests (the four `native_client_*`,
  `native_model_cli_*`, `native_codex_multiturn_*` and `native_task_account_change_*`): the
  reviewers' 5 s Attempt walls are now the two-minute load-safe wall, the verification reserve
  grows from 60 s to the 290 s it now encodes (45 s Provider admission, both reviewers and the
  5 s check), and the Task wall keeps ten minutes above that reserve; token and Attempt limits
  are unchanged. Their admission and rechecks run under the raised probe timeout above, and
  they assert the setting reached neither a probe nor a model call. The pinning test, renamed
  `native_model_fixture_widens_only_its_walls_and_the_reserve_that_covers_them`, asserts the
  reserve equals that sum instead of the old literal.
- Not a wall: `optimization_configuration`'s failures are #149 (reflink cache materialization);
  its tests set no wall, and nothing here changes them.

- `scripts/test-test-time-report.py` no longer pins the live exclusive list of
  `.config/nextest.toml`: it reads the expected filter and its `test(/.../)` clauses from that
  file's raw text, independently of the TOML subset parser it checks, and keeps the exact-list
  assertions on the committed fixture `fixtures/test-time-report/nextest.toml`. Changing which
  tests run alone no longer breaks `make preflight-check`. It still requires every live
  exclusive pattern to be a plain test-name pattern anchored with a trailing `$`, and fails
  naming the offending pattern otherwise, since an unanchored one would silently run more tests
  alone: a temporary local edit removing the `$` from one live clause made the script fail,
  while dropping or renaming anchored clauses left it passing.

## [0.12.0-rc.1] - 2026-10-08

### Authority compatibility

Committed .af/ policy keeps working as is. Machine files: the remote-checks mapping no longer takes `checks` (a pipeline's `remote_checks` chooses), and `[storage]` is new machine-only configuration (budget-only by default).

### Changes

- release: v0.11.0 (#183)
- Remote Checks: the pipeline chooses where a check runs (#186)
- Leave out a logged-out CLI default context once its kind is registered (#182)
- Bump jsonschema, num-bigint, minisign-verify and minisign; test damaged signatures (#188)
- build(deps): bump minisign from 0.9.1 to 0.10.0 (#177)
- build(deps): bump minisign-verify from 0.2.5 to 0.3.0 (#176)
- build(deps): bump num-bigint from 0.4.8 to 0.5.1 (#175)
- Bump jsonschema from 0.57.0 to 0.58.4 (#174)
- Add af task report, and require its block in every pull request (#192)
- Pin af 0.11.0 in .af/af.lock (#184)
- Charge zero and record unknown usage when a Provider reports none (#165) (#195)
- Hold af's disk use to a machine budget (#213)

- Remote Checks are chosen by the pipeline, not by the machine. A Task pipeline's check node lists
  `checks` (run on this machine) and `remote_checks` (run through the check's declared remote
  executor); a project that wants both gates keeps two pipeline variants, and there is no
  per-machine switch. The machine-local mapping (`$XDG_CONFIG_HOME/af/remote-checks.toml` or
  `AF_TASK_REMOTE_CHECK_POLICY_FILE`) now names only where this machine may push gate branches
  for a repository: **its `checks` key is gone, and a file that still carries it is refused**. A
  pipeline with remote checks cannot be planned without a target, and its plan carries the effect
  `publish-gate` and the destination `github:<owner/name>`, which `af task plan` prints on
  `EFFECTS` and `SEND`, so confirming the plan is the consent; the target is read again before
  the check Attempt pushes. A pipeline without `remote_checks` plans and runs exactly as before
  ([ADR-0140](docs/adr/0140-run-a-declared-check-through-a-gate-pull-request.md), amended).

- `af provider status` and the browser's Providers pane no longer list the Claude or Codex CLI's
  default context (`claude-ambient`, `codex-ambient`) when it has no login and a Provider of its
  kind is registered; it still shows on a machine with no Provider of that kind yet, and when it
  holds a login ([ADR-0141](docs/adr/0141-list-a-logged-out-default-context-only-until-its-kind-is-registered.md)).

- `af task report TASK_ID...` summarizes how recorded Tasks ran and what they cost, as one
  Markdown block between `<!-- af-task-report:v1 -->` and `<!-- /af-task-report -->`, ready for
  a pull request description, or with `--json` one `af/task-report@1` document
  (`schemas/task-report-v1.json`). The block leads with one line per pipeline the Tasks ran, its
  steps in dependency order with each step's Worker by Provider kind and model and the gate's
  check names, parallel steps of one role grouped
  (`review (bugs, correctness: codex gpt-6-sol/high)`), and `**unknown pipeline**: not
  retained` once for Tasks whose plan was collected or never made; then one row per Task, each
  a round, with its outcome, its review findings by severity (`6 major, 1 minor`, `none`,
  `unknown` when a round has no complete finding set, `gate failed`, or `—` without a review,
  and how many reviewers failed), tokens with thousands separators
  (`205,295`) and active time, and a `Total:` row of Attempts (failed), tokens and active time;
  then per round its runs, wall time, failed Attempts by reason class and charged tokens, and per
  node the Worker, Attempts, tokens, elapsed time and check results. Findings are counted once
  each as the round's reduce step recorded them, and review rounds come from the Task's log, so
  a round recorded before `af task refresh` still counts. Active time sums the Task's runs, the
  leases in which an Attempt started, so waiting between `af task run`s, a refresh, the recovery
  of a pending Attempt and a resume that only publishes a settled result are not counted; a
  figure the Store does not record is shown as unknown. Each Attempt is charged to the Worker of
  the plan it ran under, so a node that `af task refresh` moved onto another Worker has one row
  per Worker. It only reads the Store and never prints a Provider label, path, credential,
  prompt or Worker output: a Worker's model is copied only when it is a model identity (at most
  96 characters of letters, digits and `._:+-` with at most one `/`, and no `@`, URL, drive
  letter or `..`) and is `unknown` otherwise, and every cell encodes `\` and `|` so a value stays
  in its cell. This repository now requires the block in every pull request description: changes
  are made through af Tasks, and the `PR report` workflow, which runs on `pull_request_target`
  from the base branch's checker so a pull request can change neither the check nor its
  workflow, refuses a description without exactly one well-formed block — a pipeline line, the
  six round-table columns Round, Task, Outcome, Findings, Tokens and Active in order, at least
  one round row and a last `Total:` row; placeholder, short and long rows (with or without their
  outer `|`), a Round, Task or Outcome cell that is empty or holds only an HTML comment, a
  separator row of the wrong width, and a block inside a code fence or indented as code, even
  right after a heading, a thematic break, a fence, an HTML block or a list item, fail —
  apart from Dependabot and `release/` pull requests
  ([ADR-0142](docs/adr/0142-carry-the-af-task-report-in-every-pull-request.md)).

- An Attempt whose Provider reported no usage is charged 0 tokens and its usage is recorded as
  unknown, with its cause, instead of being charged its whole reservation: a Codex Attempt that
  failed with `Selected model is at capacity` no longer costs 400,000 tokens, nor does one
  recovered after its writer's lease expired while the machine slept. The settlement's
  `af/TaskExecutionRecord@5` carries `unknown_usage: { cause }` (`capacity`, `rate_limit`,
  `authentication`, `model_unavailable`, `network`, `lease_expired`, `interrupted` or
  `unreported`); such an Attempt adds nothing to the Task's, node's or verification reserve's
  charged tokens and still counts against the Attempt limits, and Attempts with reported usage
  are charged exactly as before. A Codex Attempt that ends with an `error` or `turn.failed`
  event names its classified cause, such as `Provider model at capacity (capacity)`, instead of
  the bare exit status. `af task show`, `af task list`, the browser's Tasks and Workers panes and
  `af task report` show such usage as unknown, never as 0 spend: a Tokens cell reads
  `1,200 (+1 unknown)`, the round's details name the cause, and the JSON documents carry the
  count. A usage observation, even one that reports 0 tokens, makes an Attempt's usage known,
  and `af task gc --apply` keeps the count in the collected Task's `af/TaskCollected@1`
  tombstone, so a collected Task still lists and reports `(+N unknown)`. Stores written by earlier releases read as before, with their recorded charges
  ([ADR-0143](docs/adr/0143-charge-zero-and-record-unknown-usage-when-no-usage-is-reported.md)).

- af now keeps a bounded, visible amount of disk
  ([ADR-0144](docs/adr/0144-hold-afs-disk-use-to-a-machine-budget.md)). A machine-only `[storage]`
  table (20 GiB `max_bytes` and a 10 GiB `min_free_bytes` floor by default; `AF_STORAGE__<KEY>`
  overrides it, and a repository's `.af/af.toml` cannot) bounds warm build keys, warm Workspaces,
  review campaigns, Task Stores and installed versions, evicting the least recently used entry first
  and never one in use or used within the hour, after every `af task run` and `af review run`.
  Age-based collection (`keep_days`, `keep_tasks`, `keep_campaigns`) runs on `af storage prune
  --apply`, or after every run with `auto_gc = true` (off by default), and reaches Stores this
  release cannot read and Stores made with `--state`, which `$XDG_STATE_HOME/af/stores.toml` now
  records; every removal opens its target from its configured root through descriptors, never
  following a link and never removing a directory that changed since it was measured, and an
  installed version is checked again under the lock `af self` takes to change the default or a pin.
  The sweep that ends `af task run` is recorded on that Task as a `storage_sweep` observation, shown
  by `af task show`. Below the floor on any volume af works on, or when one cannot be measured, a
  check reports `insufficient_disk`, a measurement fails with `insufficient_disk` without running
  its command, and a Worker Attempt is refused before any token is spent. `af storage` shows what af
  holds and `af storage prune [--apply]` reclaims it. A warm check with a native toolchain mapping
  now reuses one key instead of making a new one every Attempt (the key domain moves to
  `af.task-build-cache.toolchain/2`, so old keys are evicted once). Every check, review gate checks
  included, gets its own empty `HOME`, `TMPDIR`, `AF_CHECK_SCRATCH` and `XDG_CACHE_HOME`, removed
  after it: write to `$AF_CHECK_SCRATCH` or `$TMPDIR`, never `/tmp`. Provider probes run in a
  directory af makes for them, and af removes each Claude Worker Attempt's and probe's history from
  the Claude config directory (`keep_worker_transcripts` keeps it). It closes a finished Task's gate
  pull request and deletes its `af-gate/` branches (`keep_gate_pull_requests` keeps them) only while
  they still equal the Task's recorded repository, refs and commits, recording the result as
  `gate_cleanup` without changing the Task's result, and collects such a Task only after a cleanup
  is done.

## [0.11.0] - 2026-10-05

### Authority compatibility

Committed `.af/` policy from v0.10.0 keeps working as is. Remote Checks are opt-in twice: a check's `[checks.<name>.remote]` table is optional, and without an operator's machine-local mapping every check still runs locally. To move a project pin to v0.11.0, run `af onboard --refresh-lock --af 0.11.0`. This is a public alpha: compatibility guarantees begin at 1.0; persisted pre-GA Task and Campaign state is unsupported across upgrades, so finish or inspect a Task with the release that started it.

### Changes

- release: v0.10.0 (#154)
- Add af provider remove, and a d key for it in the Providers pane (#168)
- Sweep the sandbox directories a killed af process leaves in $TMPDIR (#169)
- Show TUI state in the brand's colours, as chips (#172)
- Pin af 0.10.0, and pin every release the workflow publishes (#173)
- Pin af 0.10.0 in .af/af.lock (#164)
- Fix executable onboarding and first-run guidance (#156)
- Open the TUI on a splash of three workers while it loads (#181)
- Add private-host Provider authentication (stage 1 of #122) (#171)
- Remote Checks: run a declared Task check in CI through a draft gate pull request (#178)

- Make the first review walkthrough executable with reviewed, locally committed authority and
  explicit policy, Base and candidate selectors; no remote push or Provider login is needed to
  inspect a plan. Clarify empty Change Sets and source-build versus signed-release pins.
- Select the software catalog profile explicitly in implementation entrypoints and keep tutorial
  Task requests outside committed source Snapshots. Exercise the documented Quickstart and
  generated tutorial through token-free planning in regression tests.

- Sandbox directories are named `af-sandbox-<pid>-…` under `$TMPDIR`, and every command that
  runs review or Task work (`af review run`, `af task start --execute`, `af task run`,
  `af provider doctor`) begins by removing the ones whose process no longer exists, finishing the
  removal before it exits. A sandbox is removed by the handle that owns it, so only a killed or
  aborted process leaves one behind, and a leftover tree that a Gate built into carries a whole
  `target/`: one development machine held 15 GB of them. The sweep keeps every directory whose
  process is still running and every directory the kernel preserved on purpose after an
  unconfirmed container cleanup (now marked `preserved` beside the tree), removes a tree only
  through directory descriptors opened without following links, touches nothing else under
  `$TMPDIR`, and reports what it removed in one stderr line.

- `af provider remove ID...` drops named Providers from the machine-local registry through the
  same locked, atomic publication `add` uses. Auth directories and their logins are left
  untouched, and the previous registry is preserved. It also repairs a registry made invalid by a
  deleted auth directory, runs in the invoking release from any repository, and refuses ambient
  IDs by name. In the browser, `d` on a registered Provider fills the `:` line with the command
  ([ADR-0136](docs/adr/0136-remove-a-registered-provider-by-id.md)).

- Add explicitly permissioned, private-host Provider authentication for browser-only setup and
  reauthentication, with Codex device approval, Claude code/callback support, bounded session
  state, recipient fencing and secret-free status. Generic setup login remains terminal-only;
  login never implicitly spends a model budget or resumes a Task
  ([ADR-0137](docs/adr/0137-permit-provider-logins-through-private-host-capabilities.md)).
- Include a runnable, consent-bound personal-chat host for validated one-time browser challenges,
  native Codex headless device login and Claude 2.1.289's exact unterminated prompt; reusable
  credentials remain native and ordinary af status stays challenge-free
  ([ADR-0139](docs/adr/0139-deliver-native-login-challenges-to-a-verified-private-requester.md)).
- Preserve native authentication failure categories alongside usage diagnostics and suppress
  credential-bearing failed output before ordinary capture, retaining exact parsed usage.
- Classify native login failures into closed response/proxy/TLS/rejection/transport states while
  keeping stderr private and bounded; retain the native lifetime guard and credential boundary.
  An absent or unstartable official CLI reports `provider_cli_missing` (exit 4).

- Remote Checks: a declared code check may add a `[checks.<name>.remote]` table (`executor =
  "github-pr"`, `workflow`, `required` job names), and an operator's machine-local mapping
  (`$XDG_CONFIG_HOME/af/remote-checks.toml` or `AF_TASK_REMOTE_CHECK_POLICY_FILE`) selects it per
  repository. Local checks run first; the kernel then builds two `af-gate/<task-id>/` branches
  from the Task's Snapshots in a private repository, pushes them without force, opens one draft
  pull request between them, waits on the declared workflow's `pull_request` run for that head
  commit, and accepts the result only after reading `refs/pull/<n>/merge` back as the candidate
  tree. Every remote fact is one `af/RemoteCheckEvidence@1`; a remote `CheckResult@1` names it
  instead of a command; every refusal is `not_run` with a named reason; the last 256 KiB of each
  unsuccessful job's log (1 MiB per check) is kept as the result's `stdout`; no record holds the
  push URL or the mapping's path. `af task show` prints the pull request, run, jobs, kept log
  excerpt and cleanup commands, and `--json` carries the evidence under `remote_checks`. Without
  a mapping nothing changes. This is the one operator-authorized exception to "publishing is a
  human action"; delivery still never pushes
  ([ADR-0140](docs/adr/0140-run-a-declared-check-through-a-gate-pull-request.md)).

- The TUI shows state in the brand's colours: chips of ink on blue (running), green (passed) and
  pink (failed or awaiting approval) on a Task's STATE, its stage marks, the progress in the bar,
  a Provider's STATUS and the Workers pane's Attempt counts, and an `error` chip before every
  error row. The status line turns pink while it carries an error, and the help header's worker
  is drawn in solid pink. Text on the terminal's own ground is never coloured, so every colour
  reads on a light or a dark terminal; `NO_COLOR` still leaves attributes only.

- This repository's own `.af/af.lock` pins `0.10.0` (it still pinned `0.9.0-rc.6`). From now on
  the release workflow pins each release it publishes, and `make check` fails when the pin falls
  more than one release behind `CHANGELOG.md`
  ([ADR-0138](docs/adr/0138-the-repository-pins-its-newest-release.md)).

- Bare `af` paints a splash a few milliseconds after it starts: the three workers on a conveyor
  belt, the one a Task block reaches lit in its colour, while the scope and its panes load behind
  it. The browser replaces it as soon as it has loaded, so `af` is never slower; outside a
  repository, where reading every Task Store takes seconds, the terminal no longer sits blank.
  `q` or `<C-c>` quits from the splash, and other keys typed meanwhile reach the browser.

## [0.10.0] - 2026-10-02

### Authority compatibility

Committed `.af/` policy keeps working as is.

### Changes

- release: v0.9.1 (#152)
- Fix Task writer lease under load, interrupted Workers, and unstartable Provider CLIs (#134, #135, #136) (#153)
- Research pipelines: warm checks, measure and compare, report Tasks, port bindings, store hygiene, and two verified research Tasks (#132)

- Ctrl-C (SIGINT) or SIGTERM during `af task run`, `af task start --execute`, `af review run`
  or `af provider doctor` no longer leaves Worker processes running after af exits. af stops
  and reaps every Worker process group, then ends by the same signal, so the shell reports 130
  (SIGINT) or 143 (SIGTERM). The interrupted Attempt is recorded as a failed, cancelled Attempt
  and keeps its charge. The Task is not finished; stderr says to resume it with
  `af task run TASK_ID`. A second Ctrl-C while stopping kills the remaining Worker groups and
  exits at once ([ADR-0129](docs/adr/0129-stop-task-workers-when-af-is-interrupted.md)).

- A live Task writer no longer fences itself with `Task writer lease is expired or fenced` on a
  loaded machine. The lease heartbeat now observes the lease through its own Store connection.
  It renews through that connection when the work still holds the shared one with 4 s of lease
  left. That connection waits at most 1 s for SQLite's write lock and retries with backoff, so
  neither a slow Store operation nor its write lock can outlast the lease. A renewal that
  commits after its lease expired is now refused inside the write transaction. A successor or an
  expired lease still fences and cancels the old writer, and is now seen without waiting for the
  held Store
  ([ADR-0128](docs/adr/0128-renew-a-live-task-writer-lease-through-its-own-connection.md)).

- A Provider CLI that cannot start is reported as a Provider installation failure instead of
  surfacing later as an unrelated Worker or credential error. A CLI cannot start when it is
  missing, not executable, or exits non-zero on its own `--version` check. `af provider status`
  marks the context `installation_failed` and exits 4, and `af provider setup` returns
  `provider_cli_missing`. Task Provider admission refuses the binding before any Worker is
  dispatched or any Attempt is charged. Each report names the Provider ID, the program path, the
  CLI's own first error line and the fix it suggests. A CLI that breaks after admission fails its
  Attempt as a Provider environment failure, not a model or credential failure
  ([ADR-0130](docs/adr/0130-report-a-provider-cli-that-cannot-start.md)).

- A Worker's draft reply may spell its `citations` and `repository_citations` in any order: the
  runner admits both sets in canonical order (sorted, unique) before validating the reply, so an
  author is judged on what it cited rather than on the order it listed it. This repository's
  `kernel/report` gives its author two Attempts.
- Store hygiene and the warm cache's two bounds (ADR-0135, package R5 of
  `docs/design/research-pipelines.md`; amends ADR-0131). `af task list --sizes` prints each Task's
  CAS bytes — those only it reaches and those it shares with another Task or Campaign record —
  and the Store's total; `--json` adds `sizes` to each entry and `store` to the document. `af
  task gc --older-than DAYS --keep N` previews, writing nothing, which finished Tasks beyond the
  newest `N` it would collect and why every other Task stays (`running`, `unfinished`,
  `writer_lease`, `bound_by`, `kept_newest`, `kept_recent`); `--apply` takes the Store's writer
  lock, is refused while any writer lease is live, appends one `task_collected` transition
  carrying `af/TaskCollected@1` per Task — referencing no artifact — and then removes every CAS
  object no uncollected record reaches, by a conservative walk through every digest a record
  spells. A stopped sweep is finished by the next run. A collected Task's projection stops at
  its tombstone: `af task list` and `af task show` print `collected <time>` with the retained
  summary (`af/task-collected-inspection@1` for `show --json`, a `collected` member on
  `af/task-list-entry@2`), `af task output`, `deliver`, `run` and `explain` refuse it, and replay
  never calls its removed objects corrupt; the browser lists the Tasks it can open. An append now
  rechecks, under the writer lock, that every object it references is still filed. `[warm]
  max_bytes` is now the eviction bound, applied before a check and after one whose result
  stands, and a new `[warm] hard_max_bytes` (twice `max_bytes` by default, at most 32 GiB) is
  the only bound that ends a running check with `warm_cache_bound_exceeded`;
  `TaskCacheObservationV1` records the acting `bound` and `af task show` prints it. New schemas
  `task-collected-v1.json`, `task-collected-inspection-v1.json` and `task-gc-v1.json`;
  `task-transition-v5.json`, `task-list-entry-v2.json`, `task-runtime-evidence-v1.json` and
  `code-task-policy-v1.json` gain the optional members. A Store without a tombstone and a policy
  without `hard_max_bytes` behave as before, except that such a policy's check now fails only
  above twice its `max_bytes`. A reader that loses an artifact to a concurrent sweep reports the
  Task as collected, a listing projects the uncollected Tasks before reading the tombstones, an
  opening Task re-checks every Task its bindings name under the writer lock, and a collected
  Task's row under `--sizes` carries a zero footprint.
- Bind any declared root port (ADR-0134, package R4 of `docs/design/research-pipelines.md`;
  amends ADR-0117). A Task file's `inputs` table may bind any root input the selected Pipeline
  declares — the one the Task file names, or else every captured Pipeline accepting its kind,
  alike — to a recorded, finished Task's result output whose artifacts verify in the CAS and
  whose type and cardinality equal the port's exactly; `requirements`, `base` and `continuation`
  stay refused by name, and `source`, `history` and `sources` keep ADR-0117's rules. Only result
  outputs bind: naming an Attempt's raw artifacts, runtime evidence or any other record is
  refused with a message saying so, and an exact `{ "artifact" }` reference binds only
  ADR-0117's three ports. A list of one to sixteen `{ "task", "port" }` references binds a `many`
  port in order, so `measurements` can take an experiment's `baseline` and `candidate`; a `one`
  port keeps its output's Snapshot ID, a `many` port bound from several outputs names none while
  each artifact keeps its own, and a list into a `one` port is refused. Every refusal names the
  port and both types before any Worker or Provider admission. The Store, the executor (for a
  `many` port the consuming contract declares `unbound`) and the Worker renderer accept such a
  Snapshot-less `many` input port; output ports keep the one-Snapshot rule. A port bound without
  naming the Pipeline must be declared alike by every Pipeline accepting the kind, else the Task
  file is asked to name one; a list bound to a `one` port has each reference judged before its
  shape; a bound `many` output records every artifact it holds; and `source`, `history` and
  `sources` are checked against the selected Pipeline's declaration at resolution. This repository's `kernel/analyst` and `kernel/report-verifier` schemas take the
  `snapshot_id` a bound Measurement or comparison carries.
  `af/TaskInputBindings@1` records a port's further outputs in an optional `also` list, absent
  for every single-reference binding, and `af task explain` and `af task show` print their
  existing binding rows once per output. `task-file-v1.json` gains the list form and
  `task-input-bindings-v1.json` the `also` list. The `builtin/report` starter's Worker schemas
  admit a `snapshot_id` on `comparison` and `measurements` values. A Task file without `inputs`
  is unchanged.
- Report Tasks (ADR-0133, package R3 of `docs/design/research-pipelines.md`). The built-in kind
  `report` selects a new installed profile: an author reads the source Snapshot, the kernel
  renders its draft and resolves its repository citations against that exact Manifest, and an
  independent verifier on the same Snapshot accepts the report. Its captured policy is
  `af.report-task-policy/1`, named by `report_policy` in `.af/task-catalog.toml` (a newly
  declared `.af/report-policy.toml`). A Task file's `report_sources` captures
  `af/ReportSources@1` — the `af.document-sources/1` shape with zero to 256 entries, 256 KiB each
  and 512 KiB in total in a file of at most 640 KiB, the empty set when absent; the `sources`
  port is optional, and a Pipeline that binds nothing there seals against the empty set. An
  execute-checks Worker may add beside the source, never under a name the source holds. `af/DocumentDraft@2` adds
  `repository_citations` of `{ path, line? }`, spelled exactly as the Manifest spells them and
  rendered as `path` or `path:line`. The installed `report_seal`, `report_check` and
  `report_accept` operators record `af/ReportCheckReceipt@1` (with each failed citation's
  reason: `absent`, `directory`, `symlink`, `binary`, `line_out_of_range`),
  `af/ReportEvaluation@1` and `af/ReportVerification@1`, every one naming the source Snapshot;
  a verifier whose checks judged another Snapshot is refused at admission. An author whose
  effects are `read-source` and `execute-checks` gets ADR-0118's shell in a clone that seals
  nothing back. A report Task allows no `write-source`, has no `snapshot` output and is refused
  by `af task deliver` with a message naming `af task output --port report`; `af task show`
  prints the report's title, the verifier's outcome and the cited Snapshot. `af catalog init
  --profile report` emits the credential-free `builtin/report` starter, and this repository's
  `kernel/report` Pipeline with `kernel/analyst` and `kernel/report-verifier` is staged in
  `fixtures/kernel-report/` for installation into `.af/`. New schemas: `report-sources-v1.json`,
  `document-draft-v2.json`, `report-check-receipt-v1.json`, `report-evaluation-v1.json`,
  `report-verification-v1.json` and `report-task-policy-v1.json`; the catalog, Task-file,
  Task-kind and operator schemas gain the new fields, profile and operators. Document and
  implement Tasks are unchanged.
- Measure and compare (ADR-0132, package R2 of `docs/design/research-pipelines.md`). A code
  policy may declare `[measures.<name>]` — a command, 1 to 16 `repetitions`, `warm`, `wall_ms`
  per repetition and `metrics` of `{ key, unit }` in `ms`, `bytes`, `count` or `ratio` — and
  `[objectives.<name>]` — a measure, a metric, `lower` or `higher`, `min_improvement_ratio`
  (decimal text such as `"0.1"` or the integer 0 or 1; a float is refused because the parser has
  rounded it) and `min_repetitions`. The installed `measure` operator runs a measure against a
  fresh read-only Snapshot per repetition with a private `HOME`, `TMPDIR`, `XDG_CACHE_HOME` and,
  unless `warm = true` binds the Warm Check Cache, `CARGO_TARGET_DIR`. It re-verifies the source
  after every repetition and records `af/Measurement@1`: every run's elapsed time, exit status,
  output digests, the cache condition it actually had (warm or cold, bytes, and why when cold)
  and the metrics the command reported on an `af.measure-report/1` last line with the declared
  keys and units. A repetition the kernel ends at a time bound is recorded from the supervisor's
  typed ending as `timeout` or `deadline`, with what it printed kept, and a command a signal
  ended records no exit code. A failure (`exit`, `timeout`, `deadline`,
  `malformed_report`, `unit_mismatch`, `source_mutated`) stops the measurement and leaves no
  summary. The installed `compare` operator folds two Measurements into
  `af/MeasurementComparison@1` in exact decimal arithmetic: medians with an exact even-sample
  mean, signed improvements, ratios in lowest terms, and `improved`, `below_threshold`,
  `unchanged`, `regressed` or `inconclusive` per metric. It is `passed` only for `improved` on
  the objective's metric. The plan compiler refuses a measure node whose repetitions exceed
  `check_wall_ms`, undeclared measures and objectives, and mixed comparisons. `af task output
  --port comparison --format markdown` renders one table, `af task show` prints medians and
  conclusions, and `af catalog init --profile experiment` emits the `builtin/experiment`
  starter, whose evaluator runs only after passed checks and a passed comparison.
  `scripts/measure-release.sh` and this repository's `release_build` measure,
  `release_build_time` objective and `kernel/experiment` packages are staged in
  `fixtures/kernel-experiment/` for installation into `.af/`. New schemas:
  `measurement-v1.json` and `measurement-comparison-v1.json`; `code-task-policy-v1.json` and the
  operator schema gain the new tables and operators. A policy without them is captured, planned
  and shown exactly as before.
- Warm Task checks bind the kernel's rustup home and keep Cargo's home warm (ADR-0131 amended,
  package R1 of `docs/design/research-pipelines.md`). Under `[warm]` a check and its toolchain
  probe receive `RUSTUP_HOME`, from the kernel's own, else its `HOME`'s `.rustup`, and
  `RUSTUP_AUTO_INSTALL=0`. A rustup proxy therefore answers from the installed toolchain
  instead of downloading one into the check's fresh `HOME`. That download is what made the
  probe exceed its 30 s bound. `RUSTUP_HOME` joins the toolchain key, and where it came from,
  or why it is unset, is recorded. `build_cache` admits `cargo_home`, bound as `CARGO_HOME`
  beside `cargo_target` under one toolchain key and one shared `max_bytes`. A `cargo_home`
  holding `credentials.toml` is suspect. A declared `caches = ["cargo"]` supersedes it
  (`cargo_home:superseded`). Four verification findings are closed. First, the directories are
  measured again after every check, so a fast check that wrote past the bound fails with
  `warm_cache_bound_exceeded` too. Second, traversal is descriptor-relative
  (`openat`/`fstatat`, `O_NOFOLLOW`) and fails closed: an unreadable subtree makes a
  directory suspect before reuse and fails a check that left it. Third, `ensure()` reports a
  discard, and bytes are measured only after it, so a recreated directory is cold, never its
  old size. Fourth, every warm check, started or not, keeps one evidence group naming it
  (`TaskRuntimeEvidence@1` gains an optional `check` binding) with one observation per
  declared kind, such as `deadline_exhausted` or `cache_refused`. `af task show` never prints
  an unnamed line. A checked-in golden recorded by a kernel without this package pins every
  document of a Task without `[warm]`, and a fixture proves from the implementer's sandbox
  manifest, the sealed candidate, the derived Snapshot and the delivered tree that no cache
  byte reaches them.
- Warm Task checks (ADR-0131, `docs/design/research-pipelines.md` package R1). A code policy
  may declare `[warm] build_cache = ["cargo_target"]`, `caches = ["cargo"]` and `max_bytes`
  (default 8 GiB, at most 32 GiB). A `trusted_local` Task check then builds into
  `$XDG_CACHE_HOME/af/task-build-cache/<project>/<toolchain>/cargo_target`. The toolchain key
  digests the Snapshot's `rust-toolchain.toml`, `rustc -vV`, `cargo -vV`, the host triple and
  the check's fixed environment. The directory has one exclusive lock; a check that waits 60 s
  for it runs cold. It is bounded before, during (`warm_cache_bound_exceeded`) and after every
  check, and removed rather than repaired. Declared Cache Snapshots bind `CARGO_HOME` from the
  check's runtime directory. `[warm]` with `require_container = true` is refused at load. Each
  warm check records its own `TaskRuntimeEvidence@1` with one cache observation per kind, whose
  `kind` may carry a `:reason` suffix. `af task show` prints `check <name>: <ms> ms, cargo_target
  warm <bytes>` or `cold <reason>`. `schemas/code-task-policy-v1.json` is new. `scripts/verify.sh`
  honours a `CARGO_TARGET_DIR` that is already set. A policy without `[warm]` is captured, run
  and shown exactly as before. A check holds an exclusive lock over its whole toolchain key from preparation to the end of
  its removal step, the bound is measured over the whole key, a directory that is suspect once
  the check ended (a link, a special file, a forbidden `credentials.toml`, a root swapped for a
  link) fails the check with `warm_cache_suspect` and is removed under the lock, and a root that
  is no longer a real directory counts as above every bound. Every compile-time
  `CARGO_MANIFEST_DIR` in the workspace is now a fallback behind the run-time `AF_WORKSPACE_ROOT`,
  because a warm gate reuses test binaries compiled in the previous gate's sandbox, and a test
  refuses a new one; this repository bounds its warm cache at 16 GiB. Every operation below a
  toolchain key goes through the key directory's descriptor, never a path, so a check that swaps
  the key's parent for a link cannot redirect cleanup; the shared bound is measured over the whole
  key before and after every check and an eviction removes every kind below it; and an
  observation's `evicted_bytes` carries its `evicted_reason`, which `af task show` prints. Only the
  two warm kinds are ever locked and only the kernel's own lock files are exempt from the bound
  (they are truncated on acquisition), a policy whose kinds a Cache Snapshot supersedes still holds
  and bounds the key, and a check whose warm directory is suspect once it ended fails even when
  nothing was left to evict. Only the lock inodes the holder opened are exempt from the key's
  bound, the key directory itself must stay private and its held locks in place for a check to be
  accepted (a widened key is emptied before reuse, never repaired), and a check that holds the
  key is monitored and judged even when every declared kind is superseded. A held lock is exempt
  only at its own name with its own inode and must stay a single empty name; the key is made
  writable through its held descriptor before an eviction, entries are removed by their exact
  bytes, and an eviction that leaves anything behind is an error; every declared observation of a
  failed check carries the eviction and its cause. A lock's inode is judged a plain, singly linked
  file of this user at its name before acquisition writes through it, a key that a check renamed
  and recreated is displaced and suspect, eviction empties or drops the held locks and reports
  success only when nothing but sound empty locks remains, and suspicion outranks the byte count
  in the recorded cause. ADR-0131 states where these rules stop: `trusted_local` is not
  isolation, and the cache is honest as evidence, not a defence against a check acting on the host. A link or a
  directory at a lock's name is removed before the name is opened, and a waiter judges the inode
  again after acquiring the lock, before truncating it. A held lock a check grows counts toward
  the running bound, removal addresses every entry by its exact bytes, and a directory's
  `source_digest` no longer varies with the lookup's outcome.

## [0.9.1] - 2026-10-01

### Authority compatibility

Current-shape committed .af/ authority needs no edit for these fixes; updating the installed default does not change project pins. To adopt 0.9.1 deliberately, run af onboard --refresh-lock --af 0.9.1 online and review/commit the authority. Native Rust snapshots require an explicit captured request and operator mapping; absent mappings preserve cold setup. Pre-GA (0.x) Task/Campaign state has no cross-release compatibility guarantee and is not migrated; retain its original release to finish or inspect it.

### Changes

- Explain Task verification budget rejections (#145)
- fix: clarify review timeout scope and externalize read-only gate reports (#146)
- Keep Claude Task Workers running on Claude Code 2.1.285 and across its updates (#147)
- feat(tasks): pinned private Rust snapshots for native checks (#151)

- Infeasible Task verification reserves now report required and available tokens, Attempts and
  wall milliseconds, identify exceeded resources, and list each protected node's contribution,
  including Provider admission. These are declared allowances, not estimated runtime; admission
  rules and configured budgets are unchanged.

- Keep nextest CI JUnit reports outside read-only source trees during `scripts/verify.sh`,
  alongside the existing external Cargo target. Unique per-run report directories preserve
  failed-run evidence; temporary store-only tool configuration is removed afterward. Direct
  `make test` retains its existing report location and all test/profile settings are unchanged.
- Run `make check` and `scripts/verify.sh` as an unprivileged user, including in containers.
  The new sealed-source regression requires mode bits to deny writes; root or
  `CAP_DAC_OVERRIDE` bypasses that seal and fails the explicit precondition rather than
  silently skipping the regression.

- Correct the `af review run --timeout-secs` help: without `--file` (including the default
  routed run and explicit `--campaign`/`--pipeline`) it bounds each
  reviewer Attempt (default 1800 seconds, pinned in the Campaign manifest as
  `reviewer_timeout_seconds`), not the whole run; with `--file` it caps the whole Task at the
  lower of the flag and the file's `limits.wall_ms`. Timeout behaviour is unchanged.

- Claude Task Workers no longer fail with `Native billing usage is incomplete` on Claude Code
  2.1.285, whose final result counts requests in `modelUsage` that its top-level `usage` leaves
  out. A breakdown that no top-level counter exceeds is charged as the complete bill; a top-level
  counter above the breakdown is still refused
  ([ADR-0125](docs/adr/0125-charge-a-claude-model-breakdown-that-covers-the-top-level-summary.md)).
- An Attempt refused for incomplete billing now names the cause in its diagnostic, for example
  `Native billing usage is incomplete: Claude top-level and per-model usage cannot be reconciled`.
- A Claude Code or Codex update in the middle of a Task no longer refuses the Task's next model
  Worker with `Captured Task Provider identity is no longer current`. The Task keeps running the
  client executable it captured when it started, and moves to the installed client if the update
  removed that file; the account is still proven before every invocation
  ([ADR-0126](docs/adr/0126-keep-the-captured-native-executable-when-its-launcher-moves.md)).

- Native code checks can opt into pinned Rust from an explicit operator mapping; AF verifies and privately copies only that toolchain before dispatch, avoiding repeated rustup downloads in fresh check homes. Host Cargo/Rustup homes are not passed through, inherited Cargo subcommands remain available, and check writes are never promoted. Missing mappings preserve cold setup; invalid mappings fail closed. Trusted-local isolation is unchanged ([ADR-0127](docs/adr/0127-snapshot-pinned-rust-before-native-task-checks.md)).

## [0.9.0] - 2026-09-30

### Authority compatibility

Committed `.af/` policy from v0.9.0-rc.9 keeps working as is. To move a project pin to v0.9.0, run `af onboard --refresh-lock --af 0.9.0`. This is a public alpha: compatibility guarantees begin at 1.0; persisted pre-GA state is unsupported across upgrades.

### Changes

- Publish the tested v0.9.0-rc.9 CLI as the public alpha, available through the standard installer
  and `af self update`. Includes Task execution, sandboxed Review and the terminal browser.
- Mark the README as public alpha and document security support for the latest alpha.
- Add advisory Task preflight for lineage, budgets, and evidence (#142)

- Add an offline advisory orchestration helper, `scripts/task-preflight.py`, for original-source
  identity, declared admission/Worker allowances and explicit acceptance-evidence mappings.
  It reads native inspection exports without changing Task authority, budgets or acceptance;
  ambiguous replay, live reservations and semantic completeness remain explicitly unverified.

## [0.9.0-rc.9] - 2026-09-29

### Authority compatibility

Committed `.af/` policy keeps working as is.

### Changes

- release: v0.9.0-rc.8 (#126)
- af self update: keep unverified --version out of the latest cache; make a failed update unmistakable (#128)
- brand: the afactory design system for the README, the website and the TUI (#127)
- Bump jsonschema from 0.56.0 to 0.57.0 (#125)
- TUI: fast Workers open; list old-release Stores once; uix measures latency (#130)
- tui: the bare ? help opens with the pixel worker; CHANGELOG entry for the brand (#129)
- Halve the gate: parallel test processes, linked-once test binaries, a compile cache that hits (#131)
- Change notes per pull request under changelog.d/; CHANGELOG.md never conflicts (#140)
- providers: a 15-second Codex probe budget (#133)
- TUI: Pipelines read in batches; spawn-count guard; index flags do not hide drift (#138)

- The design system: `brand/` keeps the designer's wordmark (AFACTORY with three workers) and
  derives every asset from it with `brand/gen.py`; `brand/tokens.css` and `tokens.json` carry
  the palette, type, spacing and radii; `brand/README.md` is the brand book. The README opens
  with the banner; the tagline is "agent pipelines made fast". The browser paints its status
  line ink on the brand's blue and its errors pink where `COLORTERM` says the terminal takes
  truecolor, and as before otherwise (#127).
- The browser's bare `?` help opens with the pixel worker, the version and the tagline above
  the key reference.

- `make check` runs its tests one process per test across every test binary at once
  (`cargo nextest run --profile ci`), with `TEST_THREADS` set from the machine's cores; the
  five tests that assert against a fixed real-time budget run alone and first, listed in
  `.config/nextest.toml`. The longest tests are split one case per test, the eight largest
  crates link their integration tests as one binary under `tests/it/`, doctests are off (there
  are none), and debug information is line tables only. CI compiles through `sccache` keyed
  by rustc inputs, caches only the crate registry, links with `lld` on Linux, and lints in a
  job beside the tests
  ([ADR-0124](docs/adr/0124-run-tests-in-parallel-processes-and-link-them-once.md)). Measured
  on a 14-core developer machine: the test step 661 s to 289 s, a cold test build 58 s to
  46 s with 122 to 48 executables and 5.7 GB to 3.5 GB, the doctest step 22 s to none.

- The browser's Workers pane opens in a tenth of a second instead of most of one: it reads every
  committed declaration, prompt and lock with one `git cat-file --batch` and checks their drift
  with one `git diff --literal-pathspecs --name-only`, side by side, where it spawned about four
  git processes per Worker on every open (0.79s to 0.06-0.13s for 14 Workers on a loaded
  machine). A file name with `*` or `[` is now compared literally.
- The Tasks pane lists the Task Stores an earlier (pre-GA) af release wrote as one bar entry,
  `! N old Stores`, and one note saying where they are and that af does not read pre-GA state
  (ADR-0113), instead of an error row each. A Store refused for any other reason still shows its
  own error. `review_core::event::ANOTHER_RELEASE` is the phrase both sides share.

- The Codex status and subscription probes allow 15 seconds instead of 5. On a loaded machine
  (a full build, an IDE indexing) starting `codex` alone took long enough that `af task run`
  refused a healthy provider with `Codex subscription probe timed out after 5 seconds`, and
  provider tests failed in Task gates. Claude's structural probe already allows 30 seconds.

- The browser's Pipelines pane reads every committed pipeline, the catalog and their drift
  with the same two batched git calls as the Workers pane, instead of two git processes per
  pipeline. Tests assert both panes spawn as many git processes for 30 entries as for 2, so
  a per-item read cannot come back unnoticed.
- A declaration marked `skip-worktree` or `assume-unchanged` in the index is still marked `*`
  when its working-tree copy differs from `HEAD`: `git diff` does not compare such files, so the
  panes hash those, and only those, against the committed blob.

## [0.9.0-rc.8] - 2026-09-28

### Authority compatibility

Committed `.af/` policy keeps working as is; a source-writing Worker that declares `execute-checks` gets a shell, and only then (ADR-0120).

### Changes

- release: v0.9.0-rc.7 (#118)
- Give a source-writing Worker that declares execute-checks a shell (ADR-0120) (#119)
- The af browser's Tasks pane (docs/design/tui.md §5.5) (#120)
- TUI: the Workers pane (M4) (#123)
- TUI: hand af commands off from the : line (M5) (#124)
- Give a source-writing Worker that declares `execute-checks` a shell (ADR-0120): `worker_access`
  maps `write-source` plus `execute-checks` to `WorkerAccess::WriteSourceWithShell`, the Claude
  adapter grants `Read,Glob,Grep,Edit,Write,Bash` and Codex runs `workspace-write`, and the shell's
  process group dies with the Attempt. Candidate capture skips the scratch a shell leaves: paths
  under a top-level name the source did not hold, and new top-level dotfiles
  (`SealedSandbox::capture_snapshot_where`). A writer without `execute-checks` is unchanged. The
  kernel's `kernel/implementer` declares it and formats, lints and tests before replying.
- The browser's Tasks pane (ADR-0121, `docs/design/tui.md` package M3) lists the scope's Tasks
  under `running/`, `awaiting approval/`, `done/` and `failed/`, newest first, as
  `task-id  outcome  progress%`. The user scope adds one level per repository's Task state. A
  Store the binary cannot read is an error row naming its directory. One Task's pane shows TASK,
  PLAN and SNAP lines, one PROGRESS row per stage of the plan's graph order (`[ok]`, `[..]` with
  its attempt, `[!!]`, `[  ]`, with recorded wall and charged tokens), the TOKENS and TIME totals,
  and one HISTORY row per event. Every value comes from `af task list --json` and the
  `af task explain --json` document (`af task show --json` with the plan and its graph), or from an
  artifact they name. A running opened Task is read again about once a second off the key loop.
  `Enter` on a HISTORY row shows its artifact, `p` opens the Task's pipeline, `y` yanks the Task
  id and `R` reads again. The `af task show` builder is split from its printer, and
  `default_task_state` is the one spelling of the default `--state`. No `--json` document
  changes.
- The browser's Workers pane (ADR-0122, `docs/design/tui.md` package M4) lists the reviewer
  Workers and Task Worker packages `HEAD` commits under `.af/workers/`, `.af/task-packages/`,
  `.af/packages/` and `.af/vendor/`, grouped by source when more than one has Workers. The
  folder is read when it is first opened. One Worker's pane shows IDENTITY (its declaration and
  its `af.lock` or catalog pin, `unpinned` or `pinned elsewhere`), then STATE, then PROMPT
  (`reviewer.md` or `instructions.md` as committed, with `gf` opening the working-tree file).
  STATE counts the Attempts in this scope's Task Stores whose invocation ran a slot that the
  recorded plan binds to the Worker at the digest the committed pin records (other digests of
  the name on one `other` line), a Review shard's through the node that owns it, and a
  reviewer and a Task package of one name apart: reserved, settled ok, settled failed and
  released, plus the tokens charged and the wall time. Every open reads again. A drifted file is marked `*`, and a failed read of
  `HEAD` is shown above the last good entries. No `--json` document changes.
- The browser's `:` line runs `af` commands (ADR-0123, `docs/design/tui.md` package M5). A line
  that clap parses and the browser does not own (`:q`, `:cd`, `:scope`, `:e` and `:help` keep
  their behaviour) runs as a child of the running `af` executable, with exactly the parsed words
  as its arguments. It runs in the scope's root, inherits the environment, and carries
  `AF_DISPATCHED_FROM`, so it is never dispatched to another release. The browser releases the
  terminal, and the child's process group owns the foreground, so `<C-c>` stops the child, not
  the browser. The released screen then shows `af LINE: exit N` (or the signal) and waits for
  Enter. After it, the browser reads again the scope, the settings and the Tasks, Workers and
  Providers panes (without the charged probe), keeping what is opened. A line without a
  subcommand, which would open a second browser, is refused. `<Tab>` completes subcommands at
  every level from the clap definition, and a Task ID argument from the Tasks pane. In the Tasks
  pane, `r` prefills `task run ID --confirm-plan PLAN`, and `D` on a verified Task prefills
  `task deliver ID --branch af/ID --worktree ../ID --confirm` and a space, with the
  confirmation left to type. `D` on an unverified Task says why. No `--json` document changes.

## [0.9.0-rc.7] - 2026-09-24

### Authority compatibility

Committed `.af/` policy keeps working as is; `execute-checks` on a review Worker is opt-in.

### Changes
 Stage progress counts only records of the Task's current plan, so a refresh or a Review continuation that reuses node names starts from nothing; a dynamic Scatter's completion settles its parent; an invocation without a reserved Attempt is not shown running; a finished Task's elapsed and wall time end at its `finished` transition; a Task the Store lists but the pane cannot inspect refuses the Store with the cause instead of being grouped by a partial summary. Opening a Task that can no longer be inspected refuses its Store the same way; a HISTORY row opens the artifact its change is about by change kind (a revocation, not the decision; a report, not an event id); an existing state directory that is not a Task Store, or one the process may not read, is refused, never listed as empty (`task_execution::store_present`), a dangling `events.sqlite` link included. A load or `R` inspects every listed Task again rather than reusing a finished Task's cached summary. A state directory that exists but cannot be listed is refused; an opened Task awaiting approval is read live too, since the CLI may start it; `p` opens the package the committed catalog pins under the Task's Pipeline name at a fresh read of `HEAD`, never another file declaring that name; a Store refused on a live read closes its opened Task. A load or `R` re-resolves every recorded artifact as well; PROGRESS counts a failed stage only once no Attempt is left for it; `p` is refused when `HEAD` cannot be read; a refreshed Task's time ends at its last finish; the bar groups a Task by the phase its inspection read; opening another Task drops the previous one's live read; the user scope reads a symlinked Task state directory and refuses a link to nothing. A bar row's outcome and charge come from the same inspection read as its group, and a Store refused on a live read also closes an artifact opened from the Task's HISTORY. A reservation released before dispatch is not counted as an Attempt; a stage's charge takes an Attempt's highest recorded charge, a usage observation included even when it arrives after the settlement; a failed report of an unfinished Task leaves a stage with Attempts left open; a record newer than the last run report decides its stage, so a retry after a failed report shows; opening a Task rebuilds its bar row from the same read as its detail; cached summaries and artifact lookups are kept per Store, so one Store's reads never stand in for another's; a run report not superseded by newer records decides its stage over an older success (a later suppression shows skipped); `crates/af/tests/tui.rs` also drives the Tasks pane at 80x24 on a pseudo-terminal; `p` works again once `HEAD` reads again after a failure; the TASK line cuts a long id before it hides the goal; a stage's latest settlement decides its mark (a newer failure after a success is failed); a node suppressed for a missing upstream stays open while the Task can still recover; a HISTORY artifact the Store cannot give back refuses the Store.
- release: v0.9.0-rc.6 (#107)
- Name the CLI crate after its binary: crates/af (#108)
- Bump base64 from 0.22.1 to 0.23.1 (#103)
- Bump the cargo-minor-and-patch group across 1 directory with 3 updates (#101)
- test: stop reporting a reaped descendant as live after cancellation (#109)
- Take the toml, toml_edit and jsonschema updates, parsing TOML documents as tables (#111)
- Bump toml from 0.8.23 to 1.1.6+spec-1.1.0 (#102)
- Bump toml_edit from 0.22.27 to 0.25.15+spec-1.1.0 (#105)
- Bump jsonschema from 0.26.2 to 0.56.0 (#104)
- Make Provider onboarding safe for agents (#112)
- Remove pre-GA legacy, migration and compatibility code (#114)
- Keep .af/ to declarations: layout table, undeclared-path report, Task input bindings (ADR-0112..0114) (#113)
- Pin Opus 5.5 and GPT-6 Sol defaults (#116)
- Fix source install adoption by af self (#115)
- Bare af opens a vim-native TUI; review Workers may run a shell (execute-checks) (#117)
- Bare `af` at a terminal opens a read-first, vim-shaped browser (ADR-0119,
  `docs/design/tui.md` package M1). On a pipe, bare `af` still prints help to stderr and exits
  2. The scope comes from `config::load`: the user scope outside a repository, the project scope
  inside one, or `af --repo DIR`. A 28-column folding bar holds `providers/`, `workers/`,
  `pipelines/` and `tasks/`. Beside it, the Settings pane shows the layer table and the effective
  values with their origins, as `af config paths` and `af config show --origin` print them, and
  `e` opens a layer with `af config edit`. The Providers pane shows the `af provider status`
  columns with a bar per quota window, and `R` runs the bounded usage probe off the key loop. The
  Pipelines pane shows, verbatim, the `af task explain --tree` text of a token-free plan compiled
  as `af task plan` compiles one, into a scratch Store; the status line shows the highlighted
  slot's Worker binding. The Workers and Tasks panes arrive in later packages. `:` lines are
  parsed by the CLI's own clap definition. The terminal runs through `rustix::termios`, an
  existing dependency, instead of the planned `crossterm`. No `--json` document, schema or
  fixture changes. Discovery under `.af/task-packages/` walks every real directory, however deep, and keeps walking below a package. Escape sequences split across terminal reads decode whole (`tui::keymap::Decoder`), and a lone `ESC` is Escape only after a read brought nothing. Outside a repository the user scope never opens a directory layer, so a broken `.af/af.toml` above a plain directory cannot block it. `af --repo DIR` with no subcommand is exempt from pin dispatch like bare `af`. The bar lists the pipelines `HEAD` commits and reads every declaration from `HEAD`, the authority a preview compiles, marking a working-tree file that differs; a package the kernel refuses to plan shows its declared contract; a review Pipeline shows its committed declaration. `af config edit user` names the user layer without reading the ladder, so a directory layer that does not parse cannot block it. `e` on a highlighted layer opens that exact file, so two present directory layers cannot swap; a settings refresh or an editor hand-off whose reload fails says the settings are stale and why, instead of calling them refreshed; the Worker-binding status follows a modified package's notice row; a malformed escape stream is bounded and dropped through its terminator. Git runs for the pipelines pane with a cleared environment and an allowlist, so an inherited `GIT_DIR` cannot redirect it; a failed read of `HEAD` is an error above the last good entries, not an empty catalog; entries are bound to one resolved commit and read again before a preview when `HEAD` moved; a package is previewed only when the committed catalog pins its name at that file; an editor hand-off refreshes the opened pane; the status line yields the breadcrumb before cutting a binding or an error at 80 columns. A preview compiles the exact commit its entries were read from (`plan_tree_preview_at`), and a result for a commit the pane left is dropped; drift is judged by `git diff` (bytes, mode, existence); a failed `HEAD` read is shown on an opened entry too and nothing is compiled from stale entries; a scope change drops the previous repository's entries; the terminal's panic hook restores the screen only from the thread that owns it. `R` acts on the bar's selected node while the bar has focus; an editor hand-off from the bar refreshes that node's pane too and the bar follows; opening an entry the new `HEAD` no longer commits falls back to its folder; a failed reload after an editor is reported as stale settings; an unborn `HEAD` is told apart from a branch naming a missing commit. The kernel's review-light reviewers get two Attempts each, so a malformed reply is retried instead of ending the round. A toplevel is an ancestor whose `.git` git would open, not any path so named; a cancelled provider probe is forgotten and the last complete inventory stays; a modified pipeline's bar label carries `*`; a reload that finds the place became another scope enters it and drops the old entries.
- Let a review Worker that declares `execute-checks` build and drive the candidate (ADR-0118). A
  model Worker whose `roles` contain `review` and whose effects are
  `["read-source", "execute-checks"]` now runs in the same `Mode::EphemeralWrite` clone that
  AF-owned preparation uses, with its readable Review inputs, instead of a read-only tree. The
  Claude adapter adds `Bash` to its adapter-owned `--tools` and `--allowedTools` and keeps
  `--safe-mode --restricted --permission-mode dontAsk --strict-mcp-config`. Codex runs
  `-s workspace-write` rooted at the sandbox. The model process's whole group is killed when it
  exits, so a shell child cannot outlive the Attempt; wall-clock and token bounds are unchanged.
  Nothing is sealed back. At `finish` every Snapshot entry must be byte-identical; anything the
  reviewer added — build output, its harness, the dotfiles tools write into `HOME`, which is the
  sandbox root — is discarded with the clone and is not a source edit.
  Any source edit fails the Attempt with a diagnostic naming the changed paths, and a read-only
  Worker's refusal names its paths the same way. The adapter's `writable: bool` became the
  kernel-derived `review_runner::task::WorkerAccess`, computed from the captured effects by
  `review_pipeline::task::source::worker_access`, so no package or `.af/` policy can name a tool.
  Existing Workers derive exactly the access they had; fixtures and `--json` documents are
  unchanged. A command Worker declaring the same effect runs under the process-group-killing
  exit policy too, so a background child it starts cannot outlive its Attempt
  (`crates/review-runner/tests/task_command_process_group.rs`).
- Kill a supervised child's process group before reaping the child, not after: a reaped pid is
  free for reuse, so the late `SIGKILL` could land on an unrelated process that had just been
  spawned into its own group under the recycled id — on a loaded machine, a fresh `git rev-parse`
  dying with an empty stderr. `review-process` now observes the exit without reaping
  (`waitid(WNOWAIT)` on Linux, kqueue `NOTE_EXIT` on macOS and the BSDs), routes every group
  kill through the unreaped leader, and reaps last on every path — deadline, cancellation and
  held-pipe cleanup included; the provider probes poll the same way, ending a probe's group
  before reaping it. A failed git command with no stderr now reports its exit status, so a
  signalled git reads as signalled. The two provider lock files are opened with a
  bounded retry on the spurious `ENOENT` APFS returns to a concurrent `openat(O_CREAT)`.
- Declare the `.af/` layout once and keep Task files out of git (ADR-0115): every canonical entry
  under `.af/` — its kind, its writer of record, whether git versions it and what it holds — is
  now one table in `review_config::layout`, and `layout::classify` answers whether any
  repository-relative path is declared or undeclared. `af help config` renders that table and one
  paragraph saying what never belongs under `.af/` and where it lives instead, and the old claim that `af init`
  gitignores `af.local.toml` is gone — there is no `af init`, and no command writes a `.gitignore`. A test walks every production source under `crates/*/src` and
  fails on any `.af/` path the table does not declare, which added `document-policy.toml`,
  `packages/`, `artifact-reuse/`, `cache/` and the in-memory-only `task-compat/` to the declared
  set. `af task plan`, `af task start --file`, `af review plan --file` and `af review run --file`
  now warn on stderr, after capture, when the Task file resolves inside the repository and `git
  check-ignore` does not ignore it, naming the file and `$XDG_STATE_HOME/af/tasks/`. The warning
  is advisory: exit codes, stdout and every `--json` document are unchanged, and a Task file that
  is gitignored or outside the repository draws no warning.
- Report undeclared `.af/` paths and let a project refuse to deliver them (ADR-0116):
  `review_config::layout::classify_manifest` groups every `.af/` path of a captured Snapshot
  manifest into declared and undeclared, with a path count and a byte total for each. It is a
  pure function of the manifest and the L1 table — it reads recorded entries, never a working
  tree or a sandbox, and judges a path by its decoded bytes while keeping the manifest spelling —
  so the same Snapshot answers the same on every machine. `af task plan` and `af task start` now
  print one advisory line naming the count, the byte total and up to ten paths, and carry the
  whole group in a typed `undeclared_af_paths` field of the `--json` document; `af task deliver`
  records it in `af/task-delivery@1` beside `ignored_paths` and prints it in the delivery
  summary. A new project policy `[delivery] undeclared_af_paths = "warn" | "refuse"` in
  `.af/af.toml` defaults to `warn`; under `refuse`, delivery fails before the prepared record and
  before any Git mutation, naming every undeclared path and leaving no branch, no worktree and no
  record. The policy is captured into the Task's project policy identity at plan time and read
  back from that record at delivery, so editing `.af/af.toml` afterwards cannot change an
  admitted plan, while the default is not written down and moves no existing policy identity.
  Nothing is removed: Snapshot identity, the delivered tree and `ignored_paths` are exactly what
  they were, receipts written before the field deserialize with an empty group, and a repository
  whose authority tree is fully declared reports nothing at all.
- Decide how a Task file binds a root input port to a recorded Task's output (ADR-0117, proposed;
  documentation only, no behaviour changes yet). A Task file gains one optional `inputs` table
  mapping `source`, `history` or `sources` to `{ "task": "<task_id>", "port": "<output port>" }`
  or to an exact `{ "artifact": "sha256:…" }`, so chaining implementation to repair to review no
  longer means exporting a candidate tree and reviewer results to files that then ride along in
  every later Snapshot. References resolve once, at plan time, from the `--state` Store into exact
  artifact IDs in the compiled plan, so resume, retry and replay never read the referencing Task
  file again; type and cardinality are checked against the port before any Worker or Provider
  admission, and the compiler's existing root-input check remains the one that cannot be
  bypassed. The referenced Task must be recorded and finished with the named port in its result,
  but need not be verified — the reference carries provenance only, and no acceptance,
  verification, plan approval, delivery or budget authority crosses. A bound `source` that is
  already a root capture is carried verbatim and delivers as usual; a derived one — what a
  `snapshot` output is — is republished as a root Snapshot over the identical Manifest with a new
  `af.task-source-origin/2` origin that names the referenced Task, result and port and carries no
  `source_revision`, so `af task deliver` refuses it for the one honest reason: a derived tree has
  no commit for the target's `HEAD` to equal. ADR-0031's exact comparison is unchanged. The Task-file shape,
  the display in `af task explain` and `af task show`, and the implementing package's crates,
  types and tests are written up in `docs/task-execution/task-inputs.md`, linked from
  `docs/README.md`.
- Bind a Task input port to a recorded Task's output (ADR-0117, accepted; the behaviour the
  entry above decided). A Task file's optional `inputs` table now resolves at plan time, from
  the `--state` Store only, into ordinary root ports: the referenced Task must be recorded and
  `Finished`, its result must read and validate, the named port must be in `result.outputs` and
  every artifact it names must verify in the CAS, and the recorded type and cardinality must
  equal the destination port's exactly — a `many` output never binds a `one` port however many
  artifacts it holds. `requirements`, `base`, `continuation` and any other name are refused by
  name. Every refusal is an ordinary Task-file input error naming the Task and the port, exit 1
  with `af/error@1` under `--json`, raised while the revision is still being built and therefore
  before any Worker dispatch or Provider admission. A bound `source` that is already a root
  capture is carried verbatim; a derived one is republished as a root Snapshot over the
  identical Manifest with a new `af.task-source-origin/2` origin and a new `af/SourceTree@1`
  envelope, and a parentless generation-2 Snapshot referenced again is carried verbatim, so
  nothing is re-rooted twice. `history` and `sources` carry the referenced artifact ID verbatim;
  a bound `history` suppresses the `empty_review_history` root default and a bound `sources`
  makes `document_sources` unnecessary. One `af/TaskInputBindings@1` artifact records the
  binding from `TaskRevisionV1.provenance.input_artifact_ids`, written only when the Task file
  carried an `inputs` table; `af/TaskRevision@1` is unchanged and a Task without bindings keeps
  its exact revision, plan and `--json` documents. `af task explain` annotates the `IN` line and
  `--tree` adds `BOUND` rows, `af task show` prints one `bound <port> <- …` line and advances
  its `--json` document gains an `input_bindings` field only when a binding exists, which the
  self-optimizer's AF history adapter admits without changing how accounting is read. `af task
  deliver` reads either origin generation and refuses a re-rooted source before the prepared
  record and any Git mutation, naming the referenced Task and port or the artifact ID: a derived
  tree has no commit for the target's `HEAD` to equal. ADR-0031's exact comparison is unchanged,
  and no acceptance, verification, plan approval, delivery or budget authority crosses a Task
  boundary. One limit is recorded rather than worked around: a bound `history` feeds a Pipeline
  that *reads* the ledger, not one whose Review would continue the predecessor's Round, because
  restoring a Round recomputes it and that recomputation requires every reviewer result to
  retain the current Task's `af/Requirements@1` — a rule this change does not relax.
  `docs/task-execution/task-inputs.md` says so and the fixture is built that way. Seven review
  findings were then repaired in place, each with the regression its reviewer asked for: a bound
  `source` is admitted only when the referenced envelope's payload, its `subject_snapshot_id` and
  the recorded port name one Snapshot whose origin belongs to the tree it describes; a refreshed
  revision keeps the `af/TaskInputBindings@1` record while replacing only its requirements
  artifact, and the Store's refresh validator derives the same expected list; selection preserves
  that record alone, so a Task with other non-port provenance and no `inputs` table keeps
  byte-identical revision, plan and inspection documents; the Claude usage probe observes its
  leader's exit without reaping and ends the process group before waiting, so a same-group
  descendant cannot outlive it; every untrusted label a refusal echoes — destination port,
  Task ID, output port, artifact spelling and the bindable-port reason — goes through the
  preview's display sanitizer; the `af/task-inspection@11` schema gains the optional `input_bindings` property. A command Worker declaring the same effect runs under the process-group-killing exit policy too, so a background child it starts cannot outlive its Attempt (`crates/review-runner/tests/task_command_process_group.rs`).

## [0.9.0-rc.6] - 2026-09-21

### Upgrading from 0.x

- GA reads only what GA writes
  ([ADR-0113](docs/adr/0113-ga-reads-only-what-ga-writes.md)). Review Campaigns and Tasks that a
  0.x release wrote are not supported (they may be refused or misread): that covers everything
  under `$XDG_STATE_HOME/af/review/` and `$XDG_STATE_HOME/af/task/`, and any directory passed with
  `--state` or `--state-root`. Before upgrading, finish or abandon in-flight Campaigns and Tasks
  with the release that started them, then delete that state. Committed `.af/` files are read only
  in the shapes this release accepts. A key or shorthand that only an earlier release wrote is
  refused: delete the refused key by hand, because `af onboard --refresh-lock` cannot repair a
  file it cannot parse.
- Removed `af review tui`. It read Worker pins only from the lock's legacy `[reviewers]` table,
  so it failed on every lock this release writes. The subcommand is now a usage error, and the
  release no longer ships its `af-review-tui.1` man page.
- Removed `af onboard --migrate` and the `.review/` to `.af/` conversion; the retired `.review/`
  layout is not read at all. The flag is now a usage error. `af onboard` on a repository that
  still carries `.review/` scaffolds `.af/` as for any other repository, a `.review/…` pipeline
  path gets the generic "must live under `.af/pipelines/`" error, and Campaigns whose manifests
  pinned `.review/` paths (af 0.7 and earlier) can no longer be resumed, reported or compiled into
  a Task.
- `.af/af.lock` no longer has a `[reviewers]` table or the 0.7.1 top-level `af_version` key, and
  `.af/af.toml` no longer has `[worker.*]` tables: this release refuses a file that still carries
  them, so delete those lines by hand; `af onboard` no longer writes `[reviewers]` or
  `[worker.*]`. Worker pins live under `[workers]` and the release pin under `[af]`, as before.
  A Worker package's `reviewer.toml` must now declare `subjects`; an omitted list no longer means
  whole-tree only.
- `af review run|plan|render`, the `af review` shorthand and `af provider doctor` no longer accept
  `--authority REV` or `--light`; both are usage errors now. Write `--policy-rev REV`, adding
  `--base REV` for a diff pipeline (a whole-tree pipeline still refuses `--base`), and drop
  `--light`, which only restated the default. The `af/review-plan@1` document no longer carries
  `selectors.compatibility_authority`, and the text plan drops its `compat` line.
- `af provider setup` no longer starts an official Provider CLI login on its own — add
  `--login`, and run it at an interactive terminal — and `af provider status` no longer probes
  subscription and quota windows unless asked with `--usage`. Both print the command or flag to
  use, so an existing habit fails loudly rather than silently. This is the machine-local
  `af provider` surface, not repository authority: the machine-local registry stays version 1,
  and its transaction, lock, publication and recovery protocol is unchanged.
- Default Campaign state resolves only the opaque `c-<id>` directory under
  `$XDG_STATE_HOME/af/review/campaigns/`; a directory there named by the label (the layout af 0.4
  and earlier wrote) is no longer a fallback. `af review campaigns|gc --state-root` still list an
  explicit `--state` directory named by its label. A Campaign you placed under that root yourself
  with `--state …/campaigns/<label>` must keep being addressed with `--state`: omitting it starts a
  new `c-<id>` Campaign, and `af review campaigns|gc` then refuse the root because one label holds
  state under both names.
- Removed `af help trust` and its `af-trust.7` man page, which described an `af trust` command that
  never shipped.
- `af self` and `install.sh` no longer install, activate or dispatch to releases older than 0.8.0,
  the first release with a signed `SHA256SUMS`: `af self install 0.7.x` (or a 0.8.0 release
  candidate) is refused, and a project whose lock pins one runs the current `af` instead, with a
  warning. A binary that embeds the release key, and `install.sh` with `minisign` on PATH, now
  refuse any release whose `SHA256SUMS` is unsigned, instead of accepting a pre-0.8.0 release on its
  checksums alone.
- The pre-rename `~/.config/afactory/` directory is no longer read, and nothing warns about it:
  move `providers.toml` and `caches.toml` from there to `~/.config/af/` (or
  `$XDG_CONFIG_HOME/af/`), or `af` finds no provider registry and no cache policy. Setting
  `AFACTORY_CACHE_POLICY_FILE` is no longer an error; it is ignored, so use
  `AF_CACHE_POLICY_FILE`.
- `af task list`, `af task show` and `af task deliver` read only the common `events.sqlite` Task
  store. Implementation Tasks that af 0.8.x and earlier kept in `tasks.sqlite` no longer appear,
  `af task show` no longer emits `af/task-inspection@1`, and delivery no longer knows the
  `refs/afactory/deliveries/<task>` ownership ref. In `af/task-inspection` and `af/task-list`
  output, every delivery preparation and receipt now carries `result_id` and every receipt carries
  `ignored_paths`, as this release always wrote them; the published schema requires both, and a
  Task whose stored receipt lacks one is refused.
- `af task start` now requires `--file`: `--kind implement --goal …` and `--pipeline` are usage
  errors. The fixed implementation v1 format they read, `.af/pipelines/implement.toml` with its
  `.af/workers/` implementer and evaluator packages, is no longer read, and `.af/af.toml` no longer
  accepts `defaults.task_pipeline`: every `af` command refuses a project file that still sets it,
  so delete that line by hand. The `implement` pipeline, its two Worker packages and their pins in
  `.af/af.lock` are then unused and can go too. Run implementation Tasks from a Task file against
  a Task catalog instead; `af catalog init --profile software --destination <new-dir>` creates a
  new starter directory with a runnable catalog and Task files. The `make pilot-check` target is
  gone; `make check` runs the same delivery and recovery tests.
- A Task catalog Worker's `worker.toml` can no longer declare
  `runner.kind = "legacy_task_command"` with its `protocol` and `legacy_budget_tokens` keys: the
  catalog refuses such a package. That runner spoke the fixed implementation v1 Markdown and
  verdict protocol. Declare a `command` or `model` runner instead, which reads
  `af.worker-request/1` and replies with `af.worker-reply/1`. Worker context is always
  `af/TaskContext@1`; `af/TaskContext@2` is neither written nor read.
- Task Review has one generation. A Task catalog whose `[review]` table omits `generation` now
  captures `af.review-task-policy/2`, the same policy as `generation = 2`, instead of generation
  one; any other value is still refused. Reviewer packages must use the generation-two ports: an
  `assignment` input of type `af/TaskReviewAssignment@1`, a `subject` of type
  `af/TaskReviewSubject@2`, and a `review.kernel/ReviewerResult@2` result that lists
  `dispositions` (one per assigned prior Finding) instead of `disputes`. The Review pipeline wires
  each reviewer's `assignment` from `review-bind`. A package with the old
  `af/TaskReviewSubject@1` or `review.kernel/ReviewerResult@1` ports, or without an assignment, is
  refused at planning, so update it together with its pin. The `af/TaskReviewSubject@1` contract
  and its `task-review-subject-v1.json` schema are gone.
- Task execution records have one encoding per record kind: the combined `prepared` record is
  gone, and an Attempt's context is bound through separate `reserved` and `context_bound`
  records. Settlements and usage observations carry decimal-string charges.
  `af/TaskTransition` drops `revision_recorded`, which no release wrote, and
  requires `revocation_id` on `approval_revoked`, which this release always writes.
- `af self optimize` history sources: the `af` adapter reads only the `af/task-inspection`
  receipts that `af task show --json` prints and refuses any other line, including the
  `af.task-event/1` event export that no af command produced. The `af`, `codex` and `claude`
  adapters no longer read normalized records (receipted as `legacy-normalized-v1`): `af` refuses
  such a line, and `codex` and `claude` take no observation from it. Label such a source
  `adapter = "external"` and give it a new `source_id`, because a retained source cannot change
  adapter. Report-only and `--experiment` requests now derive their `optimize-…` Task ID
  the same way light requests do, so re-running one whose capture an earlier release took starts a
  new Task.
- `af/TaskRuntimeEvidence@1` cache observations no longer carry `layer` and `result`, which were
  always `dependency_preparation` and `prepared`, and a runtime span's `kind` is `check` or
  `dependency_preparation` only. `task-runtime-evidence-v1.json`, and the `af/task-inspection`
  schemas that embed it, are narrowed to match, so runtime evidence an earlier release recorded no
  longer decodes.
- Self-optimizer contracts are narrowed in place. `af/OptimizationEconomics@1` drops
  `cache_results`, a per-kind `hit`/`miss`/`unknown` map that duplicated `cache_economics`: read
  `cache_economics.<kind>.hits`, `misses` and `unknown_results` instead.
  `af/OptimizationResult@1` and `af/OptimizationReport@1` drop the constant
  `live_demonstrations: "pending"` field, and optimize Task requirements no longer carry it; the
  Markdown report replaces its "Milestone gates" section with one plain sentence saying live paid
  demonstrations and adoption observations are still pending. A result `conclusion` is
  `validated`, `rejected` or `recommendation_only` (never `inconclusive` or `no_change`), and an
  `af/OptimizationVerification@1` `profile` is always `candidate`. The `af/ExperimentalSlot@1` and
  `af/ExperimentTrialResult@1` contracts and their `experimental-slot-v1.json` and
  `experiment-trial-result-v1.json` schemas are gone. An experiment arm Worker that declares an
  `execution_configuration` input is now refused like any other unavailable input instead of
  having it silently dropped. Optimizer artifacts an earlier release stored may no longer decode,
  and native observations that older captures stored under source-dependent IDs are no longer
  merged, so replaying such a history can count them twice.
- Published schemas are narrowed. `campaign-manifest-v1.json` now requires
  `check_timeout_seconds` and `git_timeout_seconds`, which every current Campaign manifest already
  carries; a manifest from a release that predates them no longer loads. The schemas also drop
  values that no release ever wrote. A dirty `SourceSnapshot@1` capture `boundary` is always
  `revalidated` (`filesystem_snapshot` is gone), and a Gate Execution Binding's
  `provided_isolation` in `run-report-v6.json` and `run-event-v1.json` is `none` or `container`
  (`process` is gone). In `task-contracts-v1.json`, and every schema that
  embeds its Task phase or result, a Task phase is never `resolving`, `planning` or `verifying`, a
  Task result's `execution` is `completed`, `incomplete` or `exhausted` (never `blocked` or
  `cancelled`), and the unreferenced `reviewConclusion` definition is gone.
- A Codex Task Worker's reply is read only from the `-o` last-message file that `codex exec`
  writes (codex-cli 0.147.0 always writes it). The Task adapter no longer falls back to the last
  `agent_message` event on stdout, so with a codex CLI that does not write that file the Attempt
  fails with "Codex Worker returned no final message"; the usage it reported is still charged.
- Source Manifests have one path spelling. The `path_encoding` field (`legacy_v1` or
  `percent_v2`) is gone: every path is spelled the way capture already spelled new trees, so a
  path that starts or ends with whitespace, or holds a space together with a `%` or non-UTF-8
  bytes, is percent-escaped (a leading space, as in `" notes.md"`, is percent-escaped to
  `%20notes.md`, and `a%b c` becomes `a%25b%20c`). That now
  includes a file a reviewer or Worker creates during a run, which a sandbox seal, warm workspace
  scan or Task delivery spelled literally when the baseline was an ordinary tree. A Snapshot's
  content digest hashes the stored spelling, so ordinary trees keep their digests, but a tree
  with such a path gets a different Snapshot digest than an earlier release gave it. ADR-0024 is
  superseded by ADR-0113 and removed.
- `af` builds and runs on Linux and macOS only. A source build for any other host, including
  Windows and the BSDs, now stops with a compile error. It no longer compiles fallbacks that
  skipped read-only sandboxes, process-group kills, symlinks or executable bits. The release
  targets and `install.sh` are unchanged.
- `af review report` no longer has a `spend` section: the JSON of `af/review-report@4` drops the
  `spend` array (the schema no longer lists it), text output drops its `Spend:` block, and
  Markdown drops its `## Spend` table
  and `### Attempts` list. They described only Attempts of the pre-Task executor, so for a Round
  a Task hosts they were empty or held a zero-token placeholder row; `task_accounting` reports
  those Rounds' Attempts, usage, wall-clock and caps. `RunReport@1` and `RunReport@2` events
  are neither written nor read, so a Campaign whose log holds one can no longer be run, reported
  or listed. The unused `run-report-v2.json` and `review-report-v2.json` schemas are gone.
- The retired shell review harness is gone from the repository: `compat/legacy-harness/`, the
  `fixtures/synthetic/` corpus generated from it, and the `fixtures/legacy/` private-corpus
  tests. `make fixtures` and `make review-kernel-test-corpus` no longer exist, and `make check`
  no longer regenerates the corpus. A Campaign event log that holds an artifact-less
  `FindingReported@1` (the `"imported": true` shape that only the unused `ledger.jsonl` importer
  wrote) no longer replays, and `af review ledger`, `af review show` and `af review report` no
  longer print an "unavailable: legacy import" placeholder.
- `af review run` and `af provider doctor` run every Campaign on the common Task runtime; the
  pre-Task executor they fell back to is gone. A Campaign whose log holds events only that
  executor wrote (`RunReport@3` to `@5`, Cold Closeout or Session Snapshot events, from Rounds run
  by af 0.9.0-rc.0 or earlier) is refused with "Campaign predates the common Task runtime
  (af < 0.9); start a new Campaign"; one that holds its reviewer Attempt, Provider Operation or
  broker events no longer replays at all (see below). A Campaign whose first Task capture failed
  now retries capture on the common runtime, including after `--restart-round`,
  `af review policy-time advance`, `af review evidence add` or `af review demand waive`, where it
  used to run on the pre-Task executor. `--resume-provider` is gone and is now a usage error
  (exit 2); it only continued that executor's fenced Provider Operations, and the common path
  already refused it. The `af/review-outcome@1` and `af/provider-doctor@1` documents, which only
  that executor printed, are no longer produced: Providers are admitted by the Review Task's own
  probe Attempts, and doctor prints `af/provider-doctor@2`. `af review run` no longer requires
  `HOME` up front. `af review report`, `ledger` and `campaigns` count only Task Attempts toward a
  Campaign's wall-clock, so a pre-Task Campaign's report no longer shows one. ADR-0016 is
  superseded by ADR-0113 and removed. A `--restart-round` before the Task exists now keeps
  Round 1's original prior Finding Set even when the candidate changed, so the Task captured on
  the new epoch resumes; each later run used to fail with "restarted Review changed its original
  prior sets or adjacent epoch".
- The pre-Task executor's Campaign event types are gone from the event vocabulary and from
  `run-event-v1.json`: `AttemptAdmitted@1`, `AttemptDispatched@1`, `AttemptFailed@1`,
  `AttemptFenced@1`, `AttemptFeedback@1`, `AttemptInput@1`, `AttemptReleased@1`,
  `ReviewerExecutionBound@1`, `BrokerOperationCompleted@1` and `ProviderOperationTransition@1`,
  with the `provider-operation-transition-v1.json` schema and the `review.kernel/RefusalHistory@1`
  artifact type. No current command wrote them. A Campaign log that holds one fails to replay with
  "unknown review-kernel event type: <type>; this log was written by another af release; start a
  new Campaign or Task", so `af review run`, `report`, `ledger` and `show` fail on it, and
  `af review campaigns` lists it as a problem. Every event log that holds an event type this
  release does not know fails with the same message. `af review report` no longer carries the
  optional `recorded_not_gathered` field, or prints its "Recorded, not gathered" section, which
  only such events filled; the field is gone from `review-report-v4.json`.
  `af review run` still lists recorded, not gathered results from the Round's Task Attempts. The
  `af review ledger` notice for an absent latest-Round Ledger drops its
  "(N admitted result(s) remain recorded, not gathered)" clause, which always counted 0.
  ADR-0022 and ADR-0023 are superseded by ADR-0113 and removed.
- `RunReport@3`, `@4` and `@5`, the run conclusions only the pre-Task executor wrote, are gone
  from the event vocabulary and `run-event-v1.json`, with the `run-report-v3.json`, `-v4.json`
  and `-v5.json` schemas. `RunReport@6` is the only run conclusion. `run-report-v6.json` now
  defines its outcome, verdict, binding and cache shapes itself, and
  `task-review-gate-facts-v1.json` takes its Cache failure shape from it. A Campaign log that
  holds a retired report, `RunReport@1` to `@5`, no longer replays. When that report is the
  first record replay cannot read, `af review run` and `af provider doctor` refuse the Campaign
  with "Campaign predates the common Task runtime (af < 0.9); start a new Campaign"; when a
  retired Attempt, Provider Operation or broker event comes first, they print the unknown event
  type message above. `af review report`, `ledger` and `show` fail on it, `af review campaigns`
  lists it as a problem, and a new event for the Round such a report concluded is refused with
  the unknown event type message. The Round rows of `af review report` drop `reported_tokens`,
  which only those reports' plain numeric spend filled. Every row now carries
  `task_chargeable_tokens_at_report` and `task_accounting`, which `review-report-v4.json`
  requires.
- The `gate_blocked` suppression reason is gone; only the pre-Task executor's scheduler wrote it.
  A Review Gate is a Task condition, so a node behind a Gate that did not pass reads
  `branch_not_selected` in `af/TaskRunReport@2` and in `af/review-outcome@3` node
  outcomes, or `upstream_missing` once its predecessors were suppressed, and `RunReport@6`
  records both as `upstream_missing`, as before. `task-run-report-v2.json`, `run-report-v6.json`
  and `review-outcome-v3.json` no longer list `gate_blocked`, and the
  review-outcome `ledger_production` no longer lists `not_produced_gate_blocked`. A stored report
  that carries `gate_blocked` no longer decodes.
- A Campaign manifest records only the canonical `report-derived@1` Finding identity policy, and
  `campaign-manifest-v1.json` no longer lists `legacy-path-title@1`. A Campaign whose manifest
  pins that path/title policy (opened before path-independent Finding identity, ADR-0006) can no
  longer be run or continued: its manifest is refused for an unknown finding identity policy, and
  its Ledger reports the manifest as unavailable authority. The Ledger reads a Report only as an
  enveloped `FindingReport@1` whose locations are canonical repository paths. An un-enveloped
  Report, the flat pre-`FindingReport@1` shape, or a Report with a noncanonical location such as
  `./src/a.rs` now projects as an unreadable-authority placeholder that blocks convergence; a
  noncanonical location used to leave the claim readable with unknown Scope. A Ledger node's
  `FindingSet@1` output must be an envelope: the untyped `{round, sources, findings}` summary is
  refused.
- `af review report --json` Finding objects no longer carry `news_round`, a Round counter no
  decision read; convergence counts news by `scoped_news_round`, as before. A Finding view's ID
  hashes the view, so view IDs differ from the ones an earlier release computed for the same
  Finding. A `FindingReport@1` relation only `corroborates` a `finding`: the `disputes` kind and
  the `report` target, which no release wrote, are gone from `finding-report-v1.json`, and a
  Report that uses them no longer decodes.
- Review pipeline format 1 is gone. A pipeline that declares `version = 1`, the format without
  `[subject]` whose untyped `findings`, `prior_findings` and `change_set` ports were typed by their
  names, is refused as an unsupported version; formats 2 through 5 still load (see the typed-port
  entry below). Declare
  `version = 2` with `[subject]` and typed `FindingSet@1` or `ChangeSet@1` ports instead. A
  Campaign whose manifest pinned a format 1 pipeline can no longer be resumed or continued.
- Campaign review has one reviewer contract, `review.kernel/ReviewerResult@2`. A pipeline is
  refused when it loads if a reviewer declares `review.kernel/ReviewerResult@1` or an untyped
  result output such as `outputs = ["result"]`, or if its Generation emits
  `review.kernel/PriorFindings@1`. Every reviewer and every Scatter must declare one optional,
  singular `review.kernel/FindingSet@1` input with snapshot affinity `any`, wired from
  Generation's `FindingSet@1` output. A reviewer without it used to run as `ReviewerResult@1`,
  and a Scatter without it fell back to `@1` silently; both are now refused at plan time.
  Reviewers answer `dispositions`, one per assigned prior Finding (`corroborate`,
  `not_reproduced` or `dispute`, keyed by `finding_id`), instead of `disputes` keyed by
  `claim_id` with `confirm` or `refute`. `af onboard` and the software starter already write this
  wiring; update a hand-written pipeline and its pin in `.af/af.lock`. The
  `reviewer-result-v1.json` schema and its conformance corpus are gone, and
  `reviewer-result-v2.json` now defines the flat report shape itself. `finding-set-v1.json` accepts
  only `review.kernel/finding-reducer@2` and `task-review-result-metadata-v1.json` only
  `ReviewerResult@2`, so a stored `ReviewerResult@1` result or a Finding Set reduced by
  `finding-reducer@1` no longer loads; a Ledger that reduces no reviewer result now records
  `finding-reducer@2` as well, so that Finding Set's ID differs from an earlier release's. A
  command reviewer's stdin document now always carries
  `"result_contract": "review.kernel/ReviewerResult@2"`.
- `review.kernel/ReviewerResult@2` no longer has the reviewer's `verdict` and `summary`, which no
  decision, report or display read. A result is exactly `reports`, `benchmark_demands` and
  `dispositions`, and the model output contract no longer asks for the other two. A model reviewer
  that still sends them is unaffected, because its answer is normalized to the contract. A command
  or Task reviewer Worker whose reply still carries them is refused as
  `unexpected_or_missing_fields`: drop both keys from its output and from the package's
  `outputs/result.schema.json`, then re-pin the package digest. That includes the `bugs` and
  `correctness` Workers of a starter an earlier `af catalog init --profile software` wrote; run
  it again into a new directory to get the current ones.
- Every review pipeline port is a typed table, in every pipeline format. The string shorthand
  (`outputs = ["decision"]`, `inputs = ["reports"]`) is refused when the pipeline is parsed, and so
  is a node without `outputs`, which used to get an implicit `out` port. A Gate, Gather or Ledger
  output typed `review.kernel/Opaque@1`, the type the shorthand stood for, is no longer retyped by
  its node kind: it is refused as an unsupported Review output before the Round's Gate runs, and
  the Store no longer skips payload validation for Opaque@1 artifacts. Spell each port out as
  `{ name = "…", type = "…", cardinality = "one", optional = false, snapshot_affinity = "any" }`:
  a Gate outputs `review.kernel/GateDecision@1`, a Gather `review.kernel/ReportSet@1`, and a
  Ledger exactly one `review.kernel/FindingSet@1`, optionally beside a `review.kernel/DemandSet@1`;
  a Ledger without that one Finding Set output is refused when the pipeline loads, where a lone
  untyped Ledger output used to receive the Finding Set by position. `af onboard` and every
  shipped pipeline already write typed ports. A Campaign whose manifest pinned a pipeline with the
  shorthand can no longer be resumed or continued.
- Brokered credentials are gone; GA has no broker. A format 4 or 5 reviewer's `execution` accepts
  only `credential_mode = "credential_free"` or `"trusted_unsafe"` and `auto_apply`:
  `credential_mode = "brokered"` and an `operations` list are refused when the pipeline is parsed,
  in `af review plan` too. They used to pass `plan` and fail only at `af review run`, because no
  adapter could serve them. No shipped pipeline declares either. Provider admission always
  compiles to `af/TaskProviderAdmission@1` with the `af/TaskProviderContext@1` readiness context.
  The captured `af/LegacyReviewTaskPolicy@4` drops `settings.provider_probes`, which was always
  empty, and holds the review settings directly under `settings`, so a new Review Task's policy
  digest differs from an earlier release's. The `task-provider-admission-v2.json`,
  `task-provider-context-v2.json` and `task-provider-probe-policy-v1.json` schemas are deleted, and
  `compiled-task-v1.json` loses the `provider_admission_brokered` operator.
- The Broker's Task records went with the Broker; no release wrote them, because none ever
  installed a Broker. `TaskBrokerTransition@1` is no longer an event type, so a Task log holding
  one fails to replay. `af task show --json` and `af task explain --json` no longer emit
  `af/task-inspection@4`, a `broker_records` section or a `broker_transition` history entry, and an
  `af self optimize` history source with the `af` adapter refuses an `af/task-inspection@4`
  receipt. The `task-broker-binding-v1.json`, `task-broker-operation-v1.json`,
  `task-broker-transition-v1.json`, `broker-operation-receipt-v2.json` and
  `task-inspection-v4.json` schemas are deleted, and `run-event-v1.json` and
  `task-inspection-v11.json` drop their Broker entries.
- Task inspection has one version. Every command that prints a Task as JSON (`af task show`,
  `explain`, `plan`, `start`, `run`, `approve` and the others, and `af self optimize`) now emits
  `af/task-inspection@11`, instead of a version from `@3` to `@11` chosen by the sections the Task
  happened to have. Each section beyond the core (`owned_child_sets`, `review_handoffs`,
  `review_integrations`, `attempt_walls` with `runtime_observations`, `experiments` and
  `adoption_observations`) appears only when the Task recorded it, and `history` holds
  `TaskTransition@5` payloads. `task-inspection-v11.json` is now self-contained and
  describes all of it; it no longer requires `experiments` and `adoption_observations`, and a
  Failed settlement's `diagnostic` must be a JSON object, as this release always writes it. The
  `task-inspection-v3.json` and `-v5.json` to `-v10.json` schemas are deleted, and
  `task-list-entry-v2.json` and `task-plan-inspection-v1.json` now refer to
  `urn:af:schema:task-inspection:11`. The `af` history adapter of `af self optimize` accepts only
  `af/task-inspection@11` receipts, so a receipt an earlier release exported is refused. A script,
  skill or hub check that matches another `af/task-inspection@N`, or validates against a deleted
  schema, must switch to `@11`.
- Task usage and Review provenance have one encoding each. Every usage artifact is
  `af/TaskTokenUsage@3` and every Task Review provenance artifact is
  `af/TaskReviewAttemptProvenance@2`, whatever the width of their counters; narrow values no
  longer select `af/TaskTokenUsage@1` or `@2` or `af/TaskReviewAttemptProvenance@1`. The
  payload bytes are unchanged, but the artifact types and content IDs of new usage and
  provenance artifacts differ from those an earlier release wrote. A Task Review selection whose
  provenance or usage artifact carries a retired type, or no artifact envelope at all, is
  refused, and the `task-token-usage-v1.json`, `task-token-usage-v2.json` and
  `task-review-attempt-provenance-v1.json` schemas are deleted: every other schema now refers to
  `urn:af:schema:task-token-usage:3` for its decimal counters.
- Task records have one version per name. `TaskTransition@1` to `@5` collapse to
  `TaskTransition@5`, `af/TaskExecutionRecord@1`, `@3`, `@4` and `@5` to
  `af/TaskExecutionRecord@5`, `af/TaskRunReport@1` and `@2` to `af/TaskRunReport@2`, and
  `af/TaskReviewHandoff@1` and `@2` to `af/TaskReviewHandoff@2`. Every change kind, record kind
  and field is kept: the new versions are supersets of the old ones, so a transition now carries
  `review_continued`, `review_integration_selected`, `review_integration_finished`,
  `recording_resumed` or `adoption_observation_recorded` under the same number as `opened` or
  `finished`; a settlement or usage observation carries its decimal-text `charged_tokens`, and
  the owned-child and experiment kinds travel in the same record type. An Integration phase
  report is `af/TaskRunReport@2` with a `phase_id`; a Round report is the same type without one.
  The `task-transition-v1.json` to `-v4.json`, `task-execution-record-v1.json`, `-v3.json` and
  `-v4.json`, `task-run-report-v1.json` and `task-review-handoff-v1.json` schemas are deleted,
  and `run-event-v1.json` and `task-inspection-v11.json` name only the surviving versions. This
  is a wire break: a `.af/state` Task log or CAS record an earlier release wrote no longer
  decodes, and `af task list` and `af self optimize` fail for the whole store while one remains,
  rather than skipping it. Finish or delete in-flight Tasks before upgrading. The
  `execution_records[].artifact_type` and `review_handoffs[].artifact_type` values in
  `af task show --json` each collapse to one string.
- A Task catalog and its captured run authority have one schema each: `af.task-catalog/2` and
  `af.task-run-authority/2`. `provider_admission` is now optional in a catalog; omitting it means
  the fixed 4,096-token, 45-second admission allowance that `af.task-catalog/1` had, and
  declaring it keeps the explicit bounded cost. A committed `.af/task-catalog.toml` that still
  says `schema = "af.task-catalog/1"` is refused with `Task catalog requires schema
  af.task-catalog/2`; change that one line by hand (nothing else about the file changes).
  `af catalog init` now writes `af.task-catalog/2` for every profile. The captured run
  authority always records the resulting admission cost and re-checks it against the captured
  catalog bytes, and `task-catalog-v1.json` is deleted.
- The Attempt wall sidecar in `events.sqlite` keeps one exact usage column, `usage_v3_json`,
  beside `usage_observation_v1_json`; both are created with the `attempt_wall` table. The numeric
  token columns, `usage_v1_json`, `usage_v2_json` and the `ALTER TABLE` migration that ran on
  every open are gone, as is the Campaign-keyed narrowing view only the removed pre-Task executor
  wrote. Wall rows an earlier release recorded in the retired columns are no longer read, so
  finish in-flight Tasks before upgrading: recovery raises an abandoned Attempt's charge from its
  recorded wall usage, and without it the Attempt settles at its reservation floor.
- `af review run --json` always emits `af/review-outcome@3`, instead of `@2` when every selected
  Attempt's usage fitted u64, and `review-outcome-v2.json` is deleted.
- `af review report --json` always emits `af/review-report@4`, instead of `@3` for narrow usage or
  `@1` for a Campaign with no Task. `task_accounting` is always present; it is empty exactly for a
  Campaign whose first Task capture failed, which has no Rounds either, and
  `review-report-v4.json` describes that case. `review-report-v3.json` is deleted. A script, skill
  or hub check that matches `af/review-outcome@2`, `af/review-report@1` or `af/review-report@3`,
  or validates against a deleted schema, must switch to the single version.
- The reviewer output contract a model Worker is prompted with now names its report array
  `reports`, the key the stored `ReviewerResult@2` artifact and every Worker package schema
  already used, instead of `findings`. An answer that still says `findings` is read as `reports`,
  so hand-written command reviewers keep working, but the prompt bytes changed: reviewer Attempt
  context IDs differ from those an earlier release computed for the same node.
- This file starts at the first GA release: the `0.7.0`–`0.9.0-rc.6` sections are out of it and
  stay on the GitHub release pages and in git history. `README.md` and `SECURITY.md` now state
  the GA policy — compatibility obligations start at 1.0, and only the latest `1.x` minor line
  receives security fixes.

### Changes

- Make Provider onboarding safe for automated callers (ADR-0112): refuse to start an official CLI
  login unless the operator opted in with `--login` *and* the process owns an interactive terminal
  on stdin, stdout and stderr, returning the `human_action_required` result with the exact
  private-terminal command instead; warn about OAuth URLs and authorization codes before handing
  over the terminal; keep registering an already-authenticated context with no login at all; add
  stable versioned `af/provider-status@1` and `af/provider-setup@1` documents under `--json` that
  distinguish registration, authentication, usable-or-untested and usage without exposing account
  email, organization identity, credentials, OAuth material or raw Provider output; make
  `af provider status` a fast registry and authentication check with subscription and quota probes
  behind `--usage`, where an unavailable probe exits 7 and leaves an authenticated Provider
  authenticated; document exit codes 3 (human action required), 4 (Provider CLI missing), 5
  (registry conflict), 6 (authentication failed) and 7 (usage unavailable) with results on stdout
  and diagnostics on stderr; and keep `af provider doctor` the charged end-to-end usability check.
- Remove the `task_planning` integration-test timing race: a Task deadline is absolute
  wall-clock from creation, and the generated-plan tests hold one Task open across a long chain
  of `af` invocations, Git commits, catalog operations, signing and Python Workers. Under the
  four-thread full test gate those subprocesses consumed the fixtures' 60s budget, so valid
  generated-plan and imported-catalog resumes were correctly but unhelpfully refused with `Task
  deadline protects still-required verification`. The long-lived Tasks in
  `crates/af/tests/task_planning.rs`, `task_catalog.rs` and the native-model cases in `task_file.rs`
  now use a documented ten-minute wall budget, added to the total and taken from nothing:
  per-Attempt walls, Attempt counts, token budgets and the verification reserve keep their fixture
  values, and no production code changed. New tests pin both halves — only the total fixture wall
  moves, and `TaskBudget::prepare` keeps its exact deadline boundary and refusal wording at both a
  small and a large budget
  ([ADR-0114](docs/adr/0114-budget-cli-task-fixtures-for-loaded-machines.md)).
- The internal delivery records are out of `docs/`: the `P00`–`P14` package checklist, the product
  backlog, the release-timing and validation-cost measurement records, the self-optimizer plan and
  review record, and the pre-implementation design notes the shipped architecture was ported from
  (`docs/design/{overview,entities,state-machines,config,store,research,task-execution,task-execution-examples}.md`).
  Git history keeps them. The engineering values are now [`docs/values.md`](docs/values.md), and
  `docs/design/` keeps only the two designs still in flight, warm layers and the self-optimizer.
  `CONTRIBUTING.md` now documents the opt-in `make check TEST_RUNNER=nextest` runner.
