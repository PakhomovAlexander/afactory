# Phase 0 Baseline: CI & Release SLO Telemetry, AFL Failure Proof, Issue Register & Policy Audit

- **Repository:** `PakhomovAlexander/afactory`
- **Baseline commit:** `0ef15766092ecbb3fe1e8cf9e8e258f52ff90198` (`v0.16.0-rc.10`)
- **Observation date (UTC):** `2026-12-23T08:57:07Z`
- **Telemetry tool:** [`scripts/ci-release-slo.py`](../scripts/ci-release-slo.py) (`af.ci-release-slo/1`, tested by [`scripts/test-ci-release-slo.py`](../scripts/test-ci-release-slo.py))
- **Complete issue register:** [`docs/ci-issue-register.json`](ci-issue-register.json) (`af.ci-issue-register/1`)
- **Safety boundary:** All GitHub queries in Phase 0 were strictly read-only (`GET`). **No repository settings, rulesets, secrets, variables, GitHub App permissions, or runner groups were modified.**

---

## 1. Live Baseline SLO Telemetry (65 Authenticated Runs, 1,715 Jobs)

Collected via:

```bash
python3 -I scripts/ci-release-slo.py collect \
  --repo PakhomovAlexander/afactory --ci-limit 35 --release-limit 30 \
  --pr-limit 80 --release-count 20 --max-attempts 4 --output /tmp/phase0-raw.json
python3 -I scripts/ci-release-slo.py analyze \
  --input /tmp/phase0-raw.json --output /tmp/phase0-slo.json --markdown /tmp/phase0-slo.md
python3 -I scripts/ci-release-slo.py schema-check --input /tmp/phase0-slo.json
```

- **Corpus:** `65` authenticated workflow runs (`35` `CI`, `30` `Release`), `1,715` job records, `23` joined release intents (`19` RC, `4` Stable), `65` unique workflow head SHAs.
- **Collection completeness:** `fetch_errors=0` (fail-closed paginated collection), `omitted_attempts=44` across `3` extreme-retry runs (`50912443825` attempts `2–5`, `51026552139` attempts `2–3`, `51075502655` attempts `2–39`); runner minutes for those 3 runs are therefore explicit lower bounds.
- **Timestamp anomaly hygiene:** `skipped=235`, `invalid_negative_timestamp=119`, `missing_timestamp=0`, `in_progress=8`. All skipped and negative-delta GitHub timestamps (previously producing `-1m59s` / `-51m57s` artifacts) were isolated and excluded from measured duration percentiles.

### 1.1 Workflow Run Segments by Channel

| Channel | Runs | Completed | p50 Wall | p95 Wall | Max Wall | First-Pass Rate (95% One-Sided LCB) | Eventual Pass | Runner Min | Wasted Min | Wasted % |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `rc` | 10 | 10 | 3h 09m 26s | 11h 27m 45s | 16h 12m 00s | 1/10 (10.0%, LCB95=0.5%) | 7/10 (70.0%) | 7,108.4 | 5,543.4 | 78.0% |
| `pin_pr` | 4 | 3 | 5h 07m 30s | 15h 25m 32s | 16h 34m 12s | 0/4 (0.0%, LCB95=0.0%) | 1/3 (33.3%) | 2,468.7 | 2,226.4 | 90.2% |
| `ordinary_pr` | 27 | 27 | 30m 00s | 41m 26s | 41m 47s | 8/27 (29.6%, LCB95=15.7%) | 9/27 (33.3%) | 2,562.8 | 1,632.6 | 63.7% |
| `main_push` | 24 | 24 | 50m 40s | 1h 03m 00s | 3h 01m 51s | 19/24 (79.2%, LCB95=61.1%) | 19/24 (79.2%) | 3,707.9 | 916.2 | 24.7% |

