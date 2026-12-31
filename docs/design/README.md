# Design notes

The designs that still describe work in flight. They are direction, not an inventory of
shipped behaviour: the ADRs under [`../adr/`](../adr/) are the binding record, and where a note
and an ADR disagree, the ADR wins. Shared vocabulary is defined in
[`CONTEXT.md`](../../CONTEXT.md); the engineering values that order trade-offs are in
[`../values.md`](../values.md).

- [`worker-local-development.md`](worker-local-development.md) — pinned local development
  environments, immutable cache continuation, bounded knowledge retrieval and private Notes;
  trusted acquisition stays a separate operator action and sessions remain unsupported.
- [`worker-warm-layers.md`](worker-warm-layers.md) — splitting a Worker Attempt into carried
  layers (Notes, Head Delta, workspace, build cache) so later Rounds do not pay the cold start
  again. Packages P1–P3 are accepted as
  [ADR-0107 *Carry Worker Notes*](../adr/0107-carry-worker-notes-and-head-deltas-as-declared-warm-layers.md)
  through [ADR-0109](../adr/0109-rebase-warm-workspaces-at-stable-roots-with-digest-verification.md).
  P4, the session layer and Cold Closeout, never ran on the Task host and was removed by
  [ADR-0145](../adr/0145-read-only-what-this-release-writes-and-version-every-changed-shape.md);
  nothing further is planned.
- [`worker-warm-layers-plan.md`](worker-warm-layers-plan.md) — the package sequence for that
  design, and the Findings each package had to prove. The Task files under `.af/tasks/warm-layers/`
  name it as their plan.
- [`self-optimizer.md`](self-optimizer.md) — the design behind `af self optimize`. Milestones
  M1–M3 ship; the M4 heavy whole-Pipeline redesign in §10 has not started.
- [`research-pipelines.md`](research-pipelines.md) — research through `af`: warm Task checks,
  kernel-run measurements and comparisons, a report Task profile, bindings for every declared
  root port, and `af task gc`. Packages R1–R5 are accepted as
  [ADR-0131](../adr/0131-warm-task-checks-through-a-toolchain-keyed-bounded-cache.md) through
  [ADR-0135](../adr/0135-collect-finished-tasks-behind-a-tombstone-and-a-reachability-sweep.md),
  and the R6 campaign closed with its report verified; the report itself and its generated
  sources file were removed from the repository, and git history keeps them.
