# Staged CI & Release Cutover, Ruleset Migration & Human Approval Checklist

> **Status: PREPARED STRICTLY FOR HUMAN REVIEW AND APPROVAL.**
> No remote pushes, pull requests, release tags, GitHub repository ruleset changes,
> repository variable updates, secret changes, GitHub App permission changes, or runner
> group changes have been executed by automation. Every administrative action below
> requires explicit human operator authorization and sign-off.

- **Repository:** `PakhomovAlexander/afactory`
- **Baseline reference commit:** `0ef15766092ecbb3fe1e8cf9e8e258f52ff90198` (`v0.16.0-rc.10`)
- **Phase 3 drill & benchmark tools:**
  - [`scripts/bench-build-linker.py`](../scripts/bench-build-linker.py) (`af.bench-build-linker/1`)
  - [`scripts/ci-negative-drills.py`](../scripts/ci-negative-drills.py) (`af.ci-negative-drills-report/1`)
- **Related operational docs (from sibling implementation branches):**
  - Phase 0 baseline audit & 535-issue register: `docs/ci-phase0-baseline.md`, `docs/ci-issue-register.json` (`ci-slo/step-01-phase0-baseline`)
  - Release & CI gate rollback runbook: `docs/release-runbook.md` (`ci-slo/step-10-b7-pin-gate-verdict`)

---

## 1. Mandatory Owner Sign-Offs & Live Environment Reconciliation (Pre-Cutover Gate)

Direct read-only Phase 0 API inspection (`2026-12-23`) identified live repository state that
differs from default assumptions and MUST be reconciled by the repository owner before
enabling any cutover switch:

| Control Surface | Observed Live State (`0ef157660`) | Action Required Before Cutover (Human-Only) |
|---|---|---|
| Ruleset `23766499` (`main-protect` on `refs/heads/main`) | `pull_request` (`allowed_merge_methods: [merge, squash, rebase]`), `deletion`, `non_fast_forward`. **No `merge_queue` rule.** Stale `DeployKey (always)` bypass still active. | Decide **D2** (Merge Queue with `merge` method + `allow_auto_merge: true` vs fast-forward-only protected release branch); remove retired `DeployKey (always)` bypass per `ADR-2026-11-09`. |
| Ruleset `27267583` (`main-release-base-safety` on `refs/heads/main`) | Requires **ONLY** `validation / lint` and `af task report` (`integration_id: 15368`). `check (ubuntu-latest)` and `check (macos-latest)` are NOT in the GitHub ruleset (enforced only by `scripts/dev-release.py`). | Keep `validation / lint` + `af task report` during Stage 0–1 shadow mode; in Stage 2 add `ci / gate-verdict` FIRST before removing the legacy two checks (never leave `main` with zero required checks). |
| Ruleset `26708866` (`af-performance-exclusive-writer`) | Protects `refs/heads/af-performance/**`. | **Preserve untouched.** |
| Repository variables | Only `AFL_REFERENCE_APPROVED_LOCK`, `AF_PERF_GNU_BUILD_IMAGE`, `AF_PERF_MUSL_BUILD_IMAGE` exist. Zero `AF_ENABLE_*` flags exist. | Provision all 7 plan `AF_ENABLE_*` rollback switches plus `AF_ENABLE_DURABLE_RELEASE_QUEUE` (`step-09`) initialized to conservative Stage 0 values before merging Phase 2 workflows. |
| Credentials & GitHub App | `RELEASE_PIN_TOKEN` fine-grained PAT (`release.yml`). | Provision single-repo least-privilege GitHub App (`contents: write`, `pull-requests: write`, `checks: write`, `actions: read`) replacing `RELEASE_PIN_TOKEN` (`#1094`). |
| Self-hosted runners & Environments | `runners: 0`, `environments: 0`. Hosted macOS queue reached `p95 = 38m 56s` (`max = 53m 57s`). | Decide **D3** (Option A: 3 Apple Silicon hosts = 6 dedicated `macos-release` VMs, OR Option B: 3 hosts = 4 trusted + 2 PR VMs with mandatory ephemeral disk wipe on failover); restrict `macos-release` runner group strictly to `main`, `merge_group`, and protected `v*` tags. |
| Actions Cache usage | `10.04 GB` (`9.35 GiB`) across `13` caches — live at GitHub's 10 GB eviction cliff. | Land `step-03` (`cache-gc.yml` 8.5 GB ceiling + partitioned rolling `sccache` keys) in Stage 0 before enabling archive or release caches. |

