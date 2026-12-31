# Issue capture and asynchronous triage

Status: accepted by the owner on 2026-10-30, revision 3. Decisions 1 to 8 in §2 are the
owner's; revision 2 folded the 19 findings of the af review `triage-design-1` (Codex
gpt-6-astra, medium); revision 3 closes the last two open questions.

AF-managed development now captures defects in the private [Project backlog](../project-backlog.md).
The issue templates and the triage design below describe the separate process for issues
already on GitHub and submissions from external reporters.

## Current staged single-model flow

On 2026-11-03 the owner selected a reusable custom structured Task capability for the next
business flow: one captured issue input, one `gpt-6.2-sol` medium Worker on `codex-personal`,
and a typed triage proposal, without a mandatory semantic verifier. The implementation and
installation recipes are staged under [custom Tasks](../../fixtures/custom-tasks/README.md),
with the [structural acceptance decision](../adr/2026-11-03-accept-package-defined-structured-tasks.md).
That staged package supersedes the report-profile recipe below for this single-model flow.
It preserves held and missing-information outcomes and captures bounded cited knowledge with
explicit absence and freshness. Structural validation is not a second judgement or publication
approval. The two-model publication runner, labels and scheduling described below remain the
older deferred design; they are not prerequisites or effects of this custom Task.

## 1. Problem