*Wasted-minutes accounting rule:* On winning multi-attempt runs, only failed/cancelled/timed-out jobs and earlier attempts superseded by a later rerun of the same job are counted as wasted; winning executions (whether preserved from attempt 1 on partial rerun or passed on the final attempt) are excluded from waste. Post-merge Pin commits pushed to `main` are classified under `main_push` rather than `pin_pr`.

**Live extreme retry proof observed during audit:**
- `v0.16.0-rc.10` Release workflow run `51075502655` required **43 attempts** (confirmed directly in active cache keys `...-51075502655-43`).
- `v0.16.0-rc.10` PR CI run `51026552139` ran **7 attempts** before cancellation (`4h 10m`).
- `v0.16.0-rc.10` Pin PR `#1478` (`51262858177`) was stuck queued on **attempt 3** (`>2h 12m`) at audit time.
- `v0.16.0-rc.9` Pin PR CI run `50912443825` ran **9 attempts** (`5h 07m`, failed).
- `v0.16.0-rc.8` Release workflow run `50783880227` ran **5 attempts** (`2h 53m`).

### 1.2 Intent-Level Release Observations (`af.ci-release-intent-observation/1`)

> **Historical Observability Restriction (Astra Major `sha256:58f002f5`):** GitHub does not record a human-approval / automation-admission timestamp prior to Phase 2's durable release queue (`refs/af-release/state`). Accordingly, `admission_to_pin_merged` is explicitly classified as `unobservable_historical` for all Phase 0 intents, and historical reporting is restricted to reconstructible GitHub intervals (`pr_created_to_published`, `merge_to_published`, `published_to_pin_merged`). Abandoned (`v0.16.0-rc.1`–`rc.4`) and incomplete (`v0.16.0-rc.10` Pin PR `#1478` open) intents remain in the denominator (`denominator_included: true`) to prevent survivor bias. Post-cutover SLO certification requires directly measured post-cutover cohorts (`>=149` clean independent runs for 95% one-sided LCB `>98%`).

| Channel | Intents (in window) | Published | Pinned | First-Pass E2E (95% LCB) | PR -> Published p50 / p95 | Merge -> Published p50 / p95 | Published -> Pin Merged p50 / p95 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `rc` | 18 | 14 | 6 | 0/18 (0.0%, LCB95=0.0%) | 5h 35m 51s / 16h 29m 44s | 2h 52m 10s / 13h 01m 33s | 3h 44m 45s / 25h 58m 22s |
| `stable` | 3 | 3 | 1 | 0/3 (0.0%, LCB95=0.0%) | 2h 00m 09s / 2h 00m 09s | 1h 41m 31s / 1h 41m 31s | 1h 26m 16s / 1h 26m 16s |

*Note:* Older releases (`v0.15.3`, `v0.15.3-rc.*`) predate the 80-most-recently-updated PR window and have `N/A` PR/Pin intervals; recent in-window `v0.15.4` and `v0.16.0-rc.*` intents are detailed below:

| Release Tag | Channel | Intent Status | PR -> Published | Merge -> Published | Published -> Pin Merged | Runner Min (Wasted) |
|---|---|---|---:|---:|---:|---:|
| `v0.15.4` | `stable` | `completed_pinned` | 2h 00m 09s | 1h 41m 31s | 1h 26m 16s | *(older than run window)* |
| `v0.15.4-rc.1` | `rc` | `completed_pinned` | 5h 35m 51s | 1h 36m 06s | 12h 03m 30s | *(older than run window)* |
| `v0.16.0-rc.1`–`rc.4` | `rc` | `abandoned` (4 closed unmerged PRs) | N/A | N/A | N/A | *(censored in denominator)* |
| `v0.16.0-rc.5` | `rc` | `completed_pinned` | 6h 26m 07s | 5h 39m 43s | 2h 31m 09s | 1,147.4 (815.7) |
| `v0.16.0-rc.6` | `rc` | `completed_pinned` | 7h 37m 15s | 5h 09m 10s | 1h 05m 05s | 1,361.6 (1,051.9) |
| `v0.16.0-rc.7` | `rc` | `completed_pinned` | 4h 17m 51s | 49m 08s | 30h 36m 40s | 1,666.3 (1,043.6) |
| `v0.16.0-rc.8` | `rc` | `completed_pinned` | 3h 55m 49s | 2h 52m 10s | 1h 06m 43s | 1,304.0 (1,142.9) |
| `v0.16.0-rc.9` | `rc` | `completed_pinned` | 3h 46m 56s | 1h 25m 02s | 4h 58m 21s | 1,878.7 (1,692.1) |
| `v0.16.0-rc.10` | `rc` | `published_pin_pending` (PR `#1478` open) | 20h 17m 56s | 16h 10m 54s | N/A (censored) | 2,219.2 (2,023.6) |