### Owner Decision Sign-Off Checklist (`D1`–`D5`)

- [ ] **D1 — RC Pin Policy (Zero-Headroom SLO Decision):** Confirm whether RC releases retain mandatory synchronous Pin PRs (`ADR-0138`/`ADR-2026-11-09`, giving `16.5m target / 20.0m cap` with `0.0m` cap headroom and requiring active Phase 2 Track A trimming for `>= 2m` headroom) OR adopt a reviewed ADR amendment making RC pinning asynchronous / Stable-only (`14.0m target / 17.0m cap`, `3.0m` cap headroom).
- [ ] **D2 — SHA-Preserving Promotion Mode:** Confirm GitHub Merge Queue (`merge_method: merge`, `allow_auto_merge: true`) OR fast-forward-only protected release branch (`refs/heads/main` fast-forward to validated `pr_head_sha`), plus removal of the retired `DeployKey (always)` bypass from ruleset `23766499`.
- [ ] **D3 — Dedicated `macos-release` N+1 Pool & Licensing:** Confirm Option A (6 dedicated `macos-release` VMs across 3 hosts; PRs on hosted `macos-15` or separate `macos-pr`) OR Option B (4 trusted + 2 `macos-pr` VMs with mandatory ephemeral disk wipe before reprovisioning), obeying Apple's 2-VM/host virtualization license, and verify hosted macOS concurrency quota/billing.
- [ ] **D4 — Target Scope:** Confirm release archive targets remain `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, and `aarch64-apple-darwin` (Intel macOS out of scope; `x86_64-pc-windows-msvc` AFL-reference-only).
- [ ] **D5 — GitHub App & Rollback Variable Provisioning:** Approve creation of the single-repo GitHub App and all 8 `AF_ENABLE_*` repository variables (7 plan switches + `AF_ENABLE_DURABLE_RELEASE_QUEUE`).

---

## 2. Branch Integration Order & Pre-Cutover Readiness Gates

### 2.1 Ordered Integration Sequence (`ci-slo/step-01` .. `ci-slo/step-11`)

Integrate local feature branches through reviewed PRs (each carrying `af task report` and
passing `make check` / fast CI) in strict dependency order:

1. **Phase 0 (Observability Baseline):** `ci-slo/step-01-phase0-baseline`
2. **Phase 1 (Evidence Integrity & Containment — zero cutover switches flipped yet):**
   - `ci-slo/step-02-b4-attempt-ledger` (B4 attempt ledger, `af.test-class-receipt/4`, `reconcile-checks.yml`)
   - `ci-slo/step-03-b5-cache-mirror` (B5 partitioned `sccache`, `cache-gc.yml`, `ci-rustc-wrapper.sh`, signed offline Cargo mirror, pre-baked Linux/macOS image templates)
   - `ci-slo/step-04-b6-b8-worker-admission` (B6/B8 long-lived `worker-admission.py` supervisor, `ci-linker-wrapper.py`, `ci-disk.py` bytes/inodes/tmpfs, umask matrix)
   - `ci-slo/step-05-b3-flakes-nextest` (B3 `.config/nextest.toml` groups, real network offline isolation, universal `--strict-flakes`, Stable quarantine enforcement)
   - `ci-slo/step-06-b9-junit-recovery` (B9 JUnit synthetic-fixture isolation, writer-lease & nightly/watchdog recovery tests)
   - `ci-slo/step-07-b7-separated-publish` (B7 privilege-separated `sign-bundle` / `qualify-exact-payload` / `qualify-aggregate` / `publish`, upload-once durable restore, AFL determinism & path gating)
3. **Phase 2 (Shadow-Mode Topology, Promotion & Pin Fast Path):**
   - `ci-slo/step-08-b2-archive-sharding` (B2 `build-test-archive`, verified `AF_TEST_BIN` + `AF_TEST_BIN_SHA256` relocation, LPT duration sharding, exact shard-union checks)
   - `ci-slo/step-09-b1-queue-attestation` (B1 GraphQL `updateRefs` `beforeOid` CAS queue on `refs/af-release/state`, `reconcile-release.yml`, `attest-release.yml`, checked candidate-to-tag transition)
   - `ci-slo/step-10-b7-pin-gate-verdict` (B7 trusted `pin-classify.py`, unconditional published-asset reconciliation in `af-pin.py`, `publish-gate-verdict.py` for PR + `merge_group`)
4. **Phase 3 (Drills, `#723` Benchmarks & Cutover Governance):**
   - `ci-slo/step-11-phase3-drills-cutover` (this branch: `scripts/bench-build-linker.py`, `scripts/ci-negative-drills.py`, `docs/ci-cutover-checklist.md`)

