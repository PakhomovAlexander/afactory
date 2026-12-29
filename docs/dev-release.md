# Repository release automation

`./dev release` is developer tooling, separate from the installed `af` product. It invokes no
models or AF implementation Tasks. `make release` uses the same implementation. It prepares a
release of exact fetched main, regardless of dirty files in the invoking checkout.

## Setup and authorization

Install Git, Python 3, the pinned Rust toolchain (Cargo and rustc), and minisign. Authenticate
`gh` as an approved repository writer. GitHub access needs normal Contents and Pull requests write,
plus read access to repository secret **names** for observable configuration preflight. No secret
values are read. Configure `MINISIGN_SECRET_KEY` and the scoped `RELEASE_PIN_TOKEN` on the protected
runner as described in [contributing](../CONTRIBUTING.md). Only the signing secret is a publication prerequisite. Missing pin credentials are reported
independently as `CREDENTIAL_MISSING`; the RC can still become ready. Preflight
cannot establish whether a key is usable.
Before planning, cutting or resuming, a local capability probe requires `gh pr checks` to support
`--required --json name,bucket,link`. The help probe has a ten-second limit within the invocation
deadline and makes no GitHub request. Unsupported clients (including GitHub CLI 2.46.0) refuse
with `gh_capability` and an upgrade instruction before authorization or release effects. Upgrade
`gh` and retry the same command; exact-head CI and additional required checks remain mandatory.
Read-only status remains available with an unsupported client.
Fast release PRs use the unlabeled default so PR creation only triggers the opened CI event.
The controller can resume a fast PR that already has `release:fast`. Full release PRs use
`release:full`, which must already exist. Required checks and branch protection apply.

Use an owned mode-0700 state directory outside any source checkout. The default is
`$XDG_STATE_HOME/afactory-release/OWNER--REPO` (falling back to `~/.local/state`). Share that directory
between concurrent callers on one machine. A run retains its reservation and never automatically
selects another version when resumed. Use `rc --new` (`make release NEW=1`) after the existing release is ready, or to
replace a conclusively failed local prepublication run on corrected fetched source. `plan --new`
creates a nonpublishing plan; a new explicit `rc` supplies its own authorization. Recovery refuses
active/waiting runs, branch intent or later receipts, publication evidence and ambiguous state.
A completed local validation receipt must contain every captured policy command in order,
with exact argv and successful output digests; empty, partial or inconsistent receipts refuse cleanup.
The shared command renderer retains the run-owned `AF_GATE_TARGET_DIR=<candidate>/target`
wrapper for a captured policy that declares `scripts/verify.sh`. Recovery compares that exact
rendered argv without changing the captured receipt or policy. The ordinary new-RC policy
contains only the metadata commands described below.
The complete original receipt is durably archived under its version and exact byte digest before
registered owned candidate cleanup or new planning. Same-version failures cannot overwrite
archives; interrupted archival can resume explicitly. At sixteen archives a distinct receipt is
refused: preserve the evidence and choose another state directory. No history is silently pruned.
There is no background daemon.

```sh
./dev release plan --repo PakhomovAlexander/afactory --format json
./dev release rc --repo PakhomovAlexander/afactory
./dev release status --repo PakhomovAlexander/afactory --format markdown
./dev release status --repo PakhomovAlexander/afactory --watch
./dev release resume --repo PakhomovAlexander/afactory
```

## Cutting RCs and promoting to stable

From published stable `X.Y.Z` on fetched main, `make release` starts the next patch line at
`X.Y.(Z+1)-rc.1` when unused. An explicit `VERSION=X.(Y+1).0-rc.N` can start the next
minor line on the same major. For example, from published `0.15.4` with its pin merged:

```sh
make release VERSION=0.16.0-rc.1
```

When main carries an RC, subsequent RCs stay on that line.
Tags and GitHub release records, including drafts, reserve their versions. The controller chooses
an RC number above the workspace RC and all reserved RCs on the selected line. An existing release
branch or PR for the selected version requires reconciliation before a new run can use it.

For example, from published `0.15.1` with its pin merged, run the following commands in order.
After each command reaches readiness, review and merge its separate pin PR before continuing.

```sh
make release                         # 0.15.2-rc.1
make release NEW=1                   # 0.15.2-rc.2
make release NEW=1 VERSION=0.15.2    # stable promotion of 0.15.2-rc.2
```