### 1.3 Worker Pool Queue & Execution Breakdown

| Worker Type | Jobs | Measured | Skipped | Queue p50 / p95 | Wall p50 / p95 / Max | Runner Min |
|---|---:|---:|---:|---:|---:|---:|
| `github-hosted-linux` | 1,327 | 1,097 | 211 | 6s / 13m 44s | 5m 30s / 33m 57s / 3h 00m 03s | 10,269.8 |
| `github-hosted-macos` | 284 | 280 | 0 | **3s / 38m 56s** | 15m 01s / 52m 03s / 1h 25m 32s | 5,333.4 |
| `github-hosted-windows` | 54 | 54 | 0 | 2s / 3s | 4m 49s / 5m 13s / 5m 24s | 244.7 |
| `unknown` | 50 | 18 | 24 | 0s / 0s | 0s / 0s / 0s | 0.0 |

**Critical bottleneck finding:** `github-hosted-macos` runner acquisition (`started_at - created_at`) reached **`p95 = 38m 56s`** (and `runner_acquisition` max `53m 57s` across all jobs), exceeding the entire 20m RC end-to-end budget on queue wait alone.

### 1.4 Key Job Wall Times (Measured p50 / p95 / Max)

| Job Name | Samples | p50 | p95 | Max |
|---|---:|---:|---:|---:|
| `check / class perf (macos-latest)` | 9 | 54m 04s | 1h 24m 55s | 1h 25m 32s |
| `check / class perf (ubuntu-latest)` | 33 | 47m 43s | 1h 00m 47s | 1h 01m 08s |
| `check / base (macos-latest)` | 22 | 45m 32s | 59m 09s | 1h 00m 27s |
| `validation / base (macos-latest)` | 25 | 38m 29s | 56m 28s | 1h 02m 04s |
| `validation / class e2e (macos-latest)` | 25 | 35m 45s | 43m 32s | 47m 59s |
| `validation / base (ubuntu-latest)` | 53 | 25m 48s | 39m 17s | 40m 32s |
| `check / base (ubuntu-latest)` | 46 | 30m 13s | 38m 18s | 40m 48s |
| `validation / class e2e (ubuntu-latest)` | 53 | 21m 20s | 28m 02s | 29m 36s |
| `build aarch64-apple-darwin` | 22 | 13m 33s | 15m 59s | 16m 34s |
| `build aarch64-unknown-linux-musl` | 22 | 9m 34s | 12m 19s | 12m 21s |
| `build x86_64-unknown-linux-musl` | 22 | 9m 01s | 11m 16s | 11m 17s |
| `afl-native-reference / Offline reference (aarch64-apple-darwin)` | 54 | 3m 20s | 15m 01s | 15m 01s |
| `afl-native-reference / Offline reference (x86_64-unknown-linux-gnu)` | 54 | 6m 26s | 8m 00s | 8m 09s |
| `afl-native-reference / Qualify AFL native targets` | 53 | 1m 29s | 1m 49s | 1m 54s |
| `sign and publish` | 16 | 0s | 1m 29s | 1m 33s |
| `pin the release in .af/af.lock` | 14 | 0s | 32s | 33s |

---