### 2.2 Mandatory 14 Negative-Test Drills Verification (`14/14 PASS`)

All 14 mandatory negative tests from `IMPLEMENTATION-PLAN.md §4` were verified directly via:

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -I -B scripts/ci-negative-drills.py verify --mode branches \
  --output target/tmp/drills-report.json --markdown target/tmp/drills-report.md
PYTHONDONTWRITEBYTECODE=1 python3 -I -B scripts/ci-negative-drills.py schema-check \
  --input target/tmp/drills-report.json
```

**Recorded pre-integration branch verification (`2026-12-23T22:46:51Z`, `14/14` PASSED):**

| ID | Blockers | Negative-Test Scenario | Status | Verified Test Evidence |
|---|---|---|---|---|
| `NT-01` | B1 | Same tree with different commit SHA (`--squash` / `--rebase`) -> Attestation rejected; fresh full `validate.yml` runs | **PASS** | `scripts/test-release-attestation.py` (`1/1` @ `694a096`) |
| `NT-02` | B1, B7 | Changed harness, DevRec policy, workflow SHA, or required matrix -> Prior attestation rejected | **PASS** | `scripts/test-release-attestation.py` (`3/3` @ `694a096`) |
| `NT-03` | B1 | Missing, expired, revoked, or untrusted attestation -> Full validation runs or release blocks explicitly | **PASS** | `scripts/test-release-attestation.py` (`2/2` @ `694a096`) |
| `NT-04` | B4 | Newer shard attempt fails or crashes before upload (upstream `resolve` did not rerun) -> Attempt ledger invalidates attempt-1 pass | **PASS** | `scripts/test-test-classes.py` (`2/2` @ `11d2ddf`) |
| `NT-05` | B4, B7 | Hard cancellation or runner loss -> `reconcile-checks.yml` posts terminal `cancelled`/`failure` on `ci / gate-verdict` | **PASS** | `scripts/test-test-classes.py` (`1/1` @ `11d2ddf`); `scripts/test-publish-gate-verdict.py` (`1/1` @ `68b9992`) |
| `NT-06` | B7 | Invalid Pin `minisign` signature, downgrade, or mismatch against published GitHub Release assets -> Hard rejection | **PASS** | `scripts/test-af-pin.py` (`3/3` @ `68b9992`) |
| `NT-07` | B7 | Non-pin change disguised on `release/pin-*` or with `nobuild` label -> Trusted diff classifier routes to full validation or rejects | **PASS** | `scripts/test-af-pin.py` (`2/2` @ `68b9992`); `scripts/test-publish-gate-verdict.py` (`1/1` @ `68b9992`) |
| `NT-08` | B7 | Stable `reuse_attested == true` with `qualify-exact-payload` skipped or failed -> `publish` guard blocks unconditionally | **PASS** | `scripts/test-release-contract.py` (`3/3` @ `6084787`) |
| `NT-09` | B7 | Existing draft/release asset differs from signed manifest -> `release-publish.py` blocks pending reconciliation | **PASS** | `scripts/test-release-contract.py` (`1/1` @ `6084787`) |
| `NT-10` | B1, B7 | Publish succeeds but GitHub API response is lost -> Rerun reconciles durable state without duplicating assets | **PASS** | `scripts/test-release-contract.py` (`1/1` @ `6084787`); `scripts/test-release-attestation.py` (`1/1` @ `694a096`) |
| `NT-11` | B1, B7 | Downstream Pin PR creation/merge fails after publication -> Resumes at Pin step from `refs/af-release/state` without republishing | **PASS** | `scripts/test-release-attestation.py` (`1/1` @ `694a096`); `scripts/test-dev-release.py` (`1/1` @ `68b9992`) |
| `NT-12` | B5 | `sccache` HTTP 503 / daemon crash mid-build -> `ci-rustc-wrapper.sh` opens circuit at `K=3` and falls back; genuine `rustc` errors fail immediately | **PASS** | `scripts/test-ci-rustc-wrapper.py` (`2/2` @ `5740c86`) |
| `NT-13` | B2 | Dedicated `macos-release` host lost -> Surviving 4 trusted VMs (Option A or wiped Option B) absorb peak 4-slot load, or queue/fail transparently; zero dropped tests | **PASS** | builtin `macos_host_loss_failover` (8 scenarios incl. 5-slot cap, mixed & all-trusted host loss, double loss, total outage, unwiped-VM refusal, `macos-15` rollback) |
| `NT-14` | B1, B2, B5, B7 | Untrusted PR attempts privileged runner, cache write, or attestation -> Denied by runner group, cache scope, and `workflow_run` trust boundary | **PASS** | `scripts/test-ci-cache-gc.py` (`2/2` @ `5740c86`); `scripts/test-release-attestation.py` (`2/2` @ `694a096`); `scripts/test-af-pin.py` (`1/1` @ `68b9992`); builtin `untrusted_pr_trust_boundary` |

**Post-integration re-verification gate (REQUIRED after merging steps 1–11 onto `main`):**

- [ ] Re-run `PYTHONDONTWRITEBYTECODE=1 python3 -I -B scripts/ci-negative-drills.py verify --mode worktree --output target/tmp/drills-worktree.json` on integrated `main` and confirm `14/14` PASSED with zero skips.

### 2.3 `#723` Build-Refactoring & Linker Benchmark Readiness

