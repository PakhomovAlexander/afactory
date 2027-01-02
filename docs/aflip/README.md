# AFL Improvement Proposals

An **AFL Improvement Proposal (AFLIP)** is a versioned design record for a change that people or agents can observe when they write, check, or run AFL. Anyone using AFL can author one. Start with the smallest program whose meaning or outcome would change.

This is Afactory's proposal registry. The [governance ADR](../adr/2026-12-09-aflip-governance.md)
describes the use of the registry. The [governance charter](proposals/2026-12-09-aflip-process/proposal.md)
is accepted on verified merge, and the [evidence-typing draft](proposals/2026-12-09-type-check-evidence/proposal.md)
shows how to turn an observed problem into a testable language proposal. Follow the
[charter record](proposals/2026-12-09-aflip-process/record.json) and the
[evidence-typing record](proposals/2026-12-09-type-check-evidence/record.json) for current status,
decisions, availability and next steps.

## Find or file a proposal

Run these commands from this directory with Python 3. The tool reads the files in this checkout and writes its result to stdout.

```sh
python3 aflip.py list --json
python3 aflip.py list --status review --json
python3 aflip.py show AFLIP-2026-12-09-type-check-evidence --json
python3 aflip.py check --json
```

JSON responses identify their format as `aflip-registry/1`. A successful `list` returns `proposals`, `show` returns one `proposal` with its text, and `check` returns the record count. A malformed registry or unknown proposal ID yields `ok: false`, an `error` message and a nonzero exit status.

1. **Search by behavior.** Read the titles, related design rules and existing drafts. Search the proposal bodies too, for example with `rg -in 'checks_digest|check evidence' proposals`. If another author is solving the same problem, add your example and attribution to that proposal.
2. **Create a draft.** Copy the [template directory](template) to `proposals/YYYY-MM-DD-specific-topic/`. Use the creation date in UTC. Set `id` to `AFLIP-` plus the directory name and match the ID, title, kind and relations in the Markdown header. A draft needs a steward, a concrete problem, one example, the desired outcome and the next action. Use a more specific topic if the directory name is already taken.
3. **Check and submit.** Fill in both files and run `python3 aflip.py check`. Share the draft through Afactory's normal contribution route. Each proposal has its own directory, so independent submissions need no shared counter or index edit. [Contribution guide](../../CONTRIBUTING.md)

## Read an AFLIP as an agent

| Question | Where to look |
| --- | --- |
| What changes, and why? | `proposal.md` gives the observable rule, alternatives, examples and conformance cases. |
| What can I do next? | `steward` and `next_action` in `record.json` identify who is carrying the proposal and the next concrete action. |
| Which exact design was accepted? | Match the computed `subject_sha256` in `show --json` with the review and decision entries. Follow the evidence to verify authority and disposition. |
| Can I emit this syntax or rely on this behavior? | Read `availability[]` for the relevant version, surface and scope. Check your installed release, packages and feature support against that evidence. An empty array means no availability is recorded. |
| What if my pinned release predates a change? | Use its spec, schemas and conformance evidence. The registry retains old decisions and their release entries across supersession. |

Existing AFL releases are the baseline. Their supported features do not need retroactive proposals.
For a new behavior, an empty availability list tells you to look for independent release evidence
before generating code that depends on it. [AFL language specification](../design/afl-v1/LANGUAGE-SPEC.md)

Run `python3 -I -B aflip.py check --json` and `python3 -I -B test_aflip.py -v` from this directory.
The tests exercise template intake, exact-revision decisions, scoped availability and supersession
in temporary registries. The full and native Task gates run both commands through `make aflip-check`.

## Review, adoption and supersession

The charter defines Afactory's AFLIP governance process, ratified with verified Task Store
provenance (`aflip-adoption-design-20261209-r04`) and project-owner approval (`Issue #1558`),
effective on verified merge.

The offline checker validates record structure, subject digests and distinct reference strings.
Before recording an acceptance, resolve the references in the authoritative Task Store. Trace
the Terra and Kimi artifacts to separate selected Attempts in their expected roles under the same
captured plan. Both challenges must pass on the same sealed Document, original Requirements,
passed report check and source Snapshot. Recompute the proposal digest from those Requirements.
Check that the final verifier received those exact two artifacts and evaluated the same subject,
and that accepted report provenance retains the distinct passed evaluation and both challenges.
Different locators may resolve to one artifact, and retries by one producer cannot supply the
independent pair. Obtain an attributable project owner or scoped human delegate decision on the
same digest. Material revisions require fresh challenges, evaluation and decision.
[Charter review rules](proposals/2026-12-09-aflip-process/proposal.md#review-and-decision) ·
[Design Pipeline](../issue-workflows.md)

Use the merged default branch to establish product status. Record process availability against
the effective revision and adoption evidence. For language, tooling or package changes, record
each supported version, surface and scope with its release and conformance evidence. Publish
only the public-safe references needed to verify the recorded decision and availability.

Keep shared IDs when proposals overlap. If stewards consolidate duplicate drafts, retain the
withdrawn ID with the reason and a link to the continuing proposal, and carry examples and
objections forward with attribution. Recheck overlapping decisions and accepted prerequisites
against the merge base. For a full replacement, accept one immediate successor and mark the
predecessor superseded in the same change. Keep the predecessor's ID, original decision and
historical availability. [Charter lifecycle](proposals/2026-12-09-aflip-process/proposal.md#review-and-decision)