## 2. Proven Root Cause: `Qualify AFL native targets` Failures in `rc.8`, `rc.9`, and `rc.10`

Phase 0 retrieved the verbatim job logs for `afl-native-reference / Qualify AFL native targets` across all six `rc.8`, `rc.9`, and `rc.10` CI and Pin CI runs. Every single run failed with the **exact same error on all four native targets** (`linux-gnu`, `linux-musl`, `aarch64-apple-darwin`, and `x86_64-pc-windows-msvc`):

| Run | Branch | Run ID (Attempt) | Job ID | Exact Verbatim Output |
|---|---|---|---|---|
| `rc.8` PR CI | `release/v0.16.0-rc.8` | `50773015282` (att 1) | `156684761000` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |
| `rc.8` Pin CI | `release/pin-v0.16.0-rc.8` | `50813578836` (att 1) | `156822686246` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |
| `rc.9` PR CI | `release/v0.16.0-rc.9` | `50869626103` (att 1) | `157016945323` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |
| `rc.9` Pin CI | `release/pin-v0.16.0-rc.9` | `50912443825` (att 1) | `157165529520` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |
| `rc.10` PR CI | `release/v0.16.0-rc.10` | `51026552139` (att 4) | `157644065654` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |
| `rc.10` Pin CI | `release/pin-v0.16.0-rc.10` | `51262858177` (att 1) | `158352424845` | `cross_os_claim_eligible=false` + all 4 targets: `bundle worker differs from locked artifact` (exit 1) |

### Verbatim Log Excerpt (`rc.8` PR CI job `156684761000` & `rc.9` PR CI job `157016945323`)

```text
2026-12-21T09:53:53.3849267Z    Compiling af-extension v0.16.0-rc.8 (/home/runner/work/afactory/afactory/crates/af-extension)
2026-12-21T09:54:26.8603555Z     Finished `dev` profile [unoptimized + debuginfo] target(s) in 1m 04s
2026-12-21T09:54:27.2312238Z cross_os_claim_eligible=false
2026-12-21T09:54:27.2312800Z x86_64-unknown-linux-gnu: bundle worker differs from locked artifact
2026-12-21T09:54:27.2313395Z x86_64-unknown-linux-musl: bundle worker differs from locked artifact
2026-12-21T09:54:27.2313960Z aarch64-apple-darwin: bundle worker differs from locked artifact
2026-12-21T09:54:27.2314519Z x86_64-pc-windows-msvc: bundle worker differs from locked artifact
2026-12-21T09:54:27.2399029Z ##[error]Process completed with exit code 1.
```

### Root-Cause Proof

1. Repository variable `AFL_REFERENCE_APPROVED_LOCK` was last updated on **`2026-12-19T19:31:44Z`** (between `v0.16.0-rc.7` attempt 1 failing at `19:27:08Z` and attempt 2 succeeding at `20:30:13Z`), pinning `closure_digest = sha256:27bca0350d07c7371e0d3aa6a9e0b0e4d1f28483a7b5bd128b15fe6808dc659e` built against workspace version `0.16.0-rc.7`.
2. Direct `git diff v0.16.0-rc.7..v0.16.0-rc.10 -- crates/af-connector crates/af-extension crates/af-process crates/af-redact docs/design/afl-v1/scenarios/ext/issue-sync-ref` is **completely empty** (zero bytes changed in the connector or its workspace crate dependencies).
3. However, `crates/af-connector/Cargo.toml:4` and `crates/af-extension/Cargo.toml:4` (plus `af-process` and `af-redact`) declare `version.workspace = true`. Therefore, every workspace release bump (`rc.7 -> rc.8 -> rc.9 -> rc.10`) changes `CARGO_PKG_VERSION` and Rust crate metadata hashes baked into the compiled worker binary on **all four targets** — including `x86_64-pc-windows-msvc` despite `/Brepro`.
4. **Phase 1 fix direction (never weakening independent lock approval):** Decouple the reference extension package/build inputs from unrelated workspace RC version bumps, add cross-platform deterministic build flags (`--remap-path-prefix`, stripped metadata variance), gate `afl-native-reference.yml` away from proven pin-only PRs, and retain explicit human-reviewed lock updates whenever `af-connector` / `af-extension` / `afl-ext.toml` genuinely changes.