Workspace dependency blast-radius analysis (`scripts/bench-build-linker.py graph` on `0ef157660`, `31` workspace crates, max DAG depth `9`) identified the highest rebuild-fan-in targets for Phase 3 refactoring tickets:

| Crate | Direct Deps | Direct Dependents | Transitive Dependents | Blast Ratio | Recommended `#723` Strategy |
|---|---:|---:|---:|---:|---|
| `af-provider-api` | 0 | 8 | 22/31 | 71.0% | `feature-gate-or-decouple-leaves` (stabilize trait surface) |
| `af-redact` | 0 | 4 | 21/31 | 67.7% | `feature-gate-or-decouple-leaves` (isolate heavy regex deps) |
| `af-contracts` | 1 | 20 | 20/31 | 64.5% | `split-narrow-traits-and-types` (split stable schema IDs from fast-changing helpers) |
| `af-process` | 0 | 13 | 19/31 | 61.3% | `split-narrow-traits-and-types` |
| `af-attempt` | 1 | 4 | 17/31 | 54.8% | `feature-gate-or-decouple-leaves` |
| `af-telemetry` | 2 | 7 | 16/31 | 51.6% | `feature-gate-or-decouple-leaves` |
| `af-graph` | 2 | 5 | 16/31 | 51.6% | `feature-gate-or-decouple-leaves` |
| `af-store` | 4 | 15 | 15/31 | 48.4% | `split-narrow-traits-and-types` |

**Runner-side `#723` benchmark commands (run on an 8-core Linux CI/build host with `>= 40 GiB` free disk and both `rust-lld` and `mold` installed — do NOT run full workspace benchmarks on constrained control hosts):**

