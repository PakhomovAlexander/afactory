# Issue triage on claw-3

`scripts/backlog-triage.py` implements [the accepted triage design](design/issue-triage.md)
§6.2–§7. It defaults to dry-run. The units in
[`fixtures/issue-triage/service/`](../fixtures/issue-triage/service/) are staged installation
examples: this change installs nothing, runs no live triage or backfill, releases no held
issue and migrates no plugin. Hermetic tests establish coordinator behavior, not live GitHub,
Provider, Docker, systemd or claw-3 coverage.

## AFL triage workflows

[The pinned AFL V1 workflows](../.af/afl/backlog/) stage the author, independent
verifier, triage disposition and composed triage flow for offline validation. Run
the four strict simulation suites from the repository root with the checkout's AFL compiler.
All four select `afl.tools/1`. The triagers omit per-call choices, so their Snapshot
evidence and read-only mounts grant zero callable tools. The simulations exercise
report lineage and mount provenance. The subscription adapters refuse filesystem
contexts that would require native tools.

```sh
cargo build --locked --bin af
for program in .af/afl/backlog/*/*.afl; do
  target/debug/af lang check "$program" &&
    target/debug/af lang compile "$program" >/dev/null &&
    target/debug/af lang test "$program" || exit 1
done
```

The composed workflow reads the status of an already indexed reference issue through
`@ext/issue_sync_ref@1.fetch_status@1`. It derives the exact reference issue key
`AF-<issue number>` from the capture and looks up that key. The caller supplies the expected
tracker revision, hold flag and source artifacts from the same capture. An owner hold, missing
or closed issue, or revision mismatch stops dispatch before either model runs.
The capture also supplies the issue number and body digest, open neighbours, reachable
commits and merged pull requests. Both triagers read the same evidence and pinned rubric.
The workflow checks issue identity and claimed resolution references against the capture.
Matching, nonempty sets of valid open duplicate numbers yield the advisory verdict `duplicate`.

The composed AFL workflow uses `@af/report@1` to seal the author's draft against the
captured repository tree and sources. The kernel checks cited paths and lines against
the Manifest of that exact tree. It cancels before dispatching the verifier if a citation
is malformed, absent, points to a directory, symlink or binary file, or names a line
outside the file.

The independent verifier receives the sealed report and passed receipt as read-only
mounts. The standalone verifier validates these references against the admitted tree,
sources, and each other before mounting them. Acceptance binds the completed independent
evaluation to those exact mounts. The workflows return the sealed report reference, the
verification reference, and an `accepted` flag alongside the advisory disposition. A
rejected report cannot yield agreement or a duplicate disposition.

For live runs, the admitted workflow policy authorizes the report operations and the two
provider bindings. The bindings use different provider authorities and support read-only
filesystem contexts. The Snapshot must be captured for the run or explicitly delegated to it.

The composed program's lock binds the package descriptor, reference manifest and schemas.
The CLI tests compare those bytes with the canonical reference and check the declared schemas
against the connector catalog. The simulations use strict mocks and require zero remote mutations.

## Read-only open issue index

The Project backlog Collect and duplicate-verification steps can use a private observation
of one GitHub repository. Run the index from a reviewed checkout with a fine-grained token
scoped to the intended repository with Issues read permission. The token file must be a
private regular file owned by the operator or root. Use a new output path in a private
directory.

```sh
python3 -I scripts/backlog-open-issues.py \
  --repository OWNER/REPO \
  --github-token-file /path/to/read-only-token \
  --output /path/to/private/open-issues.json
```

The command makes only GET requests to GitHub's API, with one two-minute read budget for
two walks of at most 20 issue pages of 100 rows each and two repository identity reads.
It walks the listing by numeric repository ID and checks the repository name and ID before
and after. It compares row identities, order and state across the walks, including pull
requests and closed issues. It also compares revisions, titles, body excerpts and truncation
flags for the open issues retained in the output. Exit 0 writes one mode-0600 JSON file of up
to 4 MiB and leaves stdout and stderr empty. A failed,
conflicting or detectably incomplete read exits 1 without publishing a file. An existing output path is
preserved. Invalid command syntax exits 2.