---

## 3. Complete Zero-Truncation CI & Release Issue Register

Exported to [`docs/ci-issue-register.json`](ci-issue-register.json) (`af.ci-issue-register/1`) by scanning **all `867` non-PR issues** in `PakhomovAlexander/afactory` (`#1`–`#1476`, zero truncation):

- **Total repository non-PR issues scanned:** `867` (`352` open, `515` closed)
- **CI / release / test-reliability / infra issues registered:** **`535`** (`225` open, `310` closed) — **supersedes the earlier truncated `414`-issue estimate**
  - **Previously truncated range `#1`–`#581`:** `133` relevant issues recovered (including historical root-cause issues `#89` Linux CI cancellation flake, `#121` `ETXTBSY` binary spawn flake, `#134` writer-lease expiry under load, `#135` SIGINT orphan Worker, `#148` repeated Rust toolchain download, `#149` reflink flake, `#159` CAS temp-file race, `#161` clean-host prereqs, `#331` concurrent-load stress proofs, `#581` sandbox `ps` denial)
  - **Range `#582`–`#1476`:** `402` relevant issues registered (including every plan-cited issue `#654`, `#723`, `#729`, `#779`, `#915`, `#954`, `#1006`, `#1023`, `#1025`, `#1083`, `#1094`, `#1098`, `#1146`, `#1149`, `#1178`–`#1183`, `#1186`, `#1200`, `#1208`, `#1339`, `#1396`)

| Blocker | Total Issues | Open | Primary Scope |
|---|---:|---:|---|
| `B1` | 3 | 1 | Exact-SHA promotion, durable queue, GitHub App triggers (`#1094`) |
| `B2` | 42 | 19 | Matrix/archive sharding, macOS runner capacity & coverage |
| `B3` | 91 | 31 | Flake remediation, quarantine policy, offline isolation (`#89`, `#121`, `#331`, `#1023`, `#1083`) |
| `B4` | 23 | 19 | Partial-rerun attempt ledger & check reconciliation (`#954`, `#1200`) |
| `B5` | 24 | 10 | Cache LRU, `sccache` circuit breaker, offline mirror (`#148`, `#1146`, `#1149`) |
| `B6` | 19 | 10 | Disk/inode/RAM/linker admission & reaping (`#135`, `#654`, `#915`, `#1181`, `#1339`) |
| `B7` | 228 | 86 | Release contracts, Pin fast-path, signing/publish guards, AFL (`#45`, `#47`, `#1186`) |
| `B8` | 35 | 19 | Local/GHA worker environment & sandbox contracts (`#161`, `#581`, `#729`, `#779`) |
| `B9` | 70 | 30 | SLO telemetry, JUnit isolation, lease/nightly recovery, `#723` build plan (`#134`, `#1006`, `#1025`, `#1098`, `#1178`–`#1183`, `#1208`, `#1396`) |
| **Total** | **535** | **225** | Environment split: `local-worker=302`, `gha=128`, `macos=58`, `nightly=47` |

---

## 4. Policy, Ruleset, Merge Queue, RC Pin, Cache Cliff & Quota Audit Findings

### 4.1 Live Repository Settings & Rulesets (Read-Only API Audit)