```sh
# 1. Capture workspace compile timings joined with blast-radius priorities
python3 -I -B scripts/bench-build-linker.py timings --mode build --with-graph \
  --output target/bench-build-linker/build-timings.json \
  --markdown target/bench-build-linker/build-timings.md

python3 -I -B scripts/bench-build-linker.py timings --mode test-no-run --with-graph \
  --output target/bench-build-linker/test-timings.json \
  --markdown target/bench-build-linker/test-timings.md

# 2. Benchmark rust-lld vs mold across threads=2,4 on debug-test & release-lto
python3 -I -B scripts/bench-build-linker.py linker \
  --linkers rust-lld,mold --threads 2,4 --profiles debug-test,release-lto \
  --package af --bin-name af --iterations 3 \
  --output target/bench-build-linker/linker-bench.json \
  --markdown target/bench-build-linker/linker-bench.md

python3 -I -B scripts/bench-build-linker.py schema-check \
  --input target/bench-build-linker/linker-bench.json
```

**Production linker-switch gate (`evaluate_production_switch_gate`):**
Retain pinned `rust-lld` unless `mold` proves ALL FOUR conditions across matched `(profile, threads)` cells:
1. `>= 1.15x` median wall-time speedup,
2. Peak RSS `<= 2.5 GiB` (`2,621,440 KiB` B6 per-link RAM ceiling),
3. Preserved DWARF `.debug_line` / `.debug_info` fidelity on `debug-test`,
4. Exact SHA-256 reproducibility across repeated clean links.

- [ ] Run `#723` `timings` and `linker` benchmarks on representative Linux 8-core host and archive JSON/Markdown evidence before proposing any linker switch or crate-split PRs.

---

## 3. Staged Feature-Flag Cutover & Ruleset Migration Sequence

Flip switches **one stage at a time**, observing each stage before advancing. Never combine
multiple risky cutover flips in a single step.

### Stage 0 — Phase 1 Containment & Shadow Observability (Weeks 1–2)

**Repository variables (set by human admin):**
- `AF_ENABLE_SCCACHE=true`
- `AF_ENABLE_OFFLINE_MIRROR=true`
- `AF_ENABLE_CANONICAL_VERDICT=shadow`
- `AF_ENABLE_NEXTEST_ARCHIVE=false`
- `AF_ENABLE_PIN_FAST_PATH=false`
- `AF_ENABLE_DURABLE_RELEASE_QUEUE=false`
- `AF_ENABLE_EXACT_SHA_REUSE=false`
- `AF_ENABLE_DEDICATED_MACOS=false`

**Verification checklist before leaving Stage 0:**
- [ ] `cache-gc.yml` holds repo Actions cache usage `<= 8.5 GB` (below the 10 GB cliff observed in Phase 0).
- [ ] `cargo-mirror-warm.yml` builds and signs offline mirror covering BOTH root `Cargo.lock` and `scripts/vendor/devrec/Cargo.lock`.
- [ ] `reconcile-checks.yml` posts zero orphan/stuck checks across cancelled runs and partial reruns.
- [ ] `ci / gate-verdict` runs in `shadow` mode for **2 weeks** with zero false-green divergences against legacy checks (`validation / lint`, `af task report`, and `dev-release.py` check rosters) across PR edits, reruns, mixed Pin+code PRs, and `merge_group` batches.
- [ ] **10-release macOS parity shadow check** confirms zero failures caught by full-macOS that were missed by `macos_native` + Linux before retiring portable tests from macOS.

### Stage 1 — Archive Fan-Out (`AF_ENABLE_NEXTEST_ARCHIVE=true`) & Optional Dedicated macOS (`AF_ENABLE_DEDICATED_MACOS=true`)

1. [ ] Set repository variable `AF_ENABLE_NEXTEST_ARCHIVE=true`.
2. [ ] Observe `>= 5` consecutive PRs and `>= 2` RC releases verifying:
   - `build-test-archive` emits `af.test-archive-manifest/1` and `classes-sharded` executes verified relocated binaries (`AF_TEST_BIN` + `AF_TEST_BIN_SHA256`),
   - Exact shard-union and zero-duplicate assertions pass in Linux-only `check (ubuntu-latest)`,
   - Partial reruns retrieve attempt-1 `plan.json` and `af-tests.tar.zst` by `artifact_id`.