- [`remote-checks.md`](remote-checks.md) — a declared Task check run by a remote executor (a
  draft pull request and the repository's CI) and bound to the exact Snapshot, chosen by the
  pipeline's check node, for hosts too small to build the project. Package RC1 is accepted as
  [ADR-0140 *Run a declared check through a gate pull request*](../adr/0140-run-a-declared-check-through-a-gate-pull-request.md),
  and package RC3, which moves the choice from the machine to the pipeline, as its amendment of
  2026-10-05; the live proof is recorded in its §6, and adoption in this repository's policy
  follows the release.
- [`disk-budget.md`](disk-budget.md) — af holds a bounded, visible amount of disk: a stable warm
  cache key, one machine-wide budget evicted least recently used and enforced after every run,
  collection that reaches every Store, an af-owned scratch directory and `HOME` for every check, and removal of
  what Workers and gates leave in Claude and GitHub. Accepted 2026-10-07; package D1–D5 in flight.
- [`project.md`](project.md) — one **Project** entity per repository (identified by the root
  commits every Snapshot already carries), its **Workspaces** (one registered checkout per
  workstream, adopting the `workstreams/` habit), kernel-measured **Surveys** of tree, history,
  contributors, decisions and af activity recorded by a token-free **Surveyor** at onboarding and
  after runs, and bounded **Project Briefs** that a pipeline carries to chosen Workers on a
  declared port; all behind `af project`. Proposed 2026-10-19; package PJ1, PJ1b, PJ2 and its collection
  companion implemented on branch `design/project` with
  [ADR-0158](../adr/0158-give-a-repository-one-project-identity-and-register-its-checkouts-as-workspaces.md)
  and [`../project.md`](../project.md), [ADR-0159](../adr/0159-measure-a-project-into-surveys-with-a-token-free-surveyor.md),
  verified by af Tasks, and PJ3 (Project Brief) with
  [ADR-0160](../adr/0160-carry-a-bounded-project-brief-on-a-declared-port.md); PJ4–PJ5 not started.
- [`telemetry.md`](telemetry.md) — Telemetry: a separate, machine-only, bounded store of spans,
  events and content-addressed blobs that the kernel writes and never reads — kernel phases,
  supervised processes with their resource use, harness turns, tool calls and reasoning, the
  configuration a run ran under, a mirror of the Store's events, failures — with `af telemetry`
  views, OTLP and Perfetto exports, and an optional loopback receiver for the harnesses' native
  OpenTelemetry. Packages T1–T6; under review, nothing shipped.
- [`continuous-performance.md`](continuous-performance.md) — a paired, same-host performance
  laboratory for pull requests, nightly runs, releases and experiments: a reviewed registry,
  frozen plans, exact `paired_median_tolerance_v2` verdicts, health sentinels, profiles,
  archive and calibrated, advisory-first enforcement. Accepted 2026-10-19; package p1, the
  contracts, registry, planning and verdicts, is
  [ADR-0162](../adr/0162-freeze-performance-plans-and-judge-them-by-exact-paired-verdicts.md),
  and p2–p8 are in flight.
- [`issue-triage.md`](issue-triage.md) — filing an issue raw (one sentence, evidence, an
  optional repro, the `triage/pending` label) and triaging it asynchronously: two models classify,
  size and route each issue through a report Task on the owner's executor, recorded as the
  namespaced `class/`, `size/`, `pipeline/` and `triage/` labels and an `af/issue-triage@1`
  document. Accepted 2026-10-30; rollout step 1, the raw issue template, the loosened bug
  template, `scripts/backlog-labels.py` and the filing rule in [`AGENTS.md`](../../AGENTS.md),
  ships; step 2, the `triage` kind, the triager packages, the `af/issue-triage@1`,
  `af/issue-triage-merged@1` and `af/issue-triage-hold@1` schemas and
  `scripts/backlog-check-triage.py`, is staged under
  [`fixtures/issue-triage/`](../../fixtures/issue-triage/README.md) and installed by the owner;
  step 3 adds the runner, hermetic tests and a staged first-week dry-run schedule, with the
  [operator runbook](../issue-triage-runner.md). Deployment, live backfill and the plugin remain
  later steps; the runner tests claim no live coverage.
- [`pi-provider.md`](pi-provider.md) — AF's confined Pi SDK host: official Pi 1.4.0,
  Node >=22.19, provider-neutral chat/auth resolution, explicitly selected private profiles,
  offline configured/cached catalogs, content-pinned installed provider registration, honest
  unavailable identity, exact captured authority and native per-inference accounting. See the
  [provider integration decision](../adr/2026-11-07-generalize-pi-provider-authority-with-explicit-profile-capabilities.md).

- [`pi-provider-validation.md`](pi-provider-validation.md) — retained original issue #494
  observation, both historical measurement runs, current validation checks and a reproducible
  source-content projection binding the fresh manual measurement without self-reference.
- [`self-improving-sdlc/`](self-improving-sdlc/PLATFORM-DESIGN.md) — self-improving autonomous
  SDLC platform architecture split into the generic multi-repo platform
  ([`PLATFORM-DESIGN.md`](self-improving-sdlc/PLATFORM-DESIGN.md)), the AFactory self-hosting
  dogfooding profile ([`AFACTORY-PROFILE.md`](self-improving-sdlc/AFACTORY-PROFILE.md)), the
  12 `v0.16.0-rc.13` empirical gaps (11 runtime-observed plus 1 source-confirmed pre-execution
  diagnosis, [`EMPIRICAL-GAPS-RC13.md`](self-improving-sdlc/EMPIRICAL-GAPS-RC13.md)), and the
  consolidated formal reference specification ([`FORMAL-SPEC.md`](self-improving-sdlc/FORMAL-SPEC.md),
  `B01`–`B43`). Accepted direction 2026-12-30; Phase 1 implementation starts after the separate
  empirical-gaps workstream lands, while Phase 1 autonomous activation additionally requires
  explicit owner confirmation of both (a) initial Tenant #1 rolling budget caps and (b) the
  Ring-1 meta-optimizer self-edit policy (immediate auto-promotion vs. 24-hour veto window).
