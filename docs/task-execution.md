# Task execution

The Task runtime is the common execution path behind `af task` and `af review`. A Task is the
durable business abstraction: it captures exact inputs and authority, compiles a Pipeline into an
execution plan, runs Workers through durable, budgeted Attempts, and records typed acceptance
evidence that survives replay. Review is one Task kind and composes inside implementation under
one Task budget and history. This page indexes the runtime's design decisions, contracts and
walkthroughs; the decisions themselves are
[ADR-0046](adr/0046-add-versioned-task-contracts-with-exact-plan-approval.md) onward.

See [preview and confirmation](task-execution/preview.md) for the compact ASCII view,
expanded tree, Claude/Codex workflow and the automation boundary.

This repository's operator catalog defaults to `bugfix/light-kimi-terra-sol`. Its nine selections are
`bugfix/light-kimi-terra-sol`, `bugfix/light-codex`, `bugfix/default-codex`,
`bugfix/research-fix-codex`, `impl/default-codex`, `impl/light-kimi-codex`, `design/astra-kimi`,
`perf/research-kimi-codex` and `perf/research-experiment-codex`. Every code route ends with the shared read-only
`issue-internal/verification` Pipeline over the whole candidate. Diagnosis uses an independently accepted Report before implementation. Design-only
`design/astra-kimi` ends at accepted reusable evidence after both independent challenges; a later
`impl/default-codex` may consume it through the accepted-evidence path. The performance route runs research,
baseline measurement, implementation, internal code Review, candidate measurement, Comparison
and measurement acceptance, then final whole-change verification. Earlier checks can stop the
flow; absent measurements never establish improvement.