3. [ ] *(Once D3 Apple Silicon hosts are provisioned, baked with pinned `scripts/macos-image/packer.pkr.hcl`, and bound to runner group `macos-release` restricted to `main`/`merge_group`/`v*` tags):*
   - Set `AF_ENABLE_DEDICATED_MACOS=true`.
   - Confirm macOS runner acquisition drops from Phase 0 `p95 = 38m 56s` to **`p95 <= 30s`**.
   - Run a controlled single-host drain/outage drill confirming N+1 capacity and zero dropped macOS tests.

**Stage 1 rollback:** Set `AF_ENABLE_NEXTEST_ARCHIVE=false` (restores direct per-class builds) and/or `AF_ENABLE_DEDICATED_MACOS=false` (routes macOS jobs back to hosted `macos-15` without dropping any tests).

### Stage 2 — Pin Fast Path (`AF_ENABLE_PIN_FAST_PATH=true`) & Canonical Ruleset Cutover (`AF_ENABLE_CANONICAL_VERDICT=true`)

Execute in **exact order** (never leave `main` unprotected):

1. [ ] Set `AF_ENABLE_PIN_FAST_PATH=true`.
2. [ ] Observe `>= 2` Pin PRs (`release/pin-v*`) and `>= 1` mixed Pin+code test PR confirming:
   - Pin-only PRs pass `pin-gate.yml` (trusted `pin-classify.py` + `af-pin.py --check --reconcile-published`) in `<= 2.5m` target (`<= 3.0m` RC / `<= 3.5m` Stable cap),
   - Mixed Pin+code PRs run full CI AND still enforce published-asset reconciliation,
   - `afl-native-reference.yml` is skipped on proven Pin-only PRs.
3. [ ] Set `AF_ENABLE_CANONICAL_VERDICT=true`.
4. [ ] **Update GitHub Ruleset `27267583` (`main-release-base-safety` on `refs/heads/main`) — ADD BEFORE REMOVE:**
   - **Step 4a:** Add `ci / gate-verdict` as a required status check while keeping `validation / lint` and `af task report`.
   - **Step 4b:** Confirm `ci / gate-verdict` reports green and satisfies ruleset `27267583` on a live PR (and on a `merge_group` if Merge Queue is enabled in D2).
   - **Step 4c:** Remove legacy `validation / lint` and `af task report` from ruleset `27267583` so `ci / gate-verdict` is the single canonical required check.
5. [ ] *(Per D2 decision):* Update GitHub Ruleset `23766499` (`main-protect`) to enable Merge Queue (`merge_method: merge`) + repo setting `allow_auto_merge: true` (or configure fast-forward release branch), and remove the retired `DeployKey (always)` bypass.

**Stage 2 emergency rollback (exact order — restore legacy checks FIRST):**
1. Add `validation / lint` and `af task report` back to Ruleset `27267583` (`main-release-base-safety`).
2. Remove `ci / gate-verdict` from Ruleset `27267583`.
3. Set `AF_ENABLE_CANONICAL_VERDICT=false` and (if needed) `AF_ENABLE_PIN_FAST_PATH=false`.
4. Re-run or synchronize an open PR to confirm legacy protection passes. Note: setting `AF_ENABLE_PIN_FAST_PATH=false` routes Pin PRs back to full CI while **retaining unconditional published-asset reconciliation** in `scripts/af-pin.py`.

### Stage 3A — Durable Release Queue & Exact-SHA Attestation Reuse for RC Channel (`AF_ENABLE_DURABLE_RELEASE_QUEUE=true`, `AF_ENABLE_EXACT_SHA_REUSE=true`, RC First)

