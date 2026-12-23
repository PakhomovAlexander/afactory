# Release & CI Gate Operations Runbook

This runbook documents the operational controls, ruleset migration steps, rollback switches, and
failure-recovery procedures for AFactory's B7 release and CI gate architecture:

- **Independently controlled trusted Pin classifier** (`.github/workflows/pin-gate.yml`,
  `scripts/pin-classify.py`) running strictly from the reviewed base commit (`pull_request_target`
  and `merge_group`) without ever checking out or executing candidate PR code.
- **Unconditional published-release asset reconciliation** in `scripts/af-pin.py`: every changed
  `.af/af.lock` release pin is verified against both the PR's signed checksum evidence and the
  actual published GitHub Release (`GET /repos/<OWNER>/<REPO>/releases/tags/v<VERSION>`) — whether
  taking the pin fast path, full CI (mixed pin + code), or after rollback.
- **Canonical `ci / gate-verdict` check-run publisher** (`.github/workflows/gate-verdict.yml`,
  `scripts/publish-gate-verdict.py`) supporting both `pull_request` and `merge_group` with single
  monotonic candidate generation fencing (persisted and re-checked via `ci / gate-verdict`
  check-run metadata), cross-attempt CI job resolution, multi-PR isolation on `pull_request_target`,
  and post-refresh `af.pr-report-receipt/1` bindings emitted by `.github/workflows/pr-report.yml`'s
  read-only `report-receipt` job.
- **Release controller job-name compatibility** in `scripts/dev-release.py` across shadow and
  cutover topologies (Linux-only `check (ubuntu-latest)` aggregation and separated `sign-bundle` /
  `qualify-exact-payload` / `qualify-aggregate` / `publish` jobs with independent Pin policy).

---

## 1. Independent Rollback Switches (Repository Variables)

Every rollout capability is controlled by an independent GitHub repository variable. Flipping any
switch to `false` restores the conservative path without weakening cryptographic or publication
invariants.

| Repository Variable | Default / Cutover | Rollback Value | Exact Effect When Rolled Back (`false`) |
|---|---|---|---|
| `AF_ENABLE_PIN_FAST_PATH` | `false` -> `true` | `false` | Disables extra workspace Cargo/Clippy/test build skipping on proven pin-only PRs (routes them to full CI). **Does NOT disable** unconditional published-release asset reconciliation in `scripts/af-pin.py` or `scripts/pin-classify.py`. |
| `AF_ENABLE_CANONICAL_VERDICT` | `shadow` -> `true` | `false` | Stops publishing `ci / gate-verdict` so legacy required checks (`lint`, `check (ubuntu-latest)`, `af task report`) govern branch protection alone. |
| `AF_ENABLE_EXACT_SHA_REUSE` | `false` -> `true` | `false` | Disables pre-merge attestation reuse in `release.yml`; runs full `validate.yml` and fresh `build` jobs on every release. |
| `AF_ENABLE_NEXTEST_ARCHIVE` | `false` -> `true` | `false` | Restores direct per-class `cargo nextest` builds instead of archive fan-out. |
| `AF_ENABLE_DEDICATED_MACOS` | `false` -> `true` | `false` | Routes macOS legs to hosted `macos-15` runners; never drops required macOS tests. |
| `AF_ENABLE_SCCACHE` | `true` | `false` | Runs direct `rustc` without `sccache` wrapper caching. |
| `AF_ENABLE_OFFLINE_MIRROR` | `true` | `false` | Falls back to standard Cargo registry fetches instead of the signed offline mirror. |

---

## 2. Ruleset Migration & Rollback (`ci / gate-verdict`)

### Phase A: Shadow Mode (2-Week Observation Window)

1. Keep repository variable `AF_ENABLE_CANONICAL_VERDICT=shadow`.
2. Keep the repository ruleset on `main` requiring the legacy checks:
   - `lint`
   - `check (ubuntu-latest)`
   - `af task report`
3. Verify `.github/workflows/pin-gate.yml` and `.github/workflows/gate-verdict.yml` are active on
   `main` and emit `ci / gate-verdict` alongside the legacy checks on every PR and `merge_group`.
4. Confirm zero false-green divergences across PR edits, reruns, cancelled runs, mixed pin+code
   PRs, and `merge_group` batches.

### Phase B: Cutover to Canonical `ci / gate-verdict`

1. Set repository variable `AF_ENABLE_CANONICAL_VERDICT=true`.
2. Update the `main` branch repository ruleset:
   - Add `ci / gate-verdict` as a required status check.
   - Once observed passing on a live PR, remove the legacy individual required status checks
     (`lint`, `check (ubuntu-latest)`, `af task report`) and retire `check (macos-latest)` (note:
     macOS build/test execution jobs remain mandatory inside `validate.yml` and `dev-release.py`).
3. Verify `scripts/dev-release.py` accepts the cutover topology (`verdict_mode: canonical` and
   Linux-only `validation / check (ubuntu-latest)` while still requiring all macOS execution jobs).

### Phase C: Emergency Rollback of `ci / gate-verdict`

Execute these steps in order if `ci / gate-verdict` stalls, rejects valid PRs due to webhook lag,
or needs immediate rollback:

