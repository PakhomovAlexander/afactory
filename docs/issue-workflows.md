# Issue-oriented operator execution

Use the nine concrete Pipeline selections and staged replacement authority documented in the
[operator catalog and pilot runbook](../fixtures/issue-workflows/README.md). It includes native
accepted diagnosis/design stages, measured performance acceptance, local gates, shared read-only
verification, hard-migration inventory and cumulative issue/PR/Task pilot reconciliation.

The catalog is consuming configuration for Afactory's own work. Installation follows candidate
verification and review; no Task Worker changes `.af/`, machine credentials, captured historical
Tasks or remote references. The
[decision](adr/2026-11-12-refresh-issue-workflow-model-families.md) records the constraints and limits.

Pilot reconciliation binds the manifest issue URL to `requirements.issue_url` in the original
implementation's native structured requirements; research/design preserves it inside the complete
`original_issue` contract. Local unlinked Tasks remain valid outside pilot reconciliation.
Declared PR URLs must name the issue repository and are explicitly reported as unverified;
no remote lookup or external PR linkage verification occurs.

`design/astra-kimi` ends at accepted reusable design evidence; later default implementation is
an explicit separate composition. New launcher plans/compositions check latest available models
per family through token-free native catalogs. Historical inspection and lower-level native
planning retain their documented scope; no discovered model silently replaces a captured pin.

## Phase 2 AFL design workflow

The [AFL V1 design workflow](../examples/design/astra-kimi/design.afl) has its own
[package lock](../examples/design/astra-kimi/afl.lock). Check it with the repository's pinned
AF 0.16.0 release from the root of the checkout. The lock binds that release's built-in catalog.
The source-built CLI regression generates a lock for its own catalog in a temporary directory.

```sh
af lang check examples/design/astra-kimi/design.afl
af lang compile examples/design/astra-kimi/design.afl
af lang test examples/design/astra-kimi/design.afl.sim.json
```

Astra writes a design against the original requirements. Terra and Kimi challenge the same draft
in parallel, each without the other's findings. On an objection, Astra gets the previous draft
and both challenge reasons for one revision. Both lanes challenge that revision afresh. Sol
receives the draft and both verdicts only after both pass in the same round. A positive Sol verdict
allows a maintainer decision bound to that draft, the original inputs, and the review reasons.
An objection still open at the end of the second round yields `changes_requested` and skips both
Sol and the decision. The workflow ends at design evidence.

The workflow takes a captured `git.RepoTree`, the original requirements as text, and optional
bounded text for captured sources, measurements, comparison and accepted research. Retain the
artifact IDs and provenance when supplying evidence. Astra, Terra and Sol use read-only tree
mounts. The Kimi CLI lane takes a content-addressed text excerpt supplied from that same tree
through `source_excerpt` and must object if it lacks the evidence to judge the draft. Sol compares
the excerpt with the mounted tree before returning its verdict. A live pin
requires a host-admitted `kimi_cli` profile whose selector resolves to Kimi K3.1 Pro, the three
declared Codex provider bindings, and maintainer authority.

The strict [simulation suite](../examples/design/astra-kimi/design.afl.sim.json) covers clean
acceptance, repair followed by acceptance, and opposite challenge outcomes on consecutive
drafts ending in `changes_requested`. These cases use local mocks. The native catalog still
selects the [legacy pipeline](../.af/task-packages/design/astra-kimi/pipeline.toml) for native
Report Tasks. Native citation validation, sealed Documents and `af/ReportVerification@1`
receipts continue to come from that route.

## AFL performance research workflows

Phase 2 provides two locked AFL V1 workflows alongside the native Task selections.

- [`perf/research-experiment-codex`](design/afl-v1/scenarios/perf/research-experiment-codex/research-experiment-codex.afl)
  takes accepted Codex research for a broad or uncertain release-build bottleneck.
- [`perf/research-kimi-codex`](design/afl-v1/scenarios/perf/research-kimi-codex/research-kimi-codex.afl)
  takes accepted Kimi research with a measured reproduction of a known bottleneck.

The caller binds the accepted research Document and requirements as artifact references and
supplies the hypothesis from the research. The Codex implementer uses the accepted research as its
implementation brief and proposes a patch on the exact measured source. Both trials use the
same baseline commit, metric, and worker fingerprint. After a regression or tie, the
implementer can use the recorded scores to make one revised proposal against that baseline.

The goal is at least a 10% reduction in measured release-build elapsed time. A verified
improvement ends the experiment loop. Acceptance also requires passing Task checks on the
measured candidate, zero blockers from both independent reviewers, and an independent evaluation
pass. The output includes the verdict, research artifact reference, baseline and candidate commits
and scores, and the report digests for the baseline, candidate, and comparison. A failed
measurement stops the workflow before acceptance.

Live use requires an [admitted Codex implementer](afl-approval.md#codex-issue-implementer),
an admitted local repository with its `task` check profile, and an `@af/bench@1` harness for
`release_build_elapsed_ms`. Configure it to report the median in milliseconds of three cold
release builds per measured commit, as in the native release-build objective. The
[benchmark evidence rules](design/afl-v1/LANGUAGE-SPEC.md) govern measurement admission and
comparison. The AFL programs and their locks carry workflow definitions. Live host configuration
and native Task receipts have their own admission rules.

From the repository root, run the offline checks for both workflows with `af` built from this
checkout. Each neighboring `afl.lock` binds the source and the compiler's bundled packages.

```sh
for workflow in docs/design/afl-v1/scenarios/perf/*/*.afl; do
  af lang check "$workflow"
  af lang compile "$workflow"
  af lang test "$workflow" --seed 1..2
done
```

Each neighboring strict simulation suite covers direct acceptance, two regressions that exhaust
the revision budget, missing measurement, revision to an improvement, an improvement below the
threshold, independent evaluator refusal, and source movement after baseline measurement. The
suite scores are synthetic. The native TOML selections remain available during Phase 2.