| Control Surface | Observed Live State (`2026-12-23`) | Audit Finding & Impact on Implementation Plan |
|---|---|---|
| Repo visibility & merge modes | `visibility: public`, `allow_merge_commit: true`, `allow_squash_merge: true`, `allow_rebase_merge: true`, `allow_auto_merge: false`, `delete_branch_on_merge: false` | `merge_commit` is already allowed, but `scripts/dev-release.py:1377` hardcodes `--squash` (destroying exact-SHA identity) and `allow_auto_merge` is disabled. |
| Classic branch protection (`main`) | HTTP 404 (`Branch not protected`) | All protection is governed by Repository Rulesets below. |
| Ruleset `23766499` (`main-protect`, active on `refs/heads/main`) | Rules: `deletion`, `non_fast_forward`, `pull_request` (`required_approving_review_count: 0`, `allowed_merge_methods: [merge, squash, rebase]`, `require_extra_approval_for_unattributed_changes: true`). Bypass: `DeployKey (always)`, User `20556627` (`pull_request`). | **1) No `merge_queue` rule exists yet.** **2) Stale `DeployKey (always)` bypass is still active**, even though `ADR-2026-11-09` retired deploy-key pushes and called for operator removal. |
| Ruleset `27267583` (`main-release-base-safety`, active on `refs/heads/main`) | Rule: `required_status_checks` (`strict: false`) requiring ONLY `validation / lint` and `af task report` (`integration_id: 15368`). | **Important discrepancy vs plan assumptions:** `check (ubuntu-latest)` and `check (macos-latest)` are **not** required in GitHub rulesets (only checked by `scripts/dev-release.py:944-949`). Ruleset cutover to `ci / gate-verdict` will replace `validation / lint` + `af task report` directly (and tighten enforcement!). |
| Ruleset `26708866` (`af-performance-exclusive-writer`, active on `refs/heads/af-performance/**`) | Blocks creation/update/deletion/force-push except User `307031515` (`always`) and User `20556627` (`pull_request`). | Clean; unrelated to CI/release cutover, preserve untouched. |
| Repository Variables (`3` total) | `AFL_REFERENCE_APPROVED_LOCK` (updated `2026-12-19T19:31:44Z`), `AF_PERF_GNU_BUILD_IMAGE`, `AF_PERF_MUSL_BUILD_IMAGE`. | Zero `AF_ENABLE_*` rollback feature-flag variables exist yet; Phase 1–3 cutover requires owner provisioning. |
| Self-hosted runners & Environments | `runners: 0`, `environments: 0`. | No `macos-release` runner group or environment exists yet; all CI/release jobs currently contend on GitHub-hosted pools. |
| Actions Cache Usage | **`10,037,099,430` bytes (`9.35 GiB` / `10.04 GB`) across `13` active caches** | **LIVE CACHE CLIFF CONFIRMED:** Literally at GitHub's 10 GB cap! Individual `sccache-v2` entries on `refs/pull/1478/merge` (`1.95 GB`) and `refs/heads/main` run `51075502655-43` (`1.81 GB` + `1.52 GB`) confirm per-run-attempt key thrashing (`B5`). |
| Billing / macOS Quota API | `GET /users/PakhomovAlexander/settings/billing/actions` returned `HTTP 404` (requires `user` token scope). | **Owner confirmation required:** verify hosted macOS concurrency quota, monthly minute budget, and Apple Virtualization licensing for dedicated `macos-release` hosts. |

### 4.2 RC Pin Policy Analysis (Zero-Headroom SLO Decision Point)

- **Current binding behavior:** `ADR-0138`, `ADR-2026-11-09`, `.github/workflows/release.yml:301` (`if: needs.resolve.outputs.tag != ''`), and `scripts/af-pin.py:290-296` open and require a Pin PR for **every non-yanked release in `CHANGELOG.md` — both RCs and Stable**.
- **SLO impact:** Including RC Pin PRs inside the 20m RC cap yields `16.5m target / 20.0m cap` (**0.0m cap headroom**). Excluding RC Pin PRs (pinning Stable releases only, or keeping RC pinning asynchronous outside the RC SLO clock) yields `14.0m target / 17.0m cap` (**3.0m cap headroom**).
- **Decision required before Phase 2 cutover (see Section 5):** Owner must choose between (A) retaining RC Pin PRs (requiring B7 `pin-validate` <2.5m AND active Phase 2 Track A trimming to establish >=2m cap headroom), or (B) amending `ADR-0138`/`ADR-2026-11-09` so RCs are pinned asynchronously or only Stable releases open mandatory Pin PRs.