See the [operator catalog](../fixtures/issue-workflows/README.md) for roles, routing and native
composition, and the [default](tasks.md#the-default-pipeline) and
[light](tasks.md#the-light-default-pipeline) guides for bounds. Generic onboarding and explicit
contract fixtures have their own catalog identities; they do not add installed operator choices.

The trusted `.af/code-policy.toml` sets `check_wall_ms`, the whole check Attempt's wall.
Without `check_process_wall_ms`, positive values through `5400000` (90 minutes) are admitted.
With an explicit per-process cap, that cap remains at most `3600000` (60 minutes) and no larger
than the Attempt wall; the aggregate ceiling remains the larger of `3600000` and the cap times
the number of named checks. Admission does not raise any configured default or alter check
commands, assertions, or the Task's own budget.

## Fixed design decisions

- Task is the durable business abstraction; review is a Task kind. Every Pipeline has public
  typed inputs and outputs, and review composes inside implementation under one Task budget and
  history ([ADR-0046](adr/0046-add-versioned-task-contracts-with-exact-plan-approval.md),
  [ADR-0052](adr/0052-capture-local-bindings-and-compose-review-acceptance.md)).
- Shared Pipeline/Worker definitions and locks travel through Git; local bindings are captured
  and cannot weaken mandatory acceptance
  ([ADR-0053](adr/0053-resolve-shared-catalogs-only-during-explicit-sync.md)).
- Every generated plan requires an authorized developer's signed approval before execution. The
  exact plan, Task revision and authority bind that approval; model output never provides it
  ([ADR-0056](adr/0056-share-planning-accounting-and-authenticate-generated-plan-decisions.md)).
- Generated optimization children cross a second exact approval barrier. Preparation records the
  complete baseline/candidate closure and pauses at `needs_plan_review` without reserving child
  work. Task inspection shows the pending closure and its separate decision. Initial
  `--execute` and outer `--confirm-plan` do not approve it
  ([ADR-0106](adr/0106-authorize-experimental-children-separately.md)).
- Every Attempt is reserved before its context is bound; failed, abandoned and late usage stays
  charged on the same ledger, and a finished Task replays without spending
  ([ADR-0049](adr/0049-run-task-workers-through-shared-durable-attempts.md),
  [ADR-0066](adr/0066-reserve-task-attempts-before-binding-exact-context.md),
  [ADR-0068](adr/0068-retain-inflight-task-usage-in-the-common-budget.md)).
- An Attempt whose Provider reported no usage settles at zero with its usage recorded as unknown
  and its cause, never at its reservation or an estimate: it releases its reservation, adds to no
  budget and still counts against the Attempt limits, and every report shows it as unknown
  ([ADR-0143](adr/0143-charge-zero-and-record-unknown-usage-when-no-usage-is-reported.md)).
- An Attempt whose writer was lost or whose run was interrupted is settled as abandoned, charged
  its reported usage and never its reservation, and counts against its node's recovery
  allowance, one unless its `af.pipeline/6` slot declares `recovery_attempts`, instead of any
  Attempt limit; the writer lease is 60 s, renewed by its own heartbeat thread, and the resume
  says on its first line what it runs again or why it cannot
  ([ADR-0209](adr/0209-recover-a-lost-or-interrupted-attempt-without-charging-its-reservation.md)).
- Result construction determines failed execution before acceptance: passing receipts cannot
  make incomplete work Satisfied, and genuine negative verification remains Unsatisfied with its
  evidence ([ADR-0093](adr/0093-derive-code-task-acceptance-from-execution-and-evidence.md)).
- Targeted repair is a distinct acceptance type from complete Review, and a project must opt
  into it ([ADR-0054](adr/0054-keep-targeted-repair-distinct-from-complete-review.md)).
- Native Review Pipelines can partition exact Subject paths with `review_slice`, execute bounded
  owned children with `review_scatter`, and require a whole-Subject closeout through
  `review_reduce_shards`. Native Proposal Integration captures declarations and sealed candidates,
  checks the derived source with ordinary check nodes, and records pending claims in a checked
  `TaskReviewCommit@1` before `review_bind_integrated` can dispatch a successor Round. Final native
  Review results carry an exact cumulative `TaskReviewConclusion@1` and checked Task log prefix;
  [the capability record](design/current-contracts-and-task-review.md#stage-3a-native-review-capabilities-2026-11-09)
  maps these operations to their regression evidence.
- Review commands select native Tasks and their checked Review outputs through the common runtime.
  Human evidence and disposition batches use the same exact-plan approval, lease and publication
  path. Missing Task state and retired Campaign selectors or records are refused without a
  compatibility reader
  ([native Review consolidation](adr/2026-11-08-consolidate-current-contracts-and-task-review.md),
  [ADR-0145](adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)).
- Provider admission is a paid, captured node inside the Task's own limits; a catalog may
  declare an explicit admission cost, and an omitted one means the fixed 4,096-token, 45-second
  allowance, and native identity is rechecked before every private send
  ([ADR-0090](adr/0090-recheck-native-task-provider-identity-before-private-invocation.md),
  [ADR-0091](adr/0091-capture-explicit-task-provider-admission-costs.md)).
- A Worker's sandbox and a model Worker's tools derive from its captured effects alone. A review
  Worker that declares `execute-checks` gets a shell in an ephemeral-write clone that seals
  nothing back ([ADR-0118](adr/0118-let-review-workers-execute-checks-in-an-ephemeral-clone.md)).
- A code policy's `[warm]` table lets a `trusted_local` Task check reuse one machine-local,
  toolchain-keyed build directory. The directory is bounded in bytes before, during and after
  every check, and is removed rather than repaired. It is never inside a Worker sandbox, a
  Snapshot or a delivered tree, and `require_container = true` refuses it. Warm or cold is
  runtime evidence only
  ([ADR-0131](adr/0131-warm-task-checks-through-a-toolchain-keyed-bounded-cache.md)).
  After warm preparation holds the key, before each native check or measurement command runs,
  the kernel refreshes every regular source
  file's mtime in its private materialized tree. Cargo therefore rebuilds workspace units even
  when another Snapshot left newer artifacts in the shared target. The stamp beats the observed
  target maximum without a future lead; a future-dated target runs cold with `future_mtime`,
  while Cargo home stays warm. `af task show` reports the target bytes available before the check, not compiler hits or
  the Snapshot that last built them
  ([ADR-0161](adr/0161-refresh-native-check-source-mtimes-before-reusing-cargo-target.md)).
  Since [ADR-0207](adr/0207-key-warm-check-layers-by-content-lock-them-split-the-build-deadline-and-seal-without-generated-files.md)
  only the source groups whose content the layer did not build are stamped now; the others get
  back the stamp of the build that holds their content. A busy layer is waited for until the
  check's deadline (or copied, with `clone_when_busy`), a held one is never evicted, a declared
  `build_wall_ms` gives the build its own deadline, an `offline` check runs from a verified npm
  cache, and sealing leaves generated files out
  ([Warm checks](task-execution/warm-checks.md)).
- The kernel measures; a model never writes a number the kernel did not record. A code policy's
  `[measures]` are run by the installed `measure` operator against a read-only Snapshot, and
  `compare` folds two `af/Measurement@1` under a declared `[objectives]` entry in exact decimal
  arithmetic. Neither invokes a Provider, and an evaluator gated on a comparison cannot change
  it ([ADR-0132](adr/0132-measure-and-compare-source-candidates-in-the-kernel.md),
  [experiments](task-execution/experiments.md)).
- A declared check may also run as a Remote Check: a pipeline's check node lists it in
  `remote_checks`, and the kernel hands it to the repository's `pull_request` workflow through
  two `af-gate/<task-id>/` branches built from Snapshots and one draft pull request. The
  operator's machine-local mapping supplies only the push target; without one the pipeline
  cannot be planned, and its plan carries `publish-gate` and the `github:` destination. Local
  checks run first; the result counts only after the merge ref reads back as the candidate tree,
  and every remote fact is one `af/RemoteCheckEvidence@1`
  ([ADR-0140](adr/0140-run-a-declared-check-through-a-gate-pull-request.md),
  [Remote Checks](task-execution/remote-checks.md)).
- A gate is evidence, not a verdict to discard. A gate run reruns the tests that failed in its
  parallel run once each, alone, and fails only on those that fail twice; every local check
  records `af/TaskCheckReport@1` beside its receipt (the host's load and CPUs at its start and
  end, its steps by stage, its test threads and its flaky tests). A check can write one `tests`
  record per test run, and af folds them into one. This repository's native gate folds its
  private per-class runs before publishing one complete tests record, while step records stream
  directly to the Task report. The gate's failed and flaky tests and the step that stopped a
  check come from its report when the check writes one, and from the text
  scan of its output only for a check without one (absent or refused)
  ([ADR-0258](adr/0258-task-gate-evidence-comes-from-the-check-report.md)). A Task that ended
  at a failed gate is reopened at that gate by `af task run ID --retry-gate`
  (`TaskGateRetried@1`): a new check Attempt on the same sealed candidate, nothing re-planned or
  re-admitted. A check whose pinned toolchain does not resolve refuses the Task before its plan
  is admitted
  ([ADR-0205](adr/0205-rerun-a-failed-test-alone-report-the-gate-and-retry-a-failed-gate-on-the-same-candidate.md),
  [Retry a failed gate](tasks.md#retry-a-failed-gate)).
- A package-defined [structured Task](task-execution/structured.md) reads bounded captured JSON
  through typed ports and concludes `structurally_validated`. It proves its deterministic
  contract, without independent semantic verification or code delivery.
- A report is accepted by an independent verifier, not by its author, and every report receipt
  names the source Snapshot its repository citations were resolved against. A report Task
  allows no `write-source`, has no `snapshot` output and is never delivered; `af task output`
  is its only exit ([ADR-0133](adr/0133-accept-reports-bound-to-an-exact-source-snapshot.md),
  [report Tasks](task-execution/report.md)).

## Worker effects: what `execute-checks` grants a reviewer

A Worker package declares its effects in `[signature] effects`. The Task's authority must allow
each one before the plan compiler admits the Worker. One function,
`af_runtime::task::source::worker_access`, then turns the captured signature into a
`af_runner::task::WorkerAccess`. The source environment picks the sandbox mode from it, and
the native adapter picks its tool and sandbox flags from it. The two cannot disagree.

| Declared effects | Access | Sandbox | Claude tools | Codex `-s` |
|---|---|---|---|---|
| `read-source`, or `execute-checks` on a Worker with neither the `review` role nor the `author` role and `read-source` | `ReadOnly` | read-only materialization | `Read,Glob,Grep` | `read-only` |
| `execute-checks` on a Worker with `roles` containing `review` (no `write-source`) | `ExecuteChecks` | ephemeral-write clone, nothing sealed back | `Read,Glob,Grep,Bash` | `workspace-write` |
| `read-source` and `execute-checks` on a Worker with `roles` containing `author` (no `write-source`) | `ExecuteChecks` | ephemeral-write clone, nothing sealed back ([ADR-0133](adr/0133-accept-reports-bound-to-an-exact-source-snapshot.md)) | `Read,Glob,Grep,Bash` | `workspace-write` |
| `write-source` with a kernel-captured `candidate` port | `WriteSource` | ephemeral-write clone, captured as the candidate | `Read,Glob,Grep,Edit,Write` | `workspace-write` |
| `write-source` and `execute-checks` with a kernel-captured `candidate` port | `WriteSourceWithShell` | ephemeral-write clone, captured as the candidate minus shell scratch ([ADR-0120](adr/0120-give-a-source-writing-worker-a-shell.md)) | `Read,Glob,Grep,Edit,Write,Bash` | `workspace-write` |

For a source-only Kimi CLI Worker, a captured package declaration beginning
`- One change note as a new file under` and naming `changelog.d/<topic>.md` binds one required
note. The kernel names it from the Task and Worker node before dispatch. Kimi checks the
complete Snapshot manifest and the sandbox directory for that destination and supplies the
exact path in the prompt. The adapter uses the Task requirements and explicit package edit
instructions to identify existing edits. Test-classification guide citations and descriptive
lists are procedural guidance. A separate instruction to edit a document, including inside
parentheses, requires its target in the projection before dispatch. The adapter validates the
note and all proposed edits together before applying them, including when the projection is partial.

What `execute-checks` grants a review Worker:

- A writable clone of the exact source Snapshot. It is the same `Mode::EphemeralWrite` clone that
  AF-owned preparation uses, and its declared Review inputs sit in the same place as in a
  read-only run. The reviewer can build the candidate (`cargo build -p af`) and write its own
  harness, for example a Python pseudo-terminal script under `target/uix-harness/`.
- A shell. Claude gets `Bash` in the adapter-owned `--tools` and `--allowedTools` lists, still
  under `--safe-mode --restricted --permission-mode dontAsk --strict-mcp-config`. Codex runs
  `-s workspace-write`. Both are rooted at the sandbox root, which is also the working directory.
- Anything it adds to the clone: build output, its own harness, the files the tools it runs
  write there. All of it is discarded with the clone. Codex's `HOME` is a private, empty
  directory of the Attempt, so a dotfile in the candidate never configures its shell; Claude's
  is the real home its login needs.

What it never grants:

- Any change to the declared source. At `finish` every Snapshot entry must seal byte-identical;
  a modified or deleted entry fails the Attempt with `Execute-checks reviewer changed its declared source: <paths>`,
  naming up to 20 paths and counting the rest. No candidate, Proposal or derived Snapshot is ever
  produced from the clone.
- Edit tools, MCP servers, a permission mode or any other flag. Package runner arguments stay
  limited to one model and one effort, so no package, local binding or `.af/` policy can name a
  tool that the declared effects do not derive.
- Any shell for a Worker without the `review` role that does not also write source, except a
  report author that declares `read-source` and `execute-checks`: it gets the review Worker's
  clone and message ([ADR-0133](adr/0133-accept-reports-bound-to-an-exact-source-snapshot.md)).
  Every other such Worker keeps its read-only source. A source-writing Worker that declares `execute-checks` gets a shell too; its
  candidate excludes anything added under a new top-level name or as a new top-level dotfile
  ([ADR-0120](adr/0120-give-a-source-writing-worker-a-shell.md)).
- More time or tokens. The Attempt's wall clock and token reservation apply unchanged. With this
  access the adapter ends the whole process group when the model process exits, through the
  supervised process-group path in `af-process`, so a shell child in that group cannot
  outlive the Attempt; on Linux neither can one that left it but kept its inherited
  `AF_PROCESS_TREE` value ([ADR-0118](adr/0118-let-review-workers-execute-checks-in-an-ephemeral-clone.md)).
- Isolation beyond what the installed sandbox provider gives. The `trusted_local` provider is still
  not security isolation; the Task's captured isolation requirement still decides admission.

## Where the contracts live

| Contract | Location |
|---|---|
| Task, Pipeline, plan, result and decision wire contracts | `crates/af-contracts/src/task/`, [Task plan schema](../schemas/task-plan-contracts-v1.json), [Task Provider schema](../schemas/task-provider-contracts-v1.json), `fixtures/task-contracts/` |
| Task file, catalogs, bindings and developers | [`task-file-v1`](../schemas/task-file-v1.json), [`task-catalog-v2`](../schemas/task-catalog-v2.json), [`shared-task-catalog-v1`](../schemas/shared-task-catalog-v1.json), [`task-developers-v1`](../schemas/task-developers-v1.json) |
| Inspection and listing | [`task-state-v3`](../schemas/task-state-v3.json), [`task-inspection-v25`](../schemas/task-inspection-v25.json), [`task-list-v5`](../schemas/task-list-v5.json), [`task-list-entry-v5`](../schemas/task-list-entry-v5.json), [`task-attention-v2`](../schemas/task-attention-v2.json), [`task-checks-v4`](../schemas/task-checks-v4.json), [`task-selection-v3`](../schemas/task-selection-v3.json), [`error-v2`](../schemas/error-v2.json), [`task-plan-inspection-v8`](../schemas/task-plan-inspection-v8.json), [`compiled-task-v5`](../schemas/compiled-task-v7.json), [`task-report-v4`](../schemas/task-report-v4.json) ([ADR-0142](adr/0142-carry-the-af-task-report-in-every-pull-request.md)) |
| Recovery of a lost or interrupted run ([ADR-0209](adr/0209-recover-a-lost-or-interrupted-attempt-without-charging-its-reservation.md)) | `crates/af-runtime/src/task/lease.rs`, `crates/af-attempt/src/task_budget.rs`, `crates/af/src/task_commands/recovery.rs`, [`pipeline-definition-v6`](../schemas/pipeline-definition-v6.json) |
| Run diagnostics and delivery | [`task-run-report-v2`](../schemas/task-run-report-v3.json), [`task-diagnostic-v1`](../schemas/task-diagnostic-v1.json), [`task-delivery-record-v1`](../schemas/task-delivery-record-v1.json) |
| The agent loop ([ADR-0211](adr/0211-give-the-agent-loop-its-verbs-and-deliver-a-verified-verification.md), [ADR-0250](adr/0250-follow-a-task-as-a-stream-of-its-store-events.md), [agents](agents.md)) | `crates/af-contracts/src/task/agent_loop.rs`, `crates/af/src/task_commands/{findings,candidate,runs,events,pr_body}.rs`, [`task-findings-v3`](../schemas/task-findings-v3.json), [`findings-sarif-v1`](../schemas/findings-sarif-v1.json), [`task-diff-v1`](../schemas/task-diff-v1.json), [`task-materialized-v1`](../schemas/task-materialized-v1.json), [`task-status-v3`](../schemas/task-status-v3.json), [`task-event-v6`](../schemas/task-event-v6.json), [`task-detached-v4`](../schemas/task-detached-v4.json), [`task-cancelled-v3`](../schemas/task-cancelled-v3.json), [`task-run-process-v1`](../schemas/task-run-process-v1.json), [`task-cancel-request-v1`](../schemas/task-cancel-request-v1.json), [`task-delivery-proof-v1`](../schemas/task-delivery-proof-v1.json) |
| Gate evidence and retry ([ADR-0205](adr/0205-rerun-a-failed-test-alone-report-the-gate-and-retry-a-failed-gate-on-the-same-candidate.md)) | `crates/af-contracts/src/task/check_report.rs`, `crates/af-store/src/store/task/gate_retry.rs`, [`task-check-report-v1`](../schemas/task-check-report-v1.json), [`task-gate-retried-v1`](../schemas/task-gate-retried-v1.json) |
| Warm check layer ([ADR-0207](adr/0207-key-warm-check-layers-by-content-lock-them-split-the-build-deadline-and-seal-without-generated-files.md)) | `crates/af-contracts/src/task/check_layer.rs`, `crates/af-runtime/src/task/warm_check.rs`, `crates/af-check/src/offline.rs`, `crates/af-sandbox/src/seal_ignore.rs`, [`task-check-layer-v1`](../schemas/task-check-layer-v1.json), [`warm-sources-v1`](../schemas/warm-sources-v1.json), [`warm-holder-v1`](../schemas/warm-holder-v1.json), [`warm-eviction-v1`](../schemas/warm-eviction-v1.json), [`seal-ignored-v1`](../schemas/seal-ignored-v1.json) |
| Attempt resilience ([ADR-0208](adr/0208-recover-an-attempt-from-a-transient-provider-failure-and-a-reply-that-does-not-parse.md)) | [`task-provider-event-v2`](../schemas/task-provider-event-v2.json), [`worker-reply-reask-v1`](../schemas/worker-reply-reask-v1.json), [`report-draft-validation-v1`](../schemas/report-draft-validation-v1.json), `crates/af-runtime/src/task/retry.rs`, `crates/af-runner/src/task/reask.rs`, `crates/af-runner/src/task/reply_schema.rs` |
| Continuing a reviewed Task ([ADR-0212](adr/0212-continue-a-task-from-its-reviewed-candidate-and-give-judging-workers-the-base.md), [ADR-0254](adr/0254-name-the-tree-of-a-workers-rules-and-deliver-the-diff-subject-as-a-typed-input.md)) | `crates/af/src/task_commands/continuation.rs`, `crates/af/src/task_commands/context.rs`, `crates/af-contracts/src/task/findings.rs`, `crates/af-contracts/src/task/diff_subject.rs`, `crates/af-runtime/src/task/source.rs`, [`task-review-findings-v1`](../schemas/task-review-findings-v1.json), [`task-read-first-v2`](../schemas/task-read-first-v2.json), [`task-base-v1`](../schemas/task-base-v1.json), [`diff-subject-v1`](../schemas/diff-subject-v1.json), `fixtures/task-runtime/continue/` |
| Attempt wall ends and partial candidates ([ADR-0257](adr/0257-seal-the-implementers-tree-when-its-attempt-wall-ends-it.md)) | `crates/af-contracts/src/task/attempt_wall.rs`, `crates/af-runtime/src/task/source.rs` (`retain_partial`), `crates/af-runtime/src/task.rs` (`record_wall_end`), `crates/af/src/task_commands/continuation.rs`, [`task-attempt-wall-end-v1`](../schemas/task-attempt-wall-end-v1.json), [`task-partial-candidate-v1`](../schemas/task-partial-candidate-v1.json) |
| Store hygiene ([ADR-0135](adr/0135-collect-finished-tasks-behind-a-tombstone-and-a-reachability-sweep.md)) | `crates/af-store/src/store/task/collection.rs`, [`task-collected-v1`](../schemas/task-collected-v1.json), [`task-collected-inspection-v4`](../schemas/task-collected-inspection-v4.json), [`task-gc-v2`](../schemas/task-gc-v2.json) |
| Check walls and structured acceptance ([ADR-0255](adr/0255-say-a-check-stopped-at-its-wall-and-carry-typed-acceptance-in-the-check-receipt.md)) | `crates/af-contracts/src/task/verification.rs`, `crates/af-contracts/src/task/acceptance.rs`, `crates/af/src/task_commands/acceptance.rs`, [`task-check-receipt-v2`](../schemas/task-check-receipt-v2.json), [`task-acceptance-v1`](../schemas/task-acceptance-v1.json), `fixtures/task-runtime/acceptance/` |
| Review accounting | [`review-report-v5`](../schemas/review-report-v5.json) |
| Executable credential-free fixtures | `fixtures/task-runtime/` (`pagination`, `review`, `review-v2`, `embedded-review`, `bounded-repair`) |

## Walkthroughs

Start with the Task-file walkthrough, then follow the composition pages in order.

- [Task file](task-execution/task-file.md) — plan, explain, run, show, list and deliver a captured Task; state outside the checkout; exit codes.
- [Task input bindings](task-execution/task-inputs.md) — the `inputs` table that binds a root port to a recorded Task's output, its plan-time resolution, and where it is implemented.
- [Model bindings](task-execution/model-bindings.md) — native Claude/Codex Workers, Provider registry labels, token-free identity capture, paid capability admission, usage retention and cancellation.
- [Warm checks](task-execution/warm-checks.md) — the warm layer a check reuses: its content rule, lock, clone option, build and test deadlines, eviction, offline npm checks and what sealing leaves out.
- [Local bindings](task-execution/local-bindings.md) — per-developer `af.task-bindings/1` files that replace Workers without weakening policy.
- [Selection](task-execution/selection.md) — choosing a captured Pipeline before any Planner call; fallback, ranking and persisted refusal reasons.
- [Generated plans](task-execution/generated-plans.md) — the fixed Planner, bounded compiler repair and exact signed developer approval.
- [Shared catalogs](task-execution/shared-catalogs.md) — explicit Git catalog sync and immutable Task-kind profiles.
- [Export](task-execution/export.md) — portable bundles, static contract fixtures and reuse without another Planner call.
- [Starters](task-execution/starters.md) — `af catalog init` profiles and the builtin definitions with their Attempt bounds.
- [Review Tasks](task-execution/review-task.md) — standalone Review through the common runtime and its exit codes.
- [Embedded Review](task-execution/embedded-review.md) — implementation that requires Review and goal acceptance under one budget.
- [Bounded repair](task-execution/bounded-repair.md) — targeted fixes after Findings, with a distinct acceptance guarantee.
- [Heavy Review](task-execution/heavy-review.md) — carrying repair evidence into a complete second discovery Round.
- [Issues](task-execution/issues.md) — read-only local/Jira requirement capture and explicit revision refresh.
- [Documents](task-execution/document.md) — document Tasks with captured sources, content checks and independent acceptance.
- [Experiments](task-execution/experiments.md) — measured baselines and candidates, the deterministic comparison and the evaluator gated on it.
- [Remote Checks](task-execution/remote-checks.md) — declare a check's `remote` table, map it on one machine, and read the gate pull request's evidence.
- [Run reports](task-execution/run-reports.md) — scheduler diagnostics and domain publication recovery.
- [Interrupted runs](task-execution/interrupted-runs.md) — writer loss and interruption, what an abandoned Attempt is charged, the recovery allowance and the resume's first line.
- [Self-optimizer economics](task-execution/self-optimizer.md) — declared history capture, exact project economics, the bounded candidate experiment and the light optimizer path.
- [Review report inspection](task-execution/review-report-inspection.md) — exact current Task accounting beside immutable report snapshots.
- [Review facade and Campaign retirement](task-execution/campaign-review.md) — native Task commands, recorded-plan export and the CLI authority boundaries.

The operator-facing guide for the `implement` Task and local delivery is
[Implementation Tasks with `af task`](tasks.md). Capabilities deliberately left out are listed in
[Non-goals](non-goals.md).

## Coordination across Tasks

[Scenarios and Ants](scenarios.md) orchestrate existing Tasks through exact recorded plans or
authorized fresh Task templates through ordinary native planning and execution,
without replacing Task acceptance, sandboxing or local delivery. A Scenario Run also retains
signed decisions, bounded adapter actions, observations and child Scenario progress across waits
and restarts. An Ant schedules a pinned Scenario through local `af ant tick` admission.

Executable reviewer evidence is an opt-in [typed reviewer-to-evaluator edge](task-execution/executable-review.md), independent of publication and CI.