The repository has 54 open issues on 2026-10-30. Only 32 carry a label, and the labels that
exist (`bug`, `enhancement`, `Agent UX Improvement`, the legacy `test-perf`) say nothing about
how hard an issue is or which pipeline should take it. A hand triage of all 57 open issues on
2026-10-30 took one session and found three issues fixed on `main` and never closed (#196,
#357, #436), and three more partly fixed (#425, #393, #284) with the shipped items unmarked.

Two costs follow. The owner, or an agent working an af Task, finds a defect mid-work and must
either stop to classify it or lose it. And nobody can answer "what can the light pipeline take
tonight" without reading every issue again.

The fix has two halves. Filing an issue costs one minute and no judgement: a title, evidence,
an optional repro. A separate process, running on its own schedule, classifies the issue,
estimates it, names the pipeline and model that should take it, and records all of that as
labels for people and as a typed document for agents.

## 2. Decisions taken by the owner

1. The triage process runs on the Claw executor (`claw-3`) as a cron job, beside the nightly,
   using the `codex-personal` login registered there. GitHub Actions is
   not an option: the repository's Providers are OAuth CLI logins, not API keys.
2. Two models triage every issue independently, and the comparison runs through an af
   pipeline, not an ad hoc script.
3. `perf` is a class of its own, not an area under `bug` or `feature`.
4. Complexity is two labels, `size/` and `pipeline/`, not one combined tier.
5. A new raw template is added, and the existing bug template's required fields are loosened
   as well, so outside reporters are not turned away by a form.
6. There is no `area/` namespace; where an issue lives is derived from the author's repository
   citations at read time (§4).
7. When an implementer finds the size estimate wrong, it posts a comment on the issue saying
   so, and that comment is a re-triage trigger (§6.6). The implementer never sets labels.
8. The verifier's own class and size travel in the text of its `af/ReportEvaluation@1`, as a
   second `Triage` block the check parses. No typed kernel field is added for triage.

## 3. Capture

### 3.1 Public GitHub issue forms

Three plain-language issue forms under `.github/ISSUE_TEMPLATE/` capture external submissions
without internal vocabulary and retire the earlier `raw.yml` and `feature_request.yml` forms:

- `.github/ISSUE_TEMPLATE/first_run_feedback.yml`, "First-run feedback"
  (`labels: [triage/pending]`): requires only **How did your first run go?**, with optional
  step, version, OS/architecture, expected outcome, and short redacted error fields.
- `.github/ISSUE_TEMPLATE/ask_a_question.yml`, "Ask a question" (`labels: [triage/pending]`):
  requires only **What is your question?**, with optional version, OS/architecture, expected
  outcome, and short redacted snippet fields.
- `.github/ISSUE_TEMPLATE/bug_report.yml`, "Report a reproducible bug"
  (`labels: [bug, triage/pending]`): requires only **What happened?**, with optional version,
  OS/architecture, expected result, and short redacted error fields.

Every form opens with a pre-submission notice stating its audience, public visibility (requiring
GitHub sign-in), private security reporting via GitHub Private Vulnerability Reporting
(`/security/advisories/new`, documented in `SECURITY.md`), and what to omit (prompts,
tokens, API keys, private repository names/paths, and raw logs) with concrete redaction
examples. `.github/ISSUE_TEMPLATE/config.yml` disables blank issues, omits disabled GitHub
Discussions links, and points security reports directly to GitHub Private Vulnerability
Reporting (`/security/advisories/new`).

Every form applies `triage/pending` so all new external issues enter the same triage queue.
The `bug` queue hint on `bug_report.yml` (and any legacy `enhancement` label on existing
issues) remains a queue hint that the runner is authorized to replace (§6.5).

### 3.2 Capture from a development session

As soon as you observe a defect or gap, choose a unique producer Report ID and record the
fact in your Project Workspace.

```sh
af backlog record --report-id "$report_id" --title "$title" --observed "$fact" --json
```

Attach private UTF-8 evidence with `--evidence-file` and reproduction steps with `--repro`.
Keep the receipt. If its delivery is interrupted, repeat the identical command from the
same Workspace and source revision. Resume the current Task after local capture.
Leave classification, estimation, deduplication and publication to the backlog process.
The supervising developer records observations from Workers whose isolated source trees
have no access to the Project Store.

### 3.3 Evidence conventions

Evidence is more useful to the triager when it is one of these, in this order of preference:

1. An af Task id plus its workstream, so the triager can read `af task show --checks`.
2. A commit sha or PR number on `main` the behaviour was observed on.
3. The exact command and the stderr line, in a fenced block.
4. A repository-relative file path with a line number, as `crates/af/src/main.rs:3485`.

Prose alone is accepted and triaged with lower confidence.

## 4. Labels

Every triage label is namespaced. The namespace is for parsing; the value is for reading. The
triage runner and the owner set these; nobody else does.

| Namespace | Values | Cardinality | Meaning |
|---|---|---|---|
| `class/` | `bug`, `perf`, `feature`, `aix`, `uix`, `sdlc`, `security`, `docs`, `research`, `decision` | exactly one | What kind of work it is |
| `size/` | `S`, `M`, `L`, `XL` | exactly one | Effort by the rubric in §5 |
| `pipeline/` | `light`, `default`, `design`, `hand` | exactly one | Which af pipeline, hence which model, takes it |
| `triage/` | `pending`, `needs-info`, `disputed`, `maybe-fixed`, `duplicate`, `held` | zero or one | Process state |

Class definitions:

- `bug`: af does something other than its documentation, contract or ADR says.
- `perf`: a measured cost (time, tokens, disk, memory) that is higher than it should be, with
  the number in the issue. A wrong number is a `bug`.
- `feature`: a capability or contract that does not exist.
- `aix`: agent experience, the ergonomics of af for an agent that drives it: output shapes,
  next-action lines, JSON documents, prompts.
- `uix`: human experience: the TUI, help text, first screens, onboarding.
- `sdlc`: tests, CI, gates, release, repository process, test speed and flakes.
- `security`: a trust-boundary defect. The runner never labels or comments on one in public;
  see §7.
- `docs`: documentation alone.
- `research`: a study whose output is a report, not code.
- `decision`: nothing moves until the owner chooses; the comment names the choice.

**Precedence.** The definitions overlap (#432 is a contract bug, an agent-facing JSON shape
and a TUI screen at once; #211 is a measured gate latency and a gate process change). A triager
takes the first matching class in this order: `security`; `decision` when the issue is
explicitly blocked on an owner choice; `research` for a report-only deliverable; `docs` for a
documentation-only change; `bug` for violated documented behaviour, except that measured
excessive resource consumption is `perf` unless the measurement itself is wrong; `perf`; `aix`;
`uix`; `sdlc`; `feature`. When several experience or process classes match, the class is the
one named by the issue's primary acceptance criterion, ties broken in the listed order; the
others are named in the rationale. There is no `area/` namespace (owner decision, 2026-10-30):
where an issue lives is derived at read time from the author's repository citations, whose first
path component names the crate or script directory.

`triage/` states:

- `pending`: not yet triaged, or re-triage requested.
- `needs-info`: the triager could not reach a confident class or size; the comment asks one
  concrete question. A reply from anyone re-enters the queue (§6.6).
- `disputed`: the two triagers disagree on class or size; the comment carries both rationales.
  An owner label sets the effective recorded value without resolving the author/verifier
  disagreement (§6.5).
- `maybe-fixed`: the weekly sweep found an explicit completed-fix reference on `main`; the
  comment carries the evidence.
- `duplicate`: both triagers named the same open issue as the subject; the comment names it.
- `held`: the issue is under private owner review (§7) and no runner touches it.

Existing labels migrate once, by script: `Agent UX Improvement` becomes `class/aix`; `test-perf`
becomes `class/sdlc`; `bug` and `enhancement` stay as the labels the outside
templates apply, and triage replaces them with `class/bug` and `class/feature`. The PR labels
(`test:*`, `release:*`, `no-*`) are unchanged: they select validation classes on pull requests
and are not issue labels.

## 5. The size rubric

The replacement operator catalog and its exact model roles are staged in
[Issue-oriented operator Pipelines](../../fixtures/issue-workflows/README.md). After its reviewed
installation, `pipeline/light`, `pipeline/default` and `pipeline/design` remain classification
hints; the launcher chooses concrete issue-oriented names and checks scope facts. The table
below supplies current staged execution guidance. Captured Tasks retain their original rubric
bytes; new execution uses the versioned catalog.

The rubric is what makes two models and the owner reach the same estimate. Sizes are evaluated
in descending order, `XL`, `L`, `M`, `S`, and the first match wins. Insufficient evidence
produces `needs-info`, never an invented size.

| Size | Test, in order | Default pipeline | Model and reviewers |
|---|---|---|---|
| `XL` | Needs a design document and owner decisions before any code. | `design` (`design/astra-kimi`) | Astra medium design challenged independently by Terra high and Kimi high, accepted by Sol medium; no implementation Task until the design is accepted |
| `L` | Changes a contract, schema version, budget or sandbox boundary, or needs several Tasks. | `design` (`design/astra-kimi`) | A workstream: accepted Astra medium design challenged independently by Terra high and Kimi high, accepted by Sol medium before the first implementing Task, then `default` per Task |
| `M` | Everything understood well enough to implement that is not `L` or `S`: two or three crates, a new fixture or test class, an additive field under an existing document version, a new or amended ADR that records a bounded change. | `default` (`bugfix/default-codex` or `impl/default-codex`) | GPT-6.2 Sol medium implementer; GPT-6.1 Terra high bugs and correctness reviewers; GPT-6.2 Astra medium evaluator. Every bound result is required for closure |
| `S` | All of: one module; repro present or derivable from the evidence; no schema, contract or budget change; no new fixture or test class; no ADR. | `light` (`bugfix/light-kimi-terra-sol`) | Implementer: Pi `kimi-coding/k3.1-pro` high; correctness reviewer: `gpt-6.1-terra` high; evaluator: `gpt-6.2-sol` medium |

Two rules the check enforces mechanically (§6.3):

- A proposed contract, schema-version, budget or sandbox-boundary change forces at least `L`.
  Citing an existing ADR as evidence of expected behaviour does not affect size; a needed new
  or amended ADR is recorded in the document's `adr` field and makes `S` impossible, so the
  Task that writes it runs on `default` at least.
- `pipeline/` follows size (`S` to `light`, `M` to `default`, `L` and `XL` to `design`) unless
  the owner has set `pipeline/hand`, for a configuration edit, a documentation line or a GitHub
  action where a model Task would cost more than the change. The triager may propose `hand` in
  its rationale; only the owner sets it.

The hand triage of 2026-10-30 (`review-context/hand-triage-2026-10-30.json`) is a baseline for
calibration, not expected output under this rubric. Its "easy" set (#474, #432, #430, #355,
#211, #207, #199, #139) is re-evaluated by the rules above before any count is published: #474
amends ADR-0170's deadline semantics, so it is at least `M` with `adr` set; #432 adds a group to
the `af/task-attention@1` document, an additive field under the existing version, so `M`; the
rest stay candidates for `S` until a triager confirms the repro.

## 6. The triage pipeline

### 6.1 Shape: a report Task, not a new profile

The kernel's installed profiles are implementation, verification, document and report
(docs/tasks.md; ADR-0133). None is an evaluator-free Task with an arbitrary output, and adding
a package named `kernel/triage` would not create one. Triage therefore runs as the **report
profile**, which already has the shape decision 2 asks for: one author, a protected token-free
check, and one independent verifier reading the same Snapshot (ADR-0133, decisions 1 and 5).

- The business kind is `triage`, an `af.task-kind/3` package with `profile = "report"`, so Task
  files and `af task list` say what the Task is while the kernel runs the installed operators.
- The **author** slot is the first triager: Codex `gpt-6.2-sol`, `model_reasoning_effort =
  "medium"`, Provider `codex-personal`, `read-source` only (no `execute-checks`, so no shell).
  It returns an `af/DocumentDraft@3` with two required sections, `Triage` (the
  `af/issue-triage@1` document in one fenced `json` block, §6.3) and `Rationale`, beside the
  sections the installed report policy requires of every report (`Findings` and
  `Recommendation` in this repository), and tagged `repository` entries in `citations` for every file it relied on.
  Owner decision, 2026-10-30: the installed report policy's required sections apply in addition
  to `Triage` and `Rationale`, so in this repository a triage draft has four.
- `report_seal` and `report_check` are the kernel's: the Document is bound to the exact source
  Snapshot of `main`, and every citation is resolved against that Manifest, so a path the issue
  invented, a symlink or a binary fails the check and suppresses the verifier (ADR-0133,
  decision 5).
- The **verifier** slot is the second triager: Codex `gpt-6.1-terra`, effort medium, Provider
  `codex-personal`, `read-source`. Its requirements say: classify the issue yourself by §4 and
  §5 before reading the author's `Triage` section, then return `af/ReportEvaluation@1` with
  `verified` only when your class and size equal the author's, and in every outcome your own
  class, size and reason in the evaluation's text as a second `Triage` block in the same JSON
  shape (decision 8), which the check parses and requires. A verified Task whose two documents
  agree is agreement; a `changes_requested` Task whose evaluation names a different class or
  size is a dispute; a failed check is a failed Attempt, never a guessed label.
- The runner reads `af task output --port report` and `af task show --json` after the Task
  finishes and runs `scripts/backlog-check-triage.py` on both (§6.3) before any write to GitHub.

Both replies go through the typed Codex path (ADR-0208): a reply that
does not parse is a failed Attempt. Budget per Task: 150k chargeable tokens, `max_attempts`
as the report pipeline's 8 (two model Attempts, two admissions, room for one retry each),
`wall_ms` 20 minutes. A Task that exhausts its budget leaves the issue `triage/pending` for the
next run, at most three times, then `triage/needs-info` with the reason. Owner decision,
2026-10-30: this budget stands, and each triager's Attempt allowance is lowered to fit it,
40,000 tokens and 500,000 ms. The planner reserves two Attempts per triager and both Provider
admissions (2 × 40,000 + 2 × 32,768 = 145,536 tokens; 2 × 500,000 ms, two 45,000 ms
admissions, the report policy's 60,000 ms check and 5,000 ms to start the run, 1,155,000 ms);
a triager call in the backfill of 2026-10-30 cost about 20,000 tokens and 20 seconds.

The rollout (§8) proves this shape with a compiling example plan before any runner code.

### 6.2 Inputs to a triager

The runner writes, per issue, a `report_sources` file in the `af.document-sources/1` shape
(ADR-0133, decision 3: at most 256 entries, 256 KiB each, 512 KiB in total, 640 KiB file; a
file over a bound is refused at planning). Everything in it is deterministic and token-free:

- `issue`: the body and comments from `gh issue view --json`, with the body's sha256;
- `citations`: every mention of `#N` in `CHANGELOG.md`, `changelog.d/` and `docs/adr/` on the
  captured `main` commit, with ten surrounding lines;
- `pulls`: open and merged PRs whose title or body names `#N`, with their closing references;
- `neighbours`: the ten open issues nearest by title, for duplicate detection;
- `excerpts`: up to 200 lines around each `path:line` the body names, read only from the
  pinned `main` Git manifest by canonical repository-relative path with a positive line number
  at most the file's line count. Manifest spelling and membership are the path authority;
  internal colons, backslashes and spaces stay in the path before its final numeric suffix.
  Bracketed references (`[path:line]`) and comma- or semicolon-separated references each
  supply their own captured excerpt, including paths with internal spaces.
  Absolute paths, traversal, symlinks, binaries, paths outside the manifest and URLs are refused
  and recorded as missing evidence; at most 16 excerpts and 128 KiB in all;
- `rubric`: §4 and §5 verbatim, and the Task's requirements repeat them.

Truncation and refusals are recorded in the file before any Provider call. The source Snapshot
is the `main` commit the sources were built from, so the author's citations resolve against the
same tree the runner read. Issue text comes from anyone with a GitHub account and is untrusted:
the requirements say so, the reply is a typed document, and the only effects are the labels and
the comment the runner applies after the check passes.

### 6.3 The documents

The author's `Triage` section holds one `af/issue-triage@1`:

```json
{
  "schema": "af/issue-triage@1",
  "issue": 432,
  "body_sha256": "…",
  "class": "bug",
  "size": "M",
  "pipeline": "default",
  "adr": null,
  "confidence": 0.86,
  "rationale": "One function, TaskAttentionV1::of, puts every planned and waiting Task in
    the approval group; the fix adds a group to af/task-attention@1 and four call sites.",
  "resolution": {"state": "open", "evidence": [], "addressed": [], "remaining": []},
  "duplicates": [],
  "needs_info": [],
  "acceptance": "af task list --attention shows a Task that needs input under its own
    heading, and the task-attention JSON group names it."
}
```

`resolution.state` is `open`, `partial` or `fixed_candidate`; `evidence` lists commits or PRs
on `main`, `addressed` and `remaining` the acceptance items each covers. A reachable commit
proves neither full nor partial completion: the check verifies that each reference exists and
is reachable from the captured `main`, and both triagers must support the claimed state before
the runner acts on it. `adr` names a new or amended ADR the change needs, or is null.

`scripts/backlog-check-triage.py` validates the author's JSON against
`schemas/issue-triage-v1.json` and the verifier's evaluation against the kernel's
`af/ReportEvaluation@1`, then applies the hard rules: a contract, schema-version, budget or
sandbox change in the rationale with a size below `L`; `adr` set with size `S`; a
`fixed_candidate` or `partial` without reachable evidence; a `security` class anywhere. Any of
these refuses the Task's output and the runner records why.

**Merge and verdict.** One rule produces the single record the runner publishes, in this order:

1. `security` from either triager, or an existing `class/security` or `triage/held` label:
   hold (§7); no other step runs.
2. `needs_info` non-empty from either, or `confidence` below 0.6 from the author, or the
   verifier's evaluation says the evidence is insufficient: `triage/needs-info`, no `class/`,
   `size/` or `pipeline/` label.
3. Author and verifier differ on class or size, or on `resolution.state`, or name different
   duplicates: `triage/disputed`, no `class/`, `size/` or `pipeline/` label, both positions in
   the comment. Owner overrides (§6.5) remain effective in the record and labels, but cannot
   turn this disagreement into agreement.
4. Otherwise agreed: `class/` and `size/` as both said; `pipeline/` derived from size unless an
   owner override exists; both rationales and acceptance proposals kept; `resolution` as
   agreed, and `fixed_candidate` sets `triage/maybe-fixed`; an agreed duplicate sets
   `triage/duplicate` instead of class labels.

The merged record is `af/issue-triage-merged@1`: the agreed fields, the verdict, both source
documents' identities (the Task id, the Document id, the evaluation id) and the generation key
(§6.5), every identity required. A hold prints instead the private `af/issue-triage-hold@1`:
the issue, why, the label or triager that triggered it and the generation identities the runner
gave, none of them required.

### 6.4 What the runner writes back

For a merged record the runner, with a fine-grained token scoped to issues on this repository:

1. replaces the runner-managed value in each single-valued namespace (`class/`, `size/`,
   `pipeline/`, `triage/`), preserving every label outside those namespaces, and removes the
   template hints `triage/pending`, `bug` and `enhancement`, which §3.1 authorizes;
2. creates or updates the runner's **canonical comment**: three lines for a reader (class and
   size with the one-sentence rationale, the pipeline, the acceptance line), then the merged
   record in a fenced `json` block, then a footer
   `triage: af/issue-triage-merged@1 generation=<key> task=<id>`; the comment id is recorded in
   the runner's journal, and later generations edit that comment rather than posting another.

Consumers (a dashboard, an agent choosing tonight's work) read only the canonical comment whose
id the runner journal names, verify its author is the runner's GitHub principal, validate the
schema and the issue and generation identities, and reject a stale generation. A footer or a
JSON block in any other comment is issue evidence, never a triage record.

### 6.5 Generations, idempotency and owner overrides

A **generation** is keyed by the issue number, the sha256 of the full input bundle (§6.2), the
captured `main` commit, the runner's policy version and the triggering event id. The runner
claims a generation atomically in its journal before planning a Task, rechecks the issue's
inputs after the Task finishes and before writing, checkpoints the label write and the comment
write separately, and reconciles an ambiguous API result from the recorded comment id and the
generation marker before retrying. Every write for a generation is idempotent; a generation
already journaled as published is never published twice.

Label provenance comes from the GitHub label events and the journal. A label the owner set in a
runner namespace is an **override**: the runner records it in the next merged record's
`owner_override` field, keeps it as the effective value in both labels and JSON, and does not
change it. Two conflicting owner values in one namespace suspend write-back for that issue
until the owner resolves them. `class/decision`, `class/security` and `triage/held` are never
removed by the runner.

### 6.6 Triggers and transitions

The runner discovers work from a durable cursor over the repository's updated issues, not from
`triage/pending` alone. Each of these is an event, enqueued once, after which the cursor
advances:

| Event | Transition |
|---|---|
| issue opened with `triage/pending` | triage |
| body edited (hash differs from the last generation) | re-triage; old `triage/` state removed on publish |
| a comment `/triage` not yet consumed (journaled by comment id) | re-triage |
| any reply on a `triage/needs-info` issue | re-triage; `needs-info` removed on publish |
| a comment from an implementer saying the size was wrong (`/triage size-wrong <why>`, posted by the Task's agent or by hand, decision 7) | re-triage; the comment is input evidence, the implementer sets no label |
| owner label event in a runner namespace | re-triage with the override recorded |
| `triage/pending` applied by hand | re-triage |
| new `main` commit that cites `#N` in shipped evidence | weekly sweep (below), not a model run |

The GitHub adapter overlaps the saved high-water timestamp by one second to account for the
REST API's strict `since` boundary. Repeated observations retain exact event deduplication;
an incomplete paginated scan leaves the cursor and queue unchanged.

### 6.7 Schedule, admission and the weekly sweep

Every 30 minutes a single-instance runner on `claw-3` takes the shared machine lease and fence
of ADR-0240 non-blocking, deferring when the lease is busy or its ownership uncertain. Deployment
wires the nightly build and the triage runner into the same anchored lease; scheduling them
beside each other provides no exclusion (`scripts/nightly/build.py` takes no lock of its own).
Under the lease it admits at most four issues per tick, each Task with `wall_ms` 20 minutes and
the batch bounded at 90 minutes, and releases the lease only after every owned process has
stopped and cleanup is confirmed.

Spend is a cap, not a retrospective check: before admission the runner reserves the Task's whole
allowance (150k tokens including both Provider admissions and retries) in a persistent daily
ledger, in the `claw-3` timezone, and admits only when settled usage plus outstanding
reservations plus the new reservation is at most 2M. Settled usage comes from `af task show
--json`; unknown usage (docs/tasks.md) keeps its reservation.

Once a week the same runner sweeps every open issue without a model call. An issue gets
`triage/maybe-fixed` and a comment with the citation only on an explicit completed-fix
reference: a shipped changelog entry that names `#N` as fixed, an ADR that records the change
as done, or a merged PR whose closing reference names it. The completion assertion must apply
directly to that issue, such as `Fixes #N`, `Fixed issue #N`, `Shipped fix for #N` or
`#N is fixed`. A completed fix
to unrelated code that cites `#N` for context supplies no completion evidence for `#N`.
A bare mention, a "not done here" paragraph (ADR-0208 names #166 that way) or a partial fix is
not enough; the sweep records such citations in its log for owner review instead.
Completion must begin a sentence, clause or changelog item; a historical embedded claim such as
`the change that fixed #N` supplies only owner-review evidence. Wrapped prose remains one clause.
The token-free classifier uses an explicit, case-insensitive syntax, not natural-language
understanding. The complete clause is `Fixes [issue] #N`, `Resolves [issue] #N`,
`<completed> [issue] #N`, `<completed> [a|the] fix for [issue] #N`, or
`#N [is|was|has been] <completed>`, where square brackets denote optional words and
`<completed>` is `fixed`, `resolved`, `completed`, `implemented` or `shipped`.
It must end there, optionally with a period or semicolon, or introduce an explanation with
`:` followed by whitespace, as in `Fixed #N: correct grouping.`. Questions and arbitrary trailing prose, such as
`Fixed #N?` or `Fixed #N was an incorrect claim.`, go to private owner review with no public
writes. Before splitting clauses, the whole captured paragraph is the context authority:
the sweep reads its complete bytes from the pinned Manifest blob, bounded to 128 nonblank
lines and 16 KiB of UTF-8 text (including intervening newlines). A blank line, beginning of
file or end of file establishes a boundary. Both boundaries must be established within those
inclusive limits; an oversized paragraph or unavailable captured blob leaves private missing
evidence and cannot authorize a label or comment. The Task's general source excerpts keep their
ten surrounding lines and do not supply sweep publication authority.
A question mark anywhere in the complete paragraph refuses it:
this includes one after an abbreviation such as `e.g.`. Disavowal words
(`incorrect`, `inaccurate`, `false`, `mistaken`, `wrong`, `untrue`, `erroneous`,
`misleading`) and metalinguistic `claim`, `assertion` or `statement` wording, including plural
forms, also refuse it. This applies inside colon explanations and in following sentences;
`Fixed #N: correct grouping.` remains affirmative. Clauses are separated by
sentence punctuation followed by whitespace, semicolons followed by whitespace, or Markdown
list-item boundaries; other line wraps are folded into spaces.
Only the neutral `Status:` prefix is accepted before a completion clause, including bare,
bulleted and wrapped `Status: #N has been completed.` entries. Other colon prefixes, such as
`The report says: #N has been completed.`, and quoted assertions remain owner-review evidence.
Reverted, reversed or withdrawn fixes also supply only owner-review evidence, even when the
paragraph contains an earlier explicit completion claim.
Attribution is checked on that same paragraph before splitting, so a report introducing following
list items cannot turn their `Status:` text into independent authority. The conservative markers
are `report` (also `reports`, `reported`, `reporting`), `quote` (also `quotes`, `quoted`, `quoting`,
`quotation`), `according to`, `say`/`says`/`said`, `state`/`states`/`stated`, `wrote`, `written`,
`previously`, `historically`, `allegedly` and `reviewer notes:`; double quotation marks and
Markdown blockquote markers also refuse the paragraph. These are finite syntax checks, not
general interpretation of attribution. Semicolons, sentence breaks and bullet boundaries do not
remove these vetoes; a blank line starts a separate paragraph. Independent affirmative sentences
and ordinary changelog bullets without such context keep their existing meaning. An explanation
that merely mentions reviewer notes, as in
`- Status: #N has been completed: updated reviewer notes.`, remains affirmative.
The sweep's finite disavowal and attribution syntax does not establish a defect-free classifier.
The sweep preserves `needs-info`, `disputed` and
`held`, deduplicates its comments by issue and evidence identity, and never closes an issue. A
`triage/needs-info` issue with no reply for 30 days gets one reminder comment. Closing is the
owner's, as it was for #196, #357 and #436 on 2026-10-30, each with the evidence comment this
sweep would have written.

## 7. Guardrails

- The runner never closes an issue, never edits a body, never removes a label outside its
  namespaces or one of `class/decision`, `class/security`, `triage/held`, and never posts a
  second canonical comment for one issue.
- Every write is idempotent on its generation key (§6.5).
- Spend is reserved before admission against a daily cap (§6.7); a Task cannot start without
  a reservation.
- The triagers run with the Task sandbox's read-only Snapshot and no network beyond the
  Provider; the author has no shell.
- **Security hold.** An existing `class/security` label, a `triage/held` label, or `security`
  from either triager stops every public effect for that issue: no label, no comment, no
  needs-info. The runner writes the private hold record (`af/issue-triage-hold@1`, §6.3) in its
  journal and notifies the owner through the nightly's existing channel. The runner and the
  sweep skip held issues until the owner removes `triage/held` by hand. Only the owner creates
  the advisory and closes the public issue.

## 8. Rollout

1. **Labels and templates** (`pipeline/hand`): create the namespaced labels, migrate the two
   old ones by script, add `raw.yml`, loosen `bug_report.yml`, add the filing rule to
   `AGENTS.md`. One PR.
2. **Kind, packages and schema** (`size/M`, `default`): an af Task builds and tests, in a
   writable staging directory outside `.af/`, the `triage` kind package, the author and
   verifier Worker packages, their requirements text, `schemas/issue-triage-v1.json` and
   `scripts/backlog-check-triage.py` with tests (a Task Worker may not edit `.af/`, ADR-0133).
   The owner then installs the reviewed packages under `.af/task-packages/`, pins them in the
   catalog with their digests, and commits the authority. Acceptance includes one compiling
   example plan, `af task plan` on a real issue's sources file, before any runner code.
   The check's fixtures are the six issues verified by hand on 2026-10-30: #196, #357 and #436
   must come out `fixed_candidate`, #425, #393 and #284 `partial` with the remaining work as
   recorded in `hand-triage-2026-10-30.json`.
   **Shipped on 2026-10-30**, staged under
   [`fixtures/issue-triage/`](../../fixtures/issue-triage/README.md): the four packages
   `backlog/triage-kind`, `backlog/triage`, `backlog/triage-author` and
   `backlog/triage-verifier` under `task-packages/backlog/`, their shared catalog and contract
   fixtures, the install steps, and an example Task for #432 with its hand-built sources;
   `schemas/issue-triage-v1.json`, `schemas/issue-triage-merged-v1.json`,
   `schemas/issue-triage-hold-v1.json` (all three shown by `af schema show`),
   `scripts/backlog-check-triage.py` and `scripts/test-backlog-check-triage.py`. The Rust test
   `task_triage` installs the packages on a copy of the native catalog fixture, plans the
   example with zero Attempts within §6.1's budget, and feeds the report renderer's bytes
   to the check. The current repository workflow uses
   [pinned AFL triage](../../.af/afl/backlog/triage/triage.afl).
3. **Runner** (`size/M`, `default`): `scripts/backlog-triage.py`: sources assembly, the
   journal, the generation key, the lease and ledger, write-back, the sweep, and staged systemd units
   on `claw-3`. Dry-run mode prints the labels and comment and makes no GitHub mutations or
   owner notifications; private generation claims and spend reservations remain durable, and
   report Tasks still use Providers. The first week runs dry.
   **Implemented, not deployed:** the runner, private versioned journal, hermetic script tests
   and staged half-hour/weekly systemd units are in this tree. The
   [operator runbook](../issue-triage-runner.md) supplies installation, the required shared
   anchored nightly build lease wrapper, credentials, private notification, ambiguous-write
   recovery and the explicit write transition. The four packages were installed and pinned by
   the preceding owner hand commit. The evidence is hermetic; no live triage or backfill, cron
   deployment, held-issue release or plugin migration was performed.
4. **Backfill**: run the triager over the 54 open issues in dry-run, compare with the hand
   triage of 2026-10-30, adjust the rubric wording where the two disagree, then apply.
5. **Plugin**: when the plugin architecture (#316) lands, the `scripts/backlog-*.py` scripts
   become `af backlog triage` with no change to the documents, labels or comment format.

## 9. Resolved questions

1. `size/` after a Task starts: the implementer, or the owner on its behalf, posts
   `/triage size-wrong <why>` on the issue. The runner re-triages with that comment as
   evidence; the implementer never edits labels (decision 7).
2. The verifier's class and size: a second `Triage` block in the evaluation's text, parsed by
   `scripts/backlog-check-triage.py`; no typed kernel field (decision 8).