`VERSION=X.Y.Z` requires the matching RC on fetched main. Its published prerelease tag must
name matching release source in main's history, no higher RC on that line can be reserved, and the
plain version must be unused. The RC must be the newest non-yanked changelog entry and its reviewed
pin must include every target digest. Stable promotion builds, validates and signs its own version
from exact fetched main and opens its own pin PR. An implicit cut selects only an RC.
`NEW=1` archives the earlier run before reserving another version. To continue an authorized stable
run, repeat its exact `VERSION` without `NEW=1` or use `./dev release resume --repo OWNER/REPO`.

## Source acquisition and prerequisites

The controller entry point is `./dev release rc --repo OWNER/REPO`. Fresh or incomplete
initialization automatically tries the invoking checkout as a local object cache when its actual
origin is the selected GitHub repository (canonical HTTPS or `git@github.com:` spelling). Dirty
files and local tags contribute no release authority. An isolated temporary bundle transfers only
objects reachable from cache HEAD into `refs/cache/caller-head`; no caller configuration, hooks,
source refs or alternate-object dependency is copied. Linked worktrees are supported. Foreign,
unavailable, unowned, writable-by-others, symlinked or unsupported caches are skipped. Caller Git
configuration is read only as data, without includes; caller hooks and upload-pack commands never run.

Stderr announces cache acquisition and authoritative main/tag fetch start and completion. The
matching remote fetch must succeed, regardless of cache availability; only its main and tags select
source and Git version inventory. Initial acquisition can retry that read-only fetch once, within
the invocation deadline. No publication effect gains a retry from this optimization. Existing plans
retain their authority and are never reseeded. No measured timing improvement is claimed.

Before saving a new plan or preparing a candidate, the exact fetched source's
`af-pin.py --check-next VERSION` checks the prospective history (planned release followed by source
history). The normal current-or-previous non-yanked release rule and complete digests for the
pinned version apply.
An old/missing pin fails with `pin_prerequisite` before expensive validation or new-run authorization
is retained. Prepare and merge a separate reviewed published-release pin PR, then explicitly
replan. Already-pinned manual and `--pr` preparation verifies the signed version, complete digest
mapping and, for new releases, the original retained checksum evidence. Valid comments and
whitespace are preserved.
Signed refresh recognizes indented and quoted TOML table headers, skips table-like text in values,
and validates the complete result, exact signed pin, non-pin values and non-pin bytes before atomic
replacement. Unsafe or unsupported lock syntax refuses before writing. The pin-only guard uses
the same semantic and byte validator, refusing unsupported `[af]` fields in both the base and
updated lock. Reusing a published pin branch requires the exact freshly generated
pin bytes and original checksum evidence.

Before a plan exists, status/watch observes the existing repository lease without creating state:
`initializing` means a controller is acquiring source or checking prerequisites; `missing_run` means
there is no retained run and no active initialization. Neither invents a source or plan identity.
An interrupted acquisition cleans temporary bundle data; a later initialization removes scratch
left by a killed process under the same lease. If initialization stops before saving a plan, retry
`plan` or `rc`; there is no authorization or plan for `resume` yet. Initialization, including `plan`,
uses the same bounded invocation deadline.

`rc` is explicit bounded authorization to prepare/push one release branch, create its normal PR,
wait for required checks, normally squash-merge that exact head and observe the existing protected
release workflow. `rc` and `resume` drive the same authorized run through checks, merge and signed publication in
one foreground invocation. They reconcile at most once every 30 seconds while waiting, with a
six-hour default time limit including subprocess commands. `--timeout SECONDS` accepts 1–86400;
`--poll-interval SECONDS` accepts 1–300. There is no busy loop. The repository lease remains held
while driving, so concurrent callers cannot dispatch another effect. `--step` explicitly performs
one reconciliation and may return a waiting status; it is intended for diagnostics and tests.

Timeout exits 124; Ctrl-C or SIGTERM exits 130. Both retain a waiting receipt with a next action,
exact authorization and release identity, rather than marking a normal wait failed. Resume after
an interruption or time limit with `./dev release resume`; successful exact validation receipts
are reused. A timeout during an effect can leave its result ambiguous: resume reconciles remote
state before retrying. Real failed checks, conflicts or prerequisites exit 1 and retain failure
details. Failed release build/check/resolve/publication jobs stop the driver even if no tag or
release exists; a completed workflow without a successful publication join also fails. An explicit
operator workflow rerun can recover without changing release identity. Pin-only job failure stays
independent of publication readiness.