1. [ ] Confirm `attest-release.yml` has issued valid `af.release-validation-attestation/1` statements in shadow mode across `>= 3` RC merges with `peeled_tag_sha == landed_sha == candidate_attestation.commit_sha`.
2. [ ] Set `AF_ENABLE_DURABLE_RELEASE_QUEUE=true` (enabling `refs/af-release/state` GraphQL `beforeOid` CAS queue, main/tag trigger deduplication, and `reconcile-release.yml`) and `AF_ENABLE_EXACT_SHA_REUSE=true`.
   - **Operational channel-gating note:** `AF_ENABLE_EXACT_SHA_REUSE` is a boolean repository variable in `scripts/resolve-release.sh`; therefore sequence `>= 3` RC releases before cutting a Stable release (or temporarily keep `AF_ENABLE_EXACT_SHA_REUSE=false` during any intervening Stable release until Stage 3A passes).
3. [ ] Observe `>= 3` consecutive RC releases verifying:
   - `release.yml` consumes immutable attested tarballs by `(run_id, artifact_id, sha256)` with zero duplicate compilation,
   - `sign-bundle` runs cleanly with `!cancelled()` skip-safe guards when `check` and `build` are skipped,
   - Duplicate `main` vs `tag` triggers deduplicate cleanly via `refs/af-release/state` (`duplicate_intent_trigger=true`),
   - Measured RC end-to-end latency stays within budget (`<= 20m` cap, respecting D1 RC Pin policy).

### Stage 3B — Exact-SHA Attestation Reuse for Stable Channel (Mandatory `qualify-exact-payload`)

