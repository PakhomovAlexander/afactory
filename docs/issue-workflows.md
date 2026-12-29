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