`plan` and `status` publish nothing. Read-only watch refreshes retained local receipts and never
drives work.
JSON includes the immutable plan and receipts; Markdown shows stages, elapsed seconds, next actions
and URLs. `--source SHA` optionally asserts the exact fetched main. `--profile full` selects full hosted CI validation (fast is the default).
`--version X.Y.Z-rc.N` asserts an exact unused RC on the selected line, and
`--version X.Y.Z` requests the explicit stable promotion. Both `plan` and `rc` take these selectors.
An existing run retains its source and version.

The optional `--remote /absolute/path/to/local.git` supports disposable local Git transports;
GitHub identity still requires explicit `--repo`. Production defaults to matching credential-free
GitHub HTTPS. State excludes credentials and raw transport diagnostics.

## Source and compatibility

The controller and [DevRec release policy records](../.config/devrec/README.md) must match
fetched source. Required
feature paths and tokens enforce current Ant/Scenario inclusion before materialization. The policy
states reviewed compatibility and exact validation commands. The plan requires a compatibility
statement and checks the current Ant, Scenario, cluster, report collection and Task capabilities.
Task templates and template pins retain captured local Worker authority across restarts.
Required schemas are parsed and their `properties.schema.const` must equal the
required contract identity; retaining that identity elsewhere in the JSON does not satisfy
preflight. Additional source tokens cover captured authority fields and native authority restoration.
Preflight batches small required-feature blobs from the exact fetched commit in the release
mirror. The plan receipt hashes the same normalized text that passed feature admission.
Finish/discard older runs and state before upgrade. There is no
migration or old-state replay promise. Authority lock refresh and pin adoption remain explicit.

