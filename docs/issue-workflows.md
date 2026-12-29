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
