# AGENTS.md

This repository is **Afactory**: the `af` CLI, a multi-agent coding factory whose first capability
is the deterministic Review Kernel behind `af review`, and whose Task runtime runs
implementation Tasks behind `af task`. Reviewers and implementers only ever mutate a sandbox; the
kernel integrates; humans authorize publication. The scoped automated paths are Scenario
publication Actions ([ADR-0274](docs/adr/0274-orchestrate-pinned-scenarios-and-admit-ant-occurrences.md))
and the gate branches of a Remote Check that a pipeline chose and an operator's machine authorized
([ADR-0140](docs/adr/0140-run-a-declared-check-through-a-gate-pull-request.md)).

Before changing behaviour, read [`CONTEXT.md`](CONTEXT.md) for the canonical vocabulary and
[`docs/adr/README.md`](docs/adr/README.md) for the binding decisions; [`docs/README.md`](docs/README.md)
maps the rest of the documentation. New ADRs follow that stable guide: add only their own
`YYYY-MM-DD-descriptive-topic.md` file, preserve accepted identities, and discover decisions with
`python3 -I scripts/adr.py list`; no central index edit or sequence allocation is required.
That guide supersedes older Task prompt wording about assigned ADR numbers or README entries.
For proposed changes to AFL's public behavior, consult the
[AFL Improvement Proposal registry](docs/aflip/README.md) and check availability for the pinned release.
Use the pinned Rust toolchain (`rust-toolchain.toml`) and keep `make check` green. Never weaken a
contract, fixture, gate, budget, or sandbox boundary to make a test or review pass. Project-specific pipelines, reviewer packages, Task state, and captured
review corpora belong in consuming repositories, not here.

- Every change to this repository is made through af Tasks: an implementation pipeline makes
  it and a verification pipeline checks it. The `PR report` check accepts a signed AFL run
  report verified by the read-only job in the same run. Otherwise the description needs exactly
  one well-formed block from `af task report TASK_ID...` between `<!-- af-task-report:v1 -->`
  and `<!-- /af-task-report -->`. Any legacy block present must pass validation. Dependabot and
  this repository's `release/` pull requests are exempt from the native description check.
  [ADR-0142](docs/adr/0142-carry-the-af-task-report-in-every-pull-request.md)
  [Hosted AFL reports](docs/afl-publication.md#hosted-pull-request-verification)
- When you meet a defect or gap, record a private Project backlog Report immediately and keep
  working on the current Task. From its registered checkout, run `af backlog record --report-id ID
  --title TITLE --observed FACT --json` with any available `--repro` and `--evidence-file`.
  Choose a unique ID before capture. If the receipt is lost, retry the same ID and inputs from the
  same Workspace and source revision. If an isolated Worker cannot access the checkout's Project
  Store, hand the observed fact and private evidence to the supervising developer to record.
  Leave classification, estimation, deduplication and ticket publication to the authorized
  backlog process. See the [Project backlog runbook](docs/project-backlog.md).
- The description also states additions and deletions per area: the block between
  `<!-- af-pr-lines:v1 -->` and `<!-- /af-pr-lines -->` that `python3 scripts/pr-lines.py`
  prints — a Lines added title and one Area/Changes/+/−/Share of additions table with bold roots
  and parents, four NBSP entities per child depth, compact +N/−N counts and parent-relative
  addition shares. Separate +/− bars share the largest sibling addition or deletion count,
  up to twelve cells with half-up eighths, a positive sliver and blank zero cells; children
  use their own sibling scale. `crates` contains all crate tests and lowercase `main`, `tests`,
  `other` leaves; direct files stay file children (the exact rules are in `CONTRIBUTING.md`).
  CI maintains this single hierarchical table: the same check renders the block again
  from the pull request's commits and, when the description's block is missing or differs,
  writes it into the description itself; paste the block or leave the template's markers. The
  check refuses the block, printing it to paste, only when it cannot write it: two blocks, a
  marker without its pair, or a refused write. The `af task report` block stays the author's
  ([ADR-0195](docs/adr/0195-state-the-lines-a-pull-request-adds-per-directory-and-check-them.md),
  [ADR-0270](docs/adr/0270-let-ci-maintain-the-lines-added-block.md)).
  A pull request that adds quarantined tests also carries the block between
  `<!-- af-pr-quarantine:v1 -->` and `<!-- /af-pr-quarantine -->` that
  `python3 scripts/pr-quarantine.py` prints, checked the same way; one that adds none carries
  no such block
  ([ADR-0268](docs/adr/0268-quarantine-flaky-tests-on-gate-evidence-and-confirm-them-on-claw.md)).
- Every PR defaults to fast validation (functional, e2e and uix), including AF gate and release
  PRs. PR validation uses the reviewed functional/e2e/uix/perf catalog and label selection in
  [the test-class design](docs/test-classes.md). `no-perf` excludes both perf validation and
  the separate Performance measurement; exclusions are reported as NOT RUN or exempt, never
  as measured passes. Inspect the entire diff when choosing coverage and explain the choice
  in the PR description. Re-evaluate labels on updates. Local `make check` remains full; this
  repository's Task gate runs `scripts/verify.sh --profile task` (configured in
  `.config/task-gate.json`, currently `functional` and `uix` without `e2e` or
  `dev-release-tests`); every pull request defaults to the fast selection (`functional`, `e2e`,
  `uix` plus `base-check` including `dev-release-tests`, ADR-0239), and the full check remains in
  `make check`, main validation and unbound releases;
  release selections are bound to exact SHA/version tags. This operator policy supersedes
  ADR-0196's prose-only recommendation; the kernel's remote-gate `no_perf_paths` authority
  remains prose-only and unchanged ([ADR-0229](docs/adr/0229-select-validation-classes-and-bind-release-profiles-to-tags.md),
  [ADR-0239](docs/adr/0239-default-every-pull-request-to-fast-validation.md)).