1. **Restore legacy required checks in the `main` ruleset FIRST** (never leave `main` with zero
   required checks):
   - Add back `lint`, `check (ubuntu-latest)`, and `af task report` to the `main` ruleset.
   - Remove `ci / gate-verdict` from the `main` ruleset's required status checks.
2. **Disable the canonical verdict publisher:**
   - Set repository variable `AF_ENABLE_CANONICAL_VERDICT=false`.
3. **Verify recovery:**
   - Re-run or synchronize an open PR and confirm `lint`, `check (ubuntu-latest)`, and
     `af task report` report green and satisfy branch protection.
   - Confirm `scripts/dev-release.py` continues operating seamlessly in `legacy` mode.

---

## 3. Pin Fast Path Rollback (`AF_ENABLE_PIN_FAST_PATH`)

If a pin-only PR experiences unexpected routing behavior or needs full workspace validation:

1. Set repository variable `AF_ENABLE_PIN_FAST_PATH=false`.
2. Re-run `Pin Gate` and `CI` on the affected PR.
3. **Expected post-rollback behavior (fail-closed invariant):**
   - `scripts/pin-classify.py` still classifies the raw Git diff from the trusted base commit, sets
     `skip_extra_build=false`, and requires full `CI` (`validate.yml`).
   - `scripts/af-pin.py` **still unconditionally runs** signed checksum verification and published
     GitHub Release asset reconciliation (`GET /repos/<OWNER>/<REPO>/releases/tags/v<VERSION>`)
     on every changed pin — both in `Pin Gate` and inside `validate.yml`'s `base` job.
   - Cryptographic mismatches, downgrades, draft releases, missing/extra published release assets,
     or `nobuild` labels on changed pins continue to produce hard rejections.

---

## 4. Separated Publication & Downstream Pin Failure Recovery

In the separated `release.yml` topology (`sign-bundle` -> `qualify-exact-payload` ->
`qualify-aggregate` -> `publish` -> `pin`):

1. **Downstream Pin PR failed after release publication:**
   - Do **NOT** re-tag or re-publish the GitHub Release.
   - Confirm the release is published (`draft: false`) and `scripts/dev-release.py` reports
     `published: true` with `pin.state: PENDING` (Pin failures are explicitly independent of
     publication readiness).
   - Prepare or resume the Pin PR manually from a clean checkout using the published release's
     signed digests:
     ```sh
     bash scripts/pin-release.sh <VERSION> --pr
     ```
   - Verify the Pin PR locally before merging:
     ```sh
     AF_PIN_TARGET_BASE="$(git rev-parse origin/main)" \
     AF_PIN_PUBLISHED_REPO="PakhomovAlexander/afactory" \
     python3 -I scripts/af-pin.py --check --reconcile-published
     ```
2. **Stable release blocked on `qualify-exact-payload` / `qualify-aggregate`:**
   - Stable releases (`X.Y.Z` without `-rc.N`) unconditionally require passing exact-payload
     qualification across all published targets (`x86_64-unknown-linux-musl`,
     `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`) before `publish` can run.
   - `scripts/dev-release.py` refuses any Stable release run where `qualify-aggregate` was skipped
     or failed. Fix the underlying qualification failure and re-run; never bypass qualification.
3. **Publication interrupted after signed bundle creation:**
   - Re-run the `Release` workflow on the same tag/SHA. `sign-bundle` restores the single immutable
     signed bundle artifact without re-uploading a duplicate, and `publish` reconciles existing
     draft/published GitHub Release assets idempotently.

---

## 5. Authoritative Digest Verification & Refresh Commands

Always use the exact supported invocations (note: `harness-digest` has no `--exact` CLI flag; exact
release mode is selected via `AF_HARNESS_EXACT_RELEASE=true`):

| Surface | Authoritative Check Command | Authorized Refresh Command |
|---|---|---|
| Kernel-measure harness (PR preflight) | `python3 -I scripts/performance/cli.py harness-digest --preflight` | `python3 -I scripts/performance/cli.py harness-digest --write` |
| Kernel-measure harness (exact release) | `AF_HARNESS_EXACT_RELEASE=true python3 -I scripts/performance/cli.py harness-digest --preflight` | `python3 -I scripts/performance/cli.py harness-digest --prepare-release <SOURCE_SHA>` |
| Performance schemas | `python3 -I scripts/performance/schemas.py` | `python3 -I scripts/performance/schemas.py --write` |
| Test class catalog & schemas | `python3 -I scripts/test-classes.py audit` | Authorized DevRec fragment commit under `.config/devrec/` + `python3 -I scripts/test-classes.py schemas --write` |
| Release contract & DevRec fingerprints | `python3 -I scripts/test-release-contract.py` | Authorized release contract / DevRec update in reviewed PR |
| Release Pin + published asset verification | `AF_PIN_TARGET_BASE=<BASE_SHA> AF_PIN_PUBLISHED_REPO=<OWNER/REPO> python3 -I scripts/af-pin.py --check --reconcile-published` | `bash scripts/pin-release.sh <VERSION> --pr` |