The [versioned JSON schema](../schemas/backlog-open-issues-v1.json) defines the output.
`repository` keeps GitHub's canonical casing, `repository_id` is GitHub's stable numeric
repository ID, and `destination` spells the destination as `github:OWNER/REPO`. Issues are
sorted by repository-local number. Each row carries GitHub's stable issue ID, number,
`updated_at` revision, title and a body excerpt capped at 512 Unicode characters.
`body_truncated` records whether the excerpt omits text. GitHub text is untrusted evidence.
Identical titles can belong to distinct issues and the index makes no duplicate decisions.

The `observation` value `live-page-walk` marks agreement between two reads through the
terminal page. If an earlier issue closes and shifts another issue past the current offset,
the walks can disagree even when the number of pages stays the same. A disagreement refuses
the observation. GitHub can change during or after both walks, so the result gives neither a
point-in-time snapshot nor proof that a duplicate is absent. The daily Project Scenario uses
a private pin to give both Workers the same observation for verification against committed
source. See the
[manual receiver steps](project-backlog.md#use-a-private-provider-index-for-daily-duplicate-checks)
or [recurring enrollment setup](project-backlog.md#opt-in-to-recurring-github-issue-indexing).

Run the offline example from the repository root. The harness passes synthetic responses
through the ordinary command entrypoint and replaces the transport's socket and HTTP
connection. The harness exits 0 after printing both cases.

```sh
python3 -I scripts/test-backlog-open-issues.py --example
```

```text
two pages: exit 0
{"schema":"af.backlog-open-issues/1","observation":"live-page-walk","repository":"Example/Backlog","destination":"github:Example/Backlog","repository_id":42,"issues":[{"id":1001,"number":1,"updated_at":"2026-11-19T12:30:00Z","title":"Same title","body_excerpt":"First report.","body_truncated":false},{"id":1101,"number":101,"updated_at":"2026-11-19T12:30:00Z","title":"Same title","body_excerpt":"Separate report.","body_truncated":false}]}
incomplete second page: exit 1
backlog-open-issues: GitHub issue page incomplete or malformed
```

## Installation prerequisites

Use the reviewed control checkout at `/opt/af-perf/control`, Python 3.9 or newer, the pinned af
release, and the owner's already reviewed `backlog/triage` packages and report policy. The
[package README](../fixtures/issue-triage/README.md) describes their installation and catalog
check. Do not regenerate authority, widen a budget or add a remote check to make admission
pass. `codex-main` must resolve to the intended registered Codex login on claw-3 for both
triagers; use the installation's reviewed bindings, never a token in a Task file.

Provision a local Git repository at `/opt/af-triage/repo` whose `refs/heads/main` is refreshed
by the operator's trusted source-refresh process. The runner never fetches, pulls, checks out,
commits or pushes. It captures that commit with `af task plan --authority COMMIT`, verifies the
Task Snapshot's origin and the captured sources, and confirms the exact resulting plan. The
repository's working tree is not evidence. Excerpts refuse blobs larger than 2 MiB as missing
evidence before reading their contents; binary/nontext blobs, unsafe paths, out-of-range lines
and excerpt count/byte limits also leave recorded refusals. Each Task keeps the accepted 150,000 tokens,
1,200,000 ms and eight Attempts, including both admissions and retry reserves. Neither the
runner nor its tests change the triagers or the check's interpretation of needs-info.

Create `/var/lib/af-triage` as a real directory, mode 0700, owned by the service account
(`af-perf-exec` in the examples). It must have no symlink component. Keep its journal and its
`task-store/` together and private. Back them up together while both timers are stopped and
no runner holds the journal lock. The af Store is a child of the state root, never the root
itself; af's storage cleanup cannot own the coordinator journal. State is bounded at 32 MiB;
capacity exhaustion defers new work and needs operator inspection, not automatic deletion of
unresolved generations or reservations.

The runner needs a distinct GitHub principal from the owner, because label events must
distinguish owner overrides from runner writes. Provision a fine-grained token scoped to this
repository, with issues read/write and pull requests read, and no contents write or
administration permission. Store it in `/etc/af-triage/github-token`, readable only by the
service account or root (0600). The staged units use systemd `LoadCredential` to hand it
privately to the service without widening file permissions. The API's authenticated `/user` login must match `--principal`; a
mismatch refuses work, and the principal is rechecked immediately before each public
mutation. Token values never belong in argv, environment files, journals, comments
or logs. The runner uses the nightly's bounded API transport; it never invokes gh or a remote
helper, follows a redirect, or edits an issue body or state.

Use the nightly's existing owner Telegram channel and token file. The staged units use
`LoadCredential=triage-telegram:/etc/af-nightly/telegram-token` so the service manager hands
that same secret privately to the triage account; do not make the original file group- or
world-readable or provision another bot/channel. Both token arguments name private files
below systemd's `CREDENTIALS_DIRECTORY`, never token values. Put only these non-secret settings in
`/etc/af-triage/runner.env`:

```text
AF_TRIAGE_PRINCIPAL=<dedicated-runner-login>
AF_TRIAGE_TIMEZONE=Europe/Moscow
AF_TRIAGE_CHAT_ID=<existing-nightly-owner-destination>
```

Confirm the installed claw-3 timezone and use its IANA name; the example freezes Europe/Moscow.
The journal refuses a different timezone, repository, owner or runner principal on reuse. A security hold
stores the existing `af/issue-triage-hold@1` privately, sends only an issue number and a request
to inspect that journal through the existing nightly notifier, and makes no public label,
comment or needs-info effect. Failed notification retains the hold and is retried privately
on discovery. Dry-run sends no notification. A model hold requires an owner `triage/held`
removal event later than the private hold record to release it; removing some other label does not release it. Existing security
labels still block release. This runbook authorizes no release of #271, #298 or #390.

## One shared lease before enabling timers

Install and verify ADR-0240's root-owned `/etc/af-perf-machine-lock.json` inode anchor as in the
[executor guide](performance-local-executor.md). All services must see the same system
`/tmp/af-perf-machine.lock` inode and sibling `.fence`, with `PrivateTmp=no` and no private
mount namespace. Exclude both from age-based temporary cleanup. Never replace or unlink the
lock. Busy, absent-anchor, changed-inode or fenced ownership defers before Task planning.

The existing `scripts/nightly/build.py` takes no machine lock. Before enabling either triage
timer, install the staged `nightly-lease.conf` as the build service's drop-in. Its fixed
`backlog-triage.py nightly-build --config /etc/af-nightly/nightly.toml` entrypoint calls the
existing nightly builder in process with its existing configuration, plan, outputs and
handoff. It adds the same anchored nonblocking lease and durable fence; its host adapter tracks
only containers it reserved by the builder's fixed names, refuses existing names, and confirms
owned container/process cleanup before clearing the fence. It also requires the unified
`af-nightly-build.service` cgroup (including descendants) to contain only the wrapper itself,
so native mirror/export helpers cannot outlive exclusion. Missing or uncertain cgroup evidence
keeps the fence; the staged wrapper is a systemd entrypoint, not a standalone build command. It is not an arbitrary command
wrapper. No existing nightly or performance file is changed by this rollout.

Have the operator inspect the effective unit definitions and inode on claw-3, and prove both
directions of contention with the timers stopped: a held nightly lease defers triage, and a
held triage lease defers the build. A deferred nightly build does not start measurement; the
operator starts the build service again after the holder finishes. The measurement executor
already uses the same anchored lease. Installing timers without the nightly drop-in leaves a
race and is not a supported installation. No claim is made that this wiring has been deployed
or proved on claw-3 by the hermetic tests.

## First week: half-hour dry-run

After reviewing the above prerequisites, install the staged `af-backlog-triage.service` and
`.timer`, `af-backlog-sweep.service` and `.timer`. The units run under the same account as the
registered Providers, with a private umask and control-group cleanup. Do not enable a second
copy from cron. systemd does not overlap a running oneshot with its next tick; the shared
nonblocking lease and private journal lock also reject overlap across invocations.

The services require `ConditionHost=claw-3`. The triage timer runs at minute 00 and 30 of every hour. The sweep runs Sunday at 12:15 UTC.
Both defaults are dry-run. For seven full days, keep `--apply` absent, capture stdout in private
service logs, and review the exact proposed label set and canonical comment. Dry-run still
runs bounded report Tasks and reserves their spend; “dry” means zero GitHub mutations and no
owner notification, not zero model calls. Do not share dry-run logs as public reports: issue
text and proposed classifications remain unreviewed evidence.

A tick admits at most four distinct issues and has a 90-minute wall, including API discovery
and publication. Every generation is claimed before planning. Every Task reserves its entire
150k allowance durably before planning/admission. The 2M daily cap counts settled usage for the
configured local day, all outstanding reservations (including earlier days), and the new
reservation. A settlement spanning midnight is conservatively counted on both its reservation
day and its settlement day, so late accounting cannot open an uncharged slot after midnight. Only terminal `af task show --json` cumulative usage settles spend. Unknown usage,
a lost admission or unavailable receipts keeps the reservation and produces no public result.
No new Task is started to recover an uncertain launch. Checked report, evaluation, source and
receipt identities must agree before the existing check can merge them.

The weekly sweep calls no Task or Provider. Only an explicit completed-fix citation on captured
main or a merged, reachable closing PR can propose `triage/maybe-fixed`; bare, negated,
partial, future, reverted or withdrawn fix claims go into `owner_review` in the private journal.
The sweep preserves
needs-info, disputed and held states and never closes an issue. It also defers issues with
uncertain Tasks, unresolved publication intents or conflicting owner labels, including reminders;
a durable dry-run proposal remains unresolved after enabling `--apply`, until publication or
explicit supersession. A temporary private hold keeps the proposal unresolved after release.
On recovery, the ordinary tick keeps the original proposal fenced until a fresh checked
replacement successfully publishes; the durable handoff records that publication and marks
the superseded proposal stale atomically. Completed or explicitly aborted label/comment effects
do not block that replacement. An unresolved write intent still requires reconciliation and
blocks both replacement publication and auxiliary writes.
A token-free sweep cannot bypass a publication hold. A needs-info generation gets
one reminder after 30 days without a reply, deduplicated by the recorded request time.
An existing request can use the trusted owner/runner label-event time; absent a known request
time, the sweep never guesses its age.

## Recovery and publication

Stop both timers before inspecting or recovering state. Read `journal.json` as
`af.issue-triage-runner/3`, checked against
[`schemas/issue-triage-runner-v3.json`](../schemas/issue-triage-runner-v3.json)
(`urn:af:schema:issue-triage-runner:3`). Versions 1 and 2 and malformed shapes fail closed without
rewriting; do not migrate or silently reset them. Preserve the original
state for inspection. In particular, deleting the journal loses comment authority and the spend ledger.
The runner refuses an unjournaled existing canonical comment rather than making a second one.

The updated-issue high-water cursor advances in the same atomic fsynced journal write as event
enqueueing. The GitHub adapter queries one second before that cursor because REST `since` is
strict; this recovers later-visible issues updated in the cursor second. The initial scan omits
`since`. Replayed events are deduplicated by their durable identities. Body hashes, `/triage`
and size-wrong comment ids, needs-info reply ids, owner
namespace label events and manual pending events are consumed once. A stale bundle or changed
main queues a new generation; the old generation cannot publish. Consumers use
`consume_comment` in the runner: only the journal-named comment, by the configured principal,
with the exact schema/issue/generation and current published generation has authority.

Label and comment intents/completions are separate checkpoints. A known precondition refusal
before any mutation records an aborted phase without claiming completion. A partial label write,
an ambiguous API response or a freshness refusal after labels were written retains the unresolved
intent and blocks replacement publication and auxiliary writes. A refusal on a later attempt cannot
abort an earlier unresolved intent. Ordinary tick recovery completes a retained label intent only
when it observes the intended runner-owned labels and hint removals, even if changed inputs prevent
that generation from publishing. Unrelated label changes still invalidate its freshness but do not
hide completed runner effects. This reconciliation precedes checked replacement publication,
retirement and sweep. Partial or unknown label results remain fenced. Fresh label recovery applies
only remaining authorized differences. Unrelated and unknown labels are preserved; only enumerated
runner values and pending/bug/enhancement hints may change.
`class/decision`, `class/security` and `triage/held` are never removed. Owner namespace label
provenance is retained in `owner_override` and effective JSON/labels; two owner values in one
namespace suspend that event until a resolving owner event arrives. Missing or incoherent label
provenance also suspends before Task admission; the runner never assumes an unattributed
namespace label was its own. The private `suspension` reason identifies that refusal.
Owner overrides do not establish agreement: differing author/verifier class or size still
produces `triage/disputed`, while preserving the owner's effective values in the record and labels.

An ambiguous comment create is reconciled by principal, recorded comment id and exact generation
marker/content. A found comment is adopted once. If no result can be observed, the create stays
suspended: the runner never blindly repeats it. The operator must establish its outcome before
resolving that intent; do not delete the intent to force progress. A later generation edits the
same journal-named comment. The canonical footer is exactly
`triage: af/issue-triage-merged@1 generation=<key> task=<id>`. Auxiliary sweep/reminder comments
use separate evidence checkpoints and retain their exact intended bodies for reconciliation
even if the next sweep no longer proposes that evidence; they never impersonate a merged triage record.
An exact existing auxiliary comment by the configured principal is adopted with its body and
`done` checkpoint saved together, even when that evidence has no prior local checkpoint. Adoption
performs no API writes and remains idempotent after journal reload.

Before any sweep label mutation, the journal fsyncs a `label-intent`, its exact desired labels in
`aux_labels`, and the intended body under the evidence identity, before clearing canonical
authority. A definite adapter refusal before any DELETE/POST records `aborted`, retaining the
desired labels and body, and restores the prior canonical generation pointer in the same fsynced
write. It claims no completed label effect; a later eligible sweep can create a fresh intent.
This includes a main-change refusal in the second guard and the first API prewrite guard.
The `aborted` auxiliary phase belongs to journal v3; the retained v2 schema rejects it.
Partial DELETE/POST results and unknown responses retain that intent and block both
canonical publication and auxiliary writes, including other evidence and reminders. A successful
response also requires observation: only the exact recorded label set advances to `labels-done`.
Reconciliation completes that label effect without creating a comment or issuing another label
write. If the evidence is still eligible, the sweep can then persist `comment-intent` and send its
comment. A matching comment or unrelated label change cannot resolve a pending label intent.
If the intended labels cannot be observed, inspect the API outcome and retain the fence; do not
replace its desired state with a new effect. The generation policy identity stays `triage-runner/1`.

A Task with known terminal failed usage leaves pending on its first two failed generations;
the third asks the owner to inspect failed Task receipts under needs-info, without inventing a
classification. Unknown usage, uncertain admission, identity/integrity mismatches and failed
input reads do not authorize that public fallback. A security classification is held privately
even when verifier output is missing, the report check failed or native billing is unknown.
Use `af task show TASK --json --repo /opt/af-triage/repo --state /var/lib/af-triage/task-store`
to inspect the exact Task. Do not rerun an admitted Task to repair the runner's journal.

After interruption, the shared fence is operator evidence. Inspect all owned processes,
containers, mounts and Task receipts before settling it while holding the anchored lock, as
the executor guide describes. Never use a process-name kill or clear temporary directories.
A surviving or unconfirmed process/container keeps the fence and blocks subsequent work.

## Explicit transition to writes

After the seven-day review, the owner chooses when to enable writes. Stop both timers and wait
for the service cgroups to be empty; review holds, unknown reservations, failure counts,
conflicts, stale generations and every ambiguous intent first. Verify the existing nightly
channel and the separate issues token's scope. Keep the same state root and principals.

Replace each triage/sweep service's `ExecStart` in an operator-controlled systemd drop-in with
the reviewed original invocation plus `--apply`, then inspect the effective unit and restart
the timers. No date or environment variable turns writes on automatically. Dry-run generations
are rechecked before publication; changed inputs require new generations. To return to dry-run,
remove `--apply` and reload the units after draining the current run. This is a later operator
action; no such transition, live coverage or backfill is part of this change.

## Local evidence

Run `python3 -I scripts/test-backlog-triage.py` and
`python3 -I scripts/test-backlog-check-triage.py`; the runner test also works with
`/usr/bin/python3` 3.9.6. Fakes cover input bounds, malicious paths, event deduplication, claim
and reservation ordering, token caps and unknown spend, holds, dry-run, freshness, ambiguous
label/create/edit recovery (including input changes after a label write returns but before its
completion checkpoint, partial/unknown sweep DELETE/POST results, and exact observed label
reconciliation before comment intent), definite auxiliary prewrite aborts with preserved canonical
authority and fresh-intent recovery, existing-comment adoption with journal round-trip and zero
API writes, owner conflicts, sweep evidence and
reminder deduplication. Captured-source sweep tests also prove zero writes for completion
questions (including abbreviated explanations), disavowed colon claims and following sentences
(including the exact `wrong` and `untrue` examples from #602), and attributed list/status
assertions, including reviewer-notes attribution with an affirmative colon-explanation control,
and one label/comment followed by
zero replay writes for bare, bulleted and wrapped `Status:` completion entries. The
[sweep syntax](design/issue-triage.md#6-the-triage-pipeline) accepts only complete explicit
completion clauses or colon explanations after a whole-paragraph context veto, with conservative
private owner-review fallback. Attribution remains attached across sentence, semicolon and list
boundaries; the finite refusal vocabulary is documented with that syntax.
For #604, the sweep expands the citation from the pinned Manifest blob to both original
paragraph boundaries, with inclusive limits of 128 nonblank lines and 16 KiB of UTF-8 text
including newlines. Missing boundaries within those limits or unreadable captured bytes retain
private missing evidence and authorize no public effects. Task source assembly retains its
ten-line citation context. Captured-source replay tests cover question/attribution context more
than ten lines before and after a completion, both bound edges, overflows on either side,
multibyte text, blank-line separation and unavailable captured bytes. They change the live file
to affirmative prose to prove that only the pinned blob supplies authority.

The reviewer-notes attribution gap
[#603](https://github.com/PakhomovAlexander/afactory/issues/603) is repaired by the
`reviewer notes:` paragraph-attribution veto, with replay coverage and a positive
colon-explanation control. This is no claim that the complete sweep has no known defects.
Scenario/deployment #583 remains separate and unauthorized.

A fake nightly host covers the staged shared-lease adapter without running
Docker or systemd. Existing Rust `task_triage` tests cover installed package planning and real
report-renderer bytes. These
are distinct from an unperformed live deployment and first-week observation.

The [repair execution records](issue-triage-evidence/closeout.json) retain commands, observed
counts, exit codes, logs and source hashes for the cursor, reverted-fix and complete-clause
repairs, the paragraph-context repair for #591 and the bounded captured-paragraph repair for
#604. The pre-#604 closeout is retained byte-for-byte as `paragraph-prior-closeout.json`
(earlier history remains in `context-prior-closeout.json`); fresh `paragraph-*` records bind
commands and log hashes to the current source
manifest. Failed tool
startup is recorded as unavailable validation, never as a passing test or deployment evidence.
The closeout distinguishes the supplied six-test pinned operator run on the triage-3u Snapshot
from fresh attempts on this repair. Its unchanged-input comparison identifies the Rust, schema,
catalog and checker bytes that the historical run covers. The kernel TaskCheckReceipt supplies
the local-gate result; worker startup failures are historical records, not a final gate verdict.