- Product rebranding must not rename `review.kernel/*` artifact types, persisted events, or
  established Review Kernel domain terms until a separate accepted migration ADR supersedes this
  rule. Stable releases are cut only through `make release` and the release workflow; native
  nightly releases use the separately scoped [nightly decision](docs/adr/2026-11-16-orchestrate-native-nightly-releases.md)
  on reviewed merge. A lock pins the release's bytes, not just its version
  ([ADR-0045](docs/adr/0045-one-release-train-and-a-pin-that-binds-bytes.md)).
- No release carries compatibility obligations for an earlier one: never add a reader,
  migration, alias, fallback or replay path for state, configuration or flags that only an
  earlier release wrote; such state is refused and discarded on upgrade. A changed persisted
  typed shape still takes a new version, with its writers, readers, schema and parity tests in
  the same change, and the old version fails closed; everything the current release writes it
  replays ([ADR-0145](docs/adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md)). Self-management still installs and dispatches to pinned
  releases from 0.8.0 on, and verifies their bytes and signatures.

## AFL and Afactory first

- When an AFL run lacks admission, stop. Never generate an interpreter, replay compiled IR,
  translate the workflow to another language or switch runners to bypass the decision.
  For protected jobs require [AFactory execution verification](docs/afl-execution.md) against
  the recipient's expected job. A simulation, local trace or client assertion cannot qualify.

- All reviews must go through AFL (`af lang`) wherever the pinned release and admitted host trust
  support the required review evidence. Where acceptance, continuation, or the `ADR-0142` PR report
  gate requires native Review Kernel receipts (`FindingSet@1` Ledgers, `af review continue`, or
  `af task report`), use captured native `af review` / `af task` Pipeline
  authority. This checkout's active workflows are pinned AFL programs in `.af/afl/`.
  Never run ad-hoc review harnesses, custom reviewer services, or
  standalone Python scripts in place of AFL or Afactory review workflows.
- Everything that can be done through Afactory (`af`) and AFL as a language must be done through
  them instead of custom services and custom Python scripts. Express multi-agent workflows,
  implementation, review, repair, and verification flows in AFL (`af lang`) or committed native
  `af task` / `af review` Pipelines (`af.pipeline/6`), and express cross-Task orchestration,
  loops, and scheduled repeatable automation in AFL where supported or native `af scenario` /
  `af ant` (`ADR-0274`), rather than building bespoke daemons, controllers, or custom Python glue.
- When Afactory or AFL lacks a capability needed for a workflow, do not normalize a custom service
  or Python workaround: record immediate gaps encountered during an active Task as a private
  Project backlog Report (`af backlog record`, keeping the active Task scoped to its captured
  requirements), propose standalone non-AFL Afactory design changes through
  [`docs/adr/README.md`](docs/adr/README.md), and propose changes to AFL's observable behavior
  through the [AFL Improvement Proposal registry](docs/aflip/README.md).