### 4.3 Release Target Scope Audit (Windows & Intel macOS)

Verified directly from `scripts/release_policy.py` (`build_matrix`, `package_emulator`, `QEMU`):
- **Published release archive targets (3):** `aarch64-apple-darwin`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`.
- **Intel macOS (`x86_64-apple-darwin`):** Not in release target matrix.
- **Windows (`x86_64-pc-windows-msvc`):** Not in release archive matrix; exercised exclusively by `.github/workflows/afl-native-reference.yml` (`Offline reference`).

### 4.4 Verified Code Citations (Correcting Astra Minor Finding `sha256:f0015a0f`)

Direct inspection at `0ef157660` corrects the earlier plan-draft citations and attribution precision:
- `Makefile:39-41`: `lint` runs **one** full-workspace all-targets Clippy invocation (`line 40`) plus **one** scoped diagnostic/calibration feature Clippy invocation (`-p af-runtime -p af --example perf-probe --bin af`, `line 41`) — not two full-workspace passes.
- `.github/actions/sccache-cache/action.yml:43`: Primary key appends `-${{ github.sha }}-${{ github.run_id }}-${{ github.run_attempt }}`.
- `.github/workflows/release.yml:100`: Passes undeclared `kind:` input to `.github/actions/cargo-cache` (which caches Cargo **registry inputs**, not compiled build artifacts; sharing a registry key does not by itself prove compiled-output recompilation — inferred workspace recompilation counts remain hypotheses pending Phase 3 `cargo --timings` and `sccache` hit-rate evidence).
- `.github/workflows/release.yml:206,223`: Installs `minisign` via `sudo apt-get install` twice in `publish`.
- `scripts/af-pin.py:273`: Raises `ValueError('a changed release pin requires ordinary signed validation')` under `--no-build`.
- `scripts/dev-release.py:1377`: Invokes `gh pr merge ... --squash --match-head-commit`.

---

## 5. Owner Sign-Off Checklist (Manual / Security-Sensitive Actions Deferred)

The following policy decisions and GitHub administrative actions are **explicitly deferred for human owner review and sign-off** (none were performed in Phase 0):

- [ ] **D1 — RC Pin Policy:** Choose whether RC releases continue opening mandatory Pin PRs (keeping `ADR-0138`/`ADR-2026-11-09` and requiring >=2m Track A trimming) or adopt an ADR amendment excluding RCs from synchronous Pin PRs / RC SLO clock.
- [ ] **D2 — SHA-Preserving Merge Mode & Merge Queue:** Confirm whether to enable GitHub Merge Queue (`merge_method: merge`) + `allow_auto_merge: true` on `main`, OR adopt the fast-forward-only protected release branch alternative (and confirm whether to remove the retired `DeployKey (always)` bypass from `main-protect` per `ADR-2026-11-09`).
- [ ] **D3 — Dedicated `macos-release` Capacity & Licensing:** Confirm Apple Silicon host provisioning (Option A: 3 hosts = 6 dedicated `macos-release` VMs vs Option B: 3 hosts with preemptive ephemeral reprovisioning; 2 VMs/host Apple virtualization license) and hosted macOS billing/concurrency quota.
- [ ] **D4 — Target Scope Confirmation:** Confirm `x86_64-apple-darwin` (Intel macOS) and `x86_64-pc-windows-msvc` remain out of release archive scope (Windows remaining AFL-reference-only).
- [ ] **D5 — GitHub App & Rollback Variables (Phase 1–3):** Authorize provisioning of the single-repo least-privilege GitHub App (replacing `RELEASE_PIN_TOKEN` PAT) and `AF_ENABLE_*` repository rollback variables when entering Phase 1/2.