`scripts/release-contract.json` binds the approved source, version and combined
schema/telemetry-fixture digest. Preparation computes the digest from the combined
checkout, checks the reviewed DevRec selection and writes the binding. The adoption
retains the exact main contract for `0.15.3-rc.9`. The next preparation writes the
version 2 binding for its new release. The release resolver checks the bound digest
against the release source before tagging and
on a retry. The exact prepared harness check also recomputes the bound digest.
Preparation re-pins the staged harness policy and inventory
after the version bump and includes both files in the sealed release candidate.
Source and prepared harness checks are executable receipts.
Preparation permits changes to the workspace manifest and lock, changelog and its notes,
release contract, and the three harness binding and projection files. Both harness checks
verify the committed delta from the bound source for prepared and integrated releases.
In Git checkouts they also check the index and working tree separately. A sealed release
uses the caller's trusted Git object store to verify the same committed delta.
For checks on a release export without Git metadata, see
[sealed release evidence](../fixtures/performance/kernel-measure/README.md#re-pinning).
Required schema declarations must have exactly the policy's one expected native `af/...@N` or
performance `af.perf-.../N` identity in `properties.schema.const`; retaining that identity only
in descriptive text does not admit a foreign declaration.

Both profiles run only cheap release metadata checks locally: prospective AF-pin/version checks,
source and prepared release-contract and harness-digest checks, plus metadata-only
`cargo update --workspace --offline --quiet` during preparation. The prepared validation receipt
contains exactly `python3 -I scripts/release-contract.py` followed by
`python3 -I scripts/performance/cli.py harness-digest --check`. Profile selection never rewrites
these commands. The metadata checks use the pinned DevRec host CLI, which Cargo
provisions from the checkout and dependency cache. Product Rust compilation and
regression suites run in hosted validation. Cargo-nextest and Node/npx are not RC prerequisites.
Broad validation runs in mandatory exact-source Linux/macOS hosted CI and the protected release
workflow; `--profile fast/full` selects that captured hosted coverage. Required checks, active
required-status main protection, archive smoke, signatures and separate pin adoption remain mandatory. The repository's
native local development fast gate is unchanged. This boundary makes no measured speedup claim.

Development Make checks project the combined DevRec measure records and verify the carried
release binding. The sealed Task gate selects the development projection explicitly.
Prepared and integrated release checks require the exact staged policy and inventory.

The hosted `nobuild` lint step runs `python3 -I scripts/af-pin.py --check --no-build`.
It takes the reviewed PR base commit from `AF_PIN_TARGET_BASE` and runs the
pin-check code from that commit. The check verifies that the captured DevRec
baseline and fragments match the base. It checks the unchanged pin against the reviewed
base and requires identical release verification key and checksum evidence for signed pins.
Changes to the pin version, pin-check code, vendored DevRec CLI or DevRec inputs require
ordinary validation. The cold check runs offline without a compiler or a signature verifier.
Use `python3 -I scripts/release_policy.py --matrix` to inspect the next release's targets
and `python3 -I scripts/af-pin.py --check` to verify the current pin. Ordinary validation
uses installed Minisign to authenticate all digest values for new pins, even without a PR base.

Each release target is selected by its own DevRec record. Matrix admission checks that the
runner label and build mode can execute the selected target. Apple Silicon macOS uses
`macos-latest` and `none`. On `ubuntu-24.04`, x86-64 Linux uses `zig` and supported foreign Linux
targets use `zig-qemu`. The packaging step uses the same policy to select the target's emulator
for version checks, smoke tests, completions and man pages.

Preparation updates the workspace manifest, workspace lock, changelog, and exact contract
binding. It records the selected archive targets in the new version's changelog section.
The release resolver checks that inventory against the reviewed source. After publication, the pin
refresh verifies the signed checksums against that version's inventory and retains the original
`SHA256SUMS` and `SHA256SUMS.minisig` in `.af/release-checksums/vVERSION/`. The refresh commits
those files and the lock together in the pin PR. A manual retry can reuse identical evidence
left before lock replacement. The harness
projection is generated in the candidate build directory. Only
declared metadata paths can change.
The candidate stays isolated; dirty caller files are not copied. Validation
reuse requires the same candidate, commands, Python/platform and Rust/Cargo identity. Platform gates,
archive onboard/plan smoke and signature verification remain owned by `release.yml`.

## Recovery and readiness

State records effect intents and observations atomically before/after effects. A failed network
reply can mean an effect succeeded. `resume` first reconciles existing branch, all-state PR, merge,
tag and release inventory; it does not promise exactly-once transport. Never delete a run merely
because its last command failed. Interrupted unsealed preparation can be reconstructed from pinned
source in the owned registered worktree. Foreign state is refused. Publication reruns retain matching
assets and verify an existing signature instead of overwriting assets.

For both RC cuts and stable promotions, the push creates the release branch only while its
remote ref is absent. The controller records intent before starting Git and directs Git's
machine-readable result to private state. It requires Git to report a new branch. An exit
zero with an up-to-date result does not establish ownership. After an interrupted or timed-out
push, `resume` requires the creation result bound to this run, remote, ref and sealed candidate,
plus a matching remote head. Once verified, that result becomes part of the branch receipt.
If the ref exists and creation cannot be established, the controller reports `branch_collision`
and stops before creating or merging a PR. Preserve the run for investigation.

Release inventory requires two matching complete traversals, each bounded to ten pages of
100 records. Ordered records (including drafts and assets) and pagination links must match;
a detected change fails closed. Requests use locally constructed page endpoints, never Link
header destinations. The [GitHub pagination contract](https://docs.github.com/en/rest/using-the-rest-api/using-pagination-in-the-rest-api)
provides next/previous/first/last relations, with only a subset present on some pages.
The observer validates every supplied relation and remembers the advertised last page across
responses, including when the terminal page omits last. Changing last values, malformed or
duplicate relations, next beyond the advertised end, and premature termination are refused.
A full terminal page requires consistent last-page evidence equal to its page number;
a previous-page link alone cannot prove completeness. A partial terminal page needs no last
relation unless an earlier page advertised a different end. Later terminal pages also require
a valid previous-page link. Exactly 100 releases without Link metadata therefore refuse,
although a consistent last=1 permits a full first terminal page. An empty numbered probe cannot
prove an earlier response complete. Investigate missing pagination metadata and retry.
Two matching traversals are observations, not an atomic GitHub snapshot: changes between reads
that leave identical observations cannot be detected.

Main moving before merge produces `stale_main`: the approved source stays fixed. Review the new
source and use a separate plan/state directory after investigating any already-published branch/PR;
there is no automatic rebase. A merged release must have the candidate's exact tree and approved
first parent. The tag resolver also checks the approved first parent and metadata-only diff before
creating a tag, so a main advance racing merge cannot silently publish different source. Failed checks retain their failure details; repair the cause under normal policy before
resuming. A different branch head, tag, PR base, signed source or archive digest requires operator
reconciliation, never force-push or clobber.

A non-draft release is ready only after every signed platform digest, signed source/version
provenance and exact-source protected publication job verify. Missing/draft assets mean waiting or
failure, not success. The publication job joins all platform check/build jobs. Its pin job can fail
without erasing a ready-to-test RC. JSON reports `published` separately from `pin`; no local install,
pin merge or silent adoption occurs. Review the normal pin-only PR independently.

The JSON receipt is bounded to 256 KiB. Each run retains one mirror, one metadata candidate
and one downloaded release asset set. Once the release and pin have been independently
reviewed, archive the receipt and remove the completed owned run directory to reclaim its retained
data. Do not remove a directory while a controller holds its lease.

## Hermetic development checks

```sh
python3 -I scripts/test-dev-release.py
python3 -I scripts/test-release-contract.py
python3 -I scripts/test-release-resolve.py
python3 -I scripts/test-release-manifest.py
```

Tests use disposable local Git remotes and a fake GitHub transport; they never mutate live GitHub,
read secrets, run paid models or install a release. They run in the normal fast gate's always-on
release checks. The architecture decision is
[ADR-2026-11-12-own-release-cuts-in-a-repository-dev-cli](adr/2026-11-12-own-release-cuts-in-a-repository-dev-cli.md).

The operator's DevRec release rehearsal adopts the current published pin in a disposable
checkout before planning the next release. For historical RCs, it uses AF's published digest
inventory. For later releases, the fixture must carry the signed checksums for the recorded
target inventory. The targeted prerequisite regression runs offline with
`python3 -I scripts/devrec-harness-acceptance.py -k release_pin`.

## Exact PR validation and expected base prerequisite

The source-bound DevRec policy declares CI independently of branch-required statuses.
The controller fingerprints the reviewed workflow inputs and rendered catalog from the
checkout and compares them with fetched source. The release workflow uses the reviewed
target records for its build matrix and publication archive inventory.
The controller waits for the latest exact-head `pull_request` CI run associated with this PR and
approved main base. It downloads the newest verified `validation-plan-RUN_ID-ATTEMPT` artifact
through the current attempt of that run, verifies the advertised archive SHA256, and validates
the plan through the existing resolver and source-bound catalog. The
retained event plan must name this release version, context, authorized profile and exact classes;
current PR labels cannot establish what an earlier run executed. An opened fast run while a full
label event has yet to arrive remains waiting, as does a run awaiting its plan. A cancelled or
skipped run can be passed over when it has no plan in any attempt and another exact run supplies
the authorized evidence. A cancelled or skipped rerun with a retained plan for the authorized
profile blocks merge, as does a failure of required validation for that profile.
[Release recovery decision](adr/2026-11-27-recover-release-ci-duplicates-and-inventory-reads.md).

REST run and job `head_sha` identify the branch candidate. The retained plan's `sha` identifies the
tested PR merge commit: its ordered parents must be approved main and candidate, and its tree must
be the candidate tree. The workflow ID and canonical path must both match; bare and ref-qualified
run paths are supported. Empty PR associations cannot authorize an open release check.

The complete release PR roster includes resolve, Linux base, every selected class on Linux,
container probes, both telemetry smokes, lint and the Linux check aggregate. The
existing catalog and aggregate contract determine exact hosted success/skip outcomes. Fast telemetry
smokes must be skipped as declared exemptions; they are never measured passes. Full telemetry and
all selected class legs must succeed. Missing, duplicate, unexpected or foreign-attempt jobs fail
closed. Paginated collections must agree with their advertised total count and have unique IDs;
partial pages cannot establish completion. Additional formally required statuses must also pass.
For failed-jobs reruns, the controller takes each job's latest execution between the plan's
attempt and the current attempt of the same run. A newer execution supersedes an earlier pass.
Before accepting evidence, the controller re-observes the complete matching run collection and
waits if the selected run or attempt is no longer latest under these rules. This client observation
is not atomic with merging; server-side required status checks (with no non-owner bypass) and
`--match-head-commit` protect the candidate head, while pre-merge `unchanged_main`, post-merge tree
and exact first-parent checks, and `scripts/resolve-release.sh`'s first-parent check refuse
concurrent `main` advances.
Receipts retain the exact resolved plan, artifact identity/digest and complete job outcomes.
The [attempt-specific jobs endpoint](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run-attempt)
binds jobs to the attempt; the documented job shape need not contain `run_attempt`. When supplied,
that field must agree too.

The developer release policy is `af.dev-release-policy/3`; the previous subset/skip-list policy is
refused. Resolver and catalog execution bytes must match the captured source. Existing CI plan,
class receipt and aggregate contracts remain unchanged.

### API evidence provenance

The Task supplied root-operator read-only observations from 2026-11-13 01:25 UTC. PR 857's branch
head was `7948d6bef943f2c190a7dac2d4689763a357dcc5`, while its merge SHA was
`40da982555874a09c030ac3725e851f14ec5fddd`. Run 43337337193 was returned by a branch-head query
with workflow ID 339965080, a bare CI path and the branch `head_sha`. Its base was another work
branch, so it demonstrates API shape only and cannot authorize a release from main. Closed-PR run
43295959631 had an empty PR association. Its `validation-plan-1` artifact 13979815551 had ZIP digest
`f793b8bec18f9d998a0f733b49e2dfe4f7f3b76081ee043b0c93370ac38e810a` and retained a fast plan
with merge SHA `4bb8df44782ffb50f50b68693b8e285356dd3118`. Release run 43318826301 had workflow
ID 339974639 and a bare release path. Claims that REST always uses the merge SHA or always
qualifies the path are unsupported by those observations.

These are supplied operator observations, not live calls made by the implementation tests. The
hermetic CLI fixtures model separate branch/merge SHAs, bare/ref-qualified paths, retained plan ZIPs,
late/full label evidence, reruns and partial collections. GitHub's
[workflow-run API](https://docs.github.com/en/rest/actions/workflow-runs) describes REST identities;
the [event reference](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows)
describes job `GITHUB_SHA`. Neither substitutes for exact candidate/base/plan binding.

Before any expensive work or publication effect, `plan` and `rc` require an observable active
repository main ruleset with `required_status_checks`, a nonempty required check list, and either
no bypass actors or the repository owner `User` as the sole `pull_request` bypass actor.
`strict_required_status_checks_policy: false` is permitted and is the repository's
persistent setting on `main-release-base-safety`. An administrator must select **Require status
checks to pass** for `main`, include the stable `validation / lint` check (and any other
repository-required checks), and leave the bypass list empty or limited to the repository owner
with `pull_request` bypass mode. The CLI only reads this setup; it
never configures it. Missing setup produces `expected_base_prerequisite` with these instructions,
including in read-only plan. The target repository's previously observed rules without required
statuses do not satisfy this prerequisite. The owner must approve any administrator setup
separately.

The client rechecks fetched main and the active required-status ruleset immediately before
requesting merge. `--match-head-commit` protects only the head; it is never a base
compare-and-swap. Post-merge tree and exact first-parent checks remain mandatory. See GitHub's
[active branch rules API](https://docs.github.com/en/rest/repos/rules#get-rules-for-a-branch) and
[workflow attempts API](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run-attempt).

Publication saves one immutable signed bundle named by tag and source before its first release
asset upload. Every rerun restores that bundle, including original provenance and signature,
then verifies signed digests through the publisher. Bundles are retained for 90 days; expired,
missing-after-release-creation (even an empty draft) or ambiguous bundles require operator
recovery of the original artifact. Every existing asset, including the signature, must match
the retained bytes exactly; another valid signature is an identity conflict.
During publication, differing complete inventory reads are retried with one- and two-second delays.
Each retry requires two fresh matching traversals. Signed provenance identifies the original
signing run; a later successful protected publication run may publish that same bundle. Pin-only
credentials and failures remain independent of readiness. Release lookup includes drafts and all
pages, independently of surviving Git refs, with a 1000-record observation limit. Secret readiness
reads only names metadata with unique names and complete totals, under the same record limit;
incomplete or unobservable collections refuse planning or recovery rather than imply absence.

## Per-version release manifest and qualification gate

Every candidate and stable version binds one immutable `af.release-manifest/1` document
(`scripts/release-manifest.py` and `./dev release manifest --repo OWNER/REPO --state-dir DIR`)
reusing the release controller's exclusive mode-0700 repository lease (`lock`) and `run.json`
reservation without altering `af.dev-release-run/4` state parity.

The manifest binds exact repository, approved source SHA, tagged/merged release commit SHA,
version, target list from `scripts/release_policy.py --matrix` (`aarch64-apple-darwin`,
`aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl`), archive and extracted `af`
executable SHA-256 digests, Minisign signature and provenance status, `install.sh` (verifying
embedded `RELEASE_PUB` matches `crates/af/keys/release.pub`), `.af/af.lock` digest and pin
status, deterministic component revisions (schemas, examples, policy, fixtures, tests, and
`scripts/release-contract.json`), `AFL_REFERENCE_APPROVED_LOCK` disposition, upstream GA
receipt digests (`01`, `06`, `11`, `18`, `20`, `21`), and explicit spend/signing authority.
Excluded GA IDs (`10`, `19`, `26`, `35`) are never required and are refused if supplied.

### Fail-closed invariants and invalidation

- **Idempotent duplicate reuse:** Repeating a request with identical inputs produces the same
  `manifest_sha256`, reuses the existing candidate, completed steps, and valid qualification
  receipts (`25`, `28`, `32`), and never allocates a second version or adds a second charge.
- **Interrupted resume:** `release-manifest.py resume` (or `./dev release manifest --resume-manifest`)
  reconciles the active reservation, resumes only incomplete safe steps, and fails closed on
  any input drift (`manifest_drift`).
- **Concurrent cuts:** A concurrent request against the same `--state-dir` fails closed on the
  shared repository lease (`concurrent_release`); requesting a second version while an active
  reservation exists fails closed (`version_conflict`).
- **Integrity and authority:** Wrong archive or executable hashes, missing or invalid Minisign
  signatures or trusted comments, drifted or failed `.af/af.lock` pins, stale `release-contract.json`,
  missing/stale/blocked upstream receipts, and missing/expired/unsigned spend grants all fail
  closed. Source rehearsals stay explicitly `mode = "provisional"` until signed artifacts exist.
- **Change invalidation:** Any changed bound input yields a new `manifest_sha256`, archives the
  superseded manifest under `<state>/manifest/history/`, and invalidates prior qualification gate
  results (`25`, `28`, `32`) so stale gate receipts cannot be reused.
- **Native reference lock (`AFL_REFERENCE_APPROVED_LOCK`):** Because `crates/af-connector`
  inherits `version.workspace = true`, every version bump invalidates the repository variable
  `AFL_REFERENCE_APPROVED_LOCK`. Cross-OS native extension qualification stays recorded as
  `stale_hold` (`cross_os_claim_eligible: false`) until an authorized repository administrator
  refreshes `AFL_REFERENCE_APPROVED_LOCK` for the frozen candidate and passes a verified
  `afl/ext-test-report@1` report.

### Workflow integration and downstream inputs

`.github/workflows/release.yml` runs `scripts/release-manifest.py build` inside `publish` right
after restoring or retaining the signed bundle (and before uploading release assets), retaining
the attempt-scoped `release-manifest-vVERSION-SHA-ATTEMPT` artifact for 90 days. A read-only
`qualify` job (`permissions: contents: read`, `persist-credentials: false`, no secrets) runs
after `publish`, downloads both the manifest and signed publication bundle, independently verifies
the signatures, archive and executable digests, checked-out source components, lock, installer,
and emitted inputs (`scripts/release-manifest.py verify --require-signed`), and gates the
downstream `pin` job (`pin.needs: [resolve, publish, qualify]`). From one verified manifest,
`emit-inputs` produces target-specific checksums (`checksums/<target>.sha256`,
`checksums/targets.json`), lock check inputs (`lock/pin-check-input.json`), GitHub docs inputs
(`docs/ga-11-github-docs.json`), website inputs (`docs/ga-12-website-manifest.json`), local VM
qualification inputs (`qualification/ga-25-local-input.json`), two-host distributed qualification
inputs (`qualification/ga-28-distributed-input.json`), and final anonymous download replay inputs
(`qualification/ga-32-replay-input.json`), all bound to one `manifest_sha256` and indexed by
`inputs-index.json`.