## Building

- Build in the checkout's own `target/`, the default. Never set `CARGO_TARGET_DIR` to a path
  under `/tmp`, `$TMPDIR` or `~/.cache`: such a target outlives the task that created it, no
  sweep reaches it, and one development machine collected 45 GB of them. The one external
  target is the read-only gate cache that `scripts/verify.sh` owns.
- One worktree per task, removed with its `target/` when the task's PR merges (the hub's
  `make worktree-rm` or `make worktree-sweep`). A built worktree is 5-50 GB; `make target-sweep`
  in the hub prunes stale artifacts from the ones that stay.
- `af` removes the sandbox and check runtime directories (`$TMPDIR/af-sandbox-<pid>-…`,
  `$TMPDIR/af-check-<pid>-…`) that a killed or aborted process left behind the next time it runs
  review or Task work; a directory marked `preserved` (a container's cleanup was not confirmed)
  is left for the operator. Do not clear `$TMPDIR` by hand while a review or Task runs: a live
  sandbox is a directory nobody else may touch.
- Integration tests launch `af` through `crate::common::af()`, which gives each test process a
  private `HOME` and XDG directories in check scratch (`AF_CHECK_SCRATCH`) or the system temp
  location (`TMPDIR` when set). Reusable Cargo targets must stay free of the registry links
  AF creates in test homes. Check-runtime cleanup removes these homes after the gate finishes,
  including after interruption. Standalone test homes use PID-scoped check-runtime naming
  and a lease inherited by child processes. The fixture publishes that name after creating its
  lease marker. An independently launched AF client using the marked home, including through a
  symlink, takes its own lease at startup. AF's runtime recovery can remove the home after the
  test process has exited and every lease descriptor has closed. A locked sibling directory
  identifies a removal even after the home has moved into its private claim. Independent clients
  refuse startup through the direct path or a symlink until recovery has removed the claim,
  including through a chain of 40 HOME symlinks on Linux.
  Unmarked homes with the same name pattern remain ordinary homes, including directly under
  `TMPDIR`. For standalone
  tests that run Tasks, place scratch on a volume with room for the production disk floor.
  A run ends with a sweep of what af keeps on the machine (ADR-0144), so always isolate the
  binary from the developer's Stores and campaigns.
- Everything else `af` keeps between runs is held to one machine budget, `[storage] max_bytes`;
  `af storage` shows it and `af storage prune --apply` reclaims it
  ([ADR-0144](docs/adr/0144-hold-afs-disk-use-to-a-machine-budget.md)).

## Invariants

- Task is the common execution abstraction. Every Pipeline has a public input/output contract,
  including embedded and generated Pipelines; newly generated plans require developer review and
  exact-plan approval before execution. The runtime's decisions, contracts and walkthroughs are
  indexed in [docs/task-execution.md](docs/task-execution.md). Native Review operations use
  common Task Attempts, preserve canonical domain receipts and require the Review verdict for
  acceptance
  ([ADR-0077](docs/adr/0077-run-captured-review-operations-under-common-task-attempts.md)).
- `af/TaskReviewConclusion@1` carries exact cumulative accounting and a checked Task log
  prefix; report snapshots are never summed as independent spend
  ([ADR-0078](docs/adr/0078-bind-review-conclusions-to-exact-task-accounting.md)).
- A rename-limit warning does not erase a complete diff Subject: preserve the full Add/Delete
  path set, record truncated rename linkage, and keep the fixed limit in the diff-policy identity
  ([ADR-0017](docs/adr/0017-record-rename-truncation-and-continue.md)).
- Retry-only Worker input is durable invocation authority: a Task Attempt's reservation names
  the admitted retry feedback (`feedback_ids`) before its context is bound, and a failed Attempt
  records typed feedback separately from its diagnostic; never derive a retry prompt from process
  memory or diagnostic prose
  ([ADR-0066](docs/adr/0066-reserve-task-attempts-before-binding-exact-context.md),
  [ADR-0095](docs/adr/0095-bind-legacy-task-context-and-retry-output-admission.md)).
- A source Manifest spells every path one way, with `af_contracts::encode_path`, and Snapshot
  content identity hashes that stored spelling; never add a second path alphabet or a spelling
  that differs by baseline ([ADR-0113](docs/adr/0113-ga-reads-only-what-ga-writes.md)).
- Every pipeline port is an explicitly typed table in every pipeline format, and every node
  declares its outputs; never restore the untyped string shorthand or an opaque port that the
  executor cannot dispatch
  ([ADR-0025](docs/adr/0025-require-typed-generation-outputs-in-version-2.md),
  [ADR-0113](docs/adr/0113-ga-reads-only-what-ga-writes.md)).
- Process supervision shared across architectural layers lives in the dependency-neutral
  `af-process` leaf; source capture, gates, and sandbox providers do not depend on reviewer
  adapters or fork deadline, process-group, stdin, and pipe-drain semantics per consumer
  ([ADR-0026](docs/adr/0026-share-process-supervision-through-a-leaf-crate.md)).
- Wise token use and minimum Worker context are the first two design values. Every model call has
  a bounded reservation and named informational purpose; every Attempt carries an exact context
  manifest. Parent transcripts, whole Ledgers, repository dumps, unrelated documents, and other
  Workers' private reasoning are absent by default; bounded Tool retrieval is recorded
  ([ADR-0028](docs/adr/0028-prioritize-wise-token-use-and-minimum-worker-context.md)).
- Review Tasks are light by default: one closed Round, then fix concrete Findings and run the
  deterministic project gate. Do not start a follow-up Review Task without human authorization.
  Convergence review requires an explicit human request and an authored bounded native Pipeline;
  `af review run/plan` refuses the retired `--heavy` flag. Resume retains the exact original plan;
  authorized continuation creates a new Task with exact prior ReviewHistory and Base, preserving
  Round bounds and earlier charges
  ([native Review](docs/task-execution/campaign-review.md),
  [original scope policy](docs/adr/0037-default-campaigns-to-one-round-light-review.md)).
- V3.1 delivery accepts only a verified Task whose target is clean and exactly matches its source
  Snapshot. It creates only a new local branch/worktree after explicit Task-ID confirmation,
  persists recovery state, and never commits, pushes, opens a PR, invokes a remote, or overwrites
  an existing branch or path
  ([ADR-0031](docs/adr/0031-deliver-verified-tasks-to-new-local-worktrees.md)). Its one exception:
  a verified read-only `verification` Task of another Task's recorded candidate delivers that
  candidate on the other Task's committed source, recording both Tasks; `af task materialize`
  writes an unverified candidate only under `--allow-unverified`
  ([ADR-0211](docs/adr/0211-give-the-agent-loop-its-verbs-and-deliver-a-verified-verification.md)).
- Scenario publication Actions require separate machine operation/destination authority. Generic
  `publish_pr` and `followup` also require an exact signed human decision (ADR-0274).
  `publish_performance_pr_v1` accepts scoped standing owner authority after native Task and
  measured evidence validation
  ([decision](docs/adr/2026-11-06-publish-verified-performance-under-standing-owner-authority.md));
  `publish_nightly_v1` accepts separately pinned machine release authority only after exact-source
  signed build, full verified native comparison and report validation
  ([nightly decision](docs/adr/2026-11-16-orchestrate-native-nightly-releases.md), binding on reviewed merge).
  These scoped paths do not change generic signed publication, Task delivery or Remote Checks.
  The existing Remote Check exception remains: for a check a Task
  pipeline's check node lists in `remote_checks`, the kernel pushes exactly the two branches
  `af-gate/<task-id>/base` and `af-gate/<task-id>/head`, built from Task Snapshots, and opens one
  draft gate pull request between them. It never force-pushes, writes another ref, merges, marks
  ready or comments, and never sends a candidate that changes `.github/`; the one label it sets or
  removes is `no-perf` on that gate pull request, as the mapping's `no_perf_paths` classify the
  whole candidate, and it never creates the label
  ([ADR-0196](docs/adr/0196-skip-pull-request-measurements-only-for-an-explicit-no-perf-label.md));
  when the Task finishes it closes that pull request and deletes exactly those two branches, each only while it still
  holds the commit the gate pushed (a lease on the deletion), and nothing else
  ([ADR-0144](docs/adr/0144-hold-afs-disk-use-to-a-machine-budget.md)). The
  pipeline chooses where a check runs; the operator's machine-local mapping supplies only the
  push target, and with it the authorization, and optionally its prose-only `no_perf_paths`. A pipeline with remote checks cannot be planned on
  a machine without a target, and its plan carries `publish-gate` and the `github:` destination,
  so confirming the plan is the consent. Delivery above is unchanged
  ([ADR-0140](docs/adr/0140-run-a-declared-check-through-a-gate-pull-request.md)).
- `af onboard` is deterministic and token-free. It may atomically create only an absent `.af/`
  authority bundle; it never overwrites existing policy, invents or hand-types lock digests,
  executes Gates, accesses credentials, or publishes repository changes. Emitted authority is
  project-owned and becomes trusted only after review and commit on an Authority Snapshot
  ([ADR-0032](docs/adr/0032-generate-review-authority-with-af-onboard.md)).
- Trusting configured Worker authority and intentionally executing `af review run --file FILE`,
  `af task start --file FILE --execute` or an approved captured plan with `af task run` authorizes
  delivery of each Worker's exact declared inputs for every retry and later Round or stage in that
  Task. Planning alone grants no execution authority. Do not ask for per-call confirmation;
  undeclared context, changed bindings, delivery, publication, and remote side effects remain unauthorized
  ([ADR-0033](docs/adr/0033-configured-workers-authorize-declared-input-delivery.md)).
- Admitted reviewer results may be shown as recorded, not gathered evidence when required sibling
  output is missing, but they never become a partial Ledger, satisfy Semantic Closure, or support
  convergence ([ADR-0034](docs/adr/0034-surface-partial-results-without-ledger-authority.md)).
- Review state belongs to the common Task Store, selected by the same `--repo`, `--state` and
  inspection `--workspace` selectors as other Tasks. The default Store uses an opaque hash of the
  canonical repository path under `$XDG_STATE_HOME/af/task/local`; an explicit Store must remain
  outside the repository and pass storage ownership admission. Task IDs address checked Task
  logs within that Store through a validated, domain-separated log identity; no Campaign label,
  manifest or enumeration supplies execution authority
  ([native Review](docs/task-execution/campaign-review.md)).
- Review records state the Task's wall-clock and exact cumulative/per-Attempt Provider usage as
  `af review report ID` prints them, and canonical Finding dispositions as
  `af review ledger ID` prints them. Complete ReviewHistory retains original Report/Finding
  identities and prior charges; current-Round report views never replace the complete Ledger.
- Workers reply through the typed `af.worker-reply/1` output ports. Canonical
  `review.kernel/ReviewerResult@2` remains a separate domain payload. A source-writing Worker
  declares one `af/TaskReviewProposal@1` beside one sealed candidate; the kernel checks the exact
  selected Attempt, original complete Round, selected Reviewer Result and canonical Report/Finding
  provenance, Evidence links and the complete sealed diff. A declaration grants no promotion or
  publication authority. The source-writing author remains independent from verification Workers
  ([native transport and proposals](docs/design/current-contracts-and-task-review.md#native-worker-transport-ownership)).
- Dynamic shards do not rewrite the planned DAG. Pipeline `af.pipeline/6` persists a complete
  Slice Set before a typed Scatter owns tagged child Attempts under the common Task allowance,
  and carries every completed, failed or missing outcome through a lossless Shard Set to
  whole-Subject closeout and Semantic Closure
  ([ADR-0039](docs/adr/0039-own-dynamic-shards-inside-a-typed-scatter-node.md)).
- Automatic Integration composes only selected, sealed, disjoint Proposal Manifests. It checks an
  unpromoted derived Snapshot and publishes only the checked internal head plus pending-verification
  claims in one transaction. Native Task Review binds parent source lineage and a `TaskReviewCommit@1`;
  acceptance requires the exact complete committed successor Round and its selected verdict.
  Branch and PR publication stay outside the kernel
  ([ADR-0040](docs/adr/0040-promote-only-checked-derived-snapshots.md),
  [native consolidation](docs/adr/2026-11-08-consolidate-current-contracts-and-task-review.md)).
- Diff review resolves policy, Base, and candidate selectors independently. An empty typed Change
  Set is refused before Gates, Provider admission, or Workers; it is never reported as a clean
  review ([ADR-0041](docs/adr/0041-make-review-selectors-explicit-and-refuse-empty-diffs.md)).
- Every packaged model Worker has an explicit admitted Provider binding. Runner adapters own
  their security flags; candidate project settings and Hooks cannot widen reviewer authority
  ([ADR-0042](docs/adr/0042-require-provider-bindings-and-isolate-claude-reviewers.md)).