1. [ ] Authorize cutting a Stable release with `AF_ENABLE_DURABLE_RELEASE_QUEUE=true` and `AF_ENABLE_EXACT_SHA_REUSE=true` active.
2. [ ] Verify on the first Stable release that:
   - `sign-bundle` creates/restores the single immutable signed bundle (`release-signed-$tag-$sha`, upload-once),
   - Unprivileged `qualify-exact-payload` **unconditionally executes** against the exact signed tarballs (`AF_TEST_BIN` + `AF_TEST_BIN_SHA256`) for all 3 targets (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin`),
   - `qualify-aggregate` verifies complete-set target-by-suite-by-shard coverage and exact `executable_sha256` parity before `publish` is permitted to run,
   - `publish` reconciles draft/published GitHub Release assets idempotently and hands off to downstream Pin PR without re-publishing on Pin failure.

**Stage 3 rollback:** Set `AF_ENABLE_EXACT_SHA_REUSE=false` (immediately restores full `validate.yml` + fresh `build` in `release.yml` on the next run) and, if queue/dedup issues occur, set `AF_ENABLE_DURABLE_RELEASE_QUEUE=false`.

---

## 4. Independent Rollback Switch Reference (All 7 Plan Switches + Durable Queue Switch)

| Repository Variable | Stage 0 | Cutover | Rollback | Fail-Closed Invariant Preserved on Rollback |
|---|---|---|---|---|
| `AF_ENABLE_EXACT_SHA_REUSE` | `false` | `true` (Stage 3A/3B) | `false` | Runs full `validate.yml` + fresh `build` in `release.yml`; Stable `qualify-exact-payload` remains mandatory. |
| `AF_ENABLE_DURABLE_RELEASE_QUEUE` | `false` | `true` (Stage 3A) | `false` | Disables `refs/af-release/state` CAS queue & `reconcile-release.yml` mutations while preserving single-executor concurrency and idempotent publish checks. |
| `AF_ENABLE_PIN_FAST_PATH` | `false` | `true` (Stage 2) | `false` | Routes Pin PRs to full CI; **never** disables cryptographic or published-release asset reconciliation in `af-pin.py`. |
| `AF_ENABLE_NEXTEST_ARCHIVE` | `false` | `true` (Stage 1) | `false` | Restores direct per-class `cargo nextest` execution; all test classes & quarantine rules preserved. |
| `AF_ENABLE_DEDICATED_MACOS` | `false` | `true` (Stage 1) | `false` | Routes macOS legs to hosted `macos-15`; **never** drops required macOS tests. |
| `AF_ENABLE_CANONICAL_VERDICT` | `shadow` | `true` (Stage 2) | `false` | Restore legacy ruleset checks (`validation / lint`, `af task report`) FIRST, then set `false`. |
| `AF_ENABLE_SCCACHE` | `true` | `true` | `false` | Runs direct `rustc` without `sccache` wrapper (`ci-rustc-wrapper.sh` bypasses immediately). |
| `AF_ENABLE_OFFLINE_MIRROR` | `true` | `true` | `false` | Falls back to standard Cargo registry fetch; signature mismatches always fail closed when enabled. |

---

## 5. Measurable Exit Gates & Statistical SLO Certification

Do **NOT** declare SLO certification from planning ceilings (`20.0m` RC cap / `38.0m` Stable
sum-of-caps) or Phase 0 historical approximations (`admission_to_pin_merged` is
`unobservable_historical` prior to `refs/af-release/state`). Certification requires directly
measured post-cutover cohorts collected via `scripts/ci-release-slo.py`:

| Exit Gate | Target / Threshold | Measurement & Statistical Discipline |
|---|---|---|
| **Security & Correctness** | `0` false-green verdicts, `0` unresolved orphan checks, `100%` byte/digest parity between qualified and published artifacts, `14/14` negative tests passing | Verified via `scripts/ci-negative-drills.py verify --mode worktree` + `reconcile-checks.yml` audit logs + `qualify-aggregate-receipt.json`. |
| **RC Latency** | Candidate-level **`p95 <= 20m`** (target `16.5m` with RC Pin / `14.0m` without RC Pin per D1) | Measured directly from durable `admitted_at` in `refs/af-release/state` to terminal state; failed, cancelled, abandoned, retried, and degraded-cache intents retained in denominator. |
| **Stable Latency** | Operating target **`30m`**, candidate-level **`p95 <= 35m`** (every `> 40m` breach reported and root-caused) | Measured directly on candidate-level Stable intents (NOT inferred from the `38m` sum-of-caps). |
| **macOS Admission** | **`p95 <= 30s`** queue wait (`started_at - created_at`) | Segmented by `macos-release` vs `macos-15` in `scripts/ci-release-slo.py`. |
| **Sustained First-Pass Reliability** | **`> 98%`** pre-retry first-pass reliability (95% one-sided binomial LCB) | Initial `30–50` post-cutover runs are **pilot evidence only** (`30/30` gives only `90.5%` 95% LCB). Continue qualification to **`>= 149` clean independent runs** (`149/149` -> `95%` one-sided Clopper-Pearson LCB `> 98.0%`), publishing sample sizes, channels, and CIs. |

---

## 6. Human Approval & Stage Sign-Off Ledger

| Stage | Scope | Approver (Human) | Date (UTC) | Evidence Artifact / Link | Decision (`APPROVED` / `HOLD` / `ROLLED BACK`) |
|---|---|---|---|---|---|
| **Pre-Cutover** | Owner Decisions `D1`–`D5` + `14/14` post-integration `worktree` drills + `#723` Linux 8-core benchmark | _Pending human review_ | — | — | `HOLD` |
| **Stage 0** | Phase 1 containment + 2-week `shadow` verdict + 10-release macOS parity | _Pending human review_ | — | — | `HOLD` |
| **Stage 1** | `AF_ENABLE_NEXTEST_ARCHIVE=true` (+ `AF_ENABLE_DEDICATED_MACOS=true` when provisioned) | _Pending human review_ | — | — | `HOLD` |
| **Stage 2** | `AF_ENABLE_PIN_FAST_PATH=true` + Ruleset `27267583`/`23766499` cutover (`AF_ENABLE_CANONICAL_VERDICT=true`) | _Pending human review_ | — | — | `HOLD` |
| **Stage 3A** | `AF_ENABLE_EXACT_SHA_REUSE=true` (RC channel) | _Pending human review_ | — | — | `HOLD` |
| **Stage 3B** | `AF_ENABLE_EXACT_SHA_REUSE=true` (Stable channel + mandatory `qualify-exact-payload`) | _Pending human review_ | — | — | `HOLD` |
| **Certification** | Post-cutover SLO qualification (`>= 149` clean runs, `LCB95 > 98%`, measured RC/Stable p95) | _Pending human review_ | — | — | `HOLD` |
