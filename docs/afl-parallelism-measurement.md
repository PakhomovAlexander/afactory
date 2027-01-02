# AFL Parallelism and Scheduling-Limit Measurement (Internal Qualification)

> **Scope:** Internal qualification harness and methodology (`af-parallelism-measurement/1`).
> This document defines how AFactory verifies concurrent execution and scheduling limits
> on an installed `af` binary. It makes **no public performance claim** and **explicitly
> prohibits speedup inference**. Any public performance statement requires a separate
> supported measurement under the Performance Laboratory ([`docs/architecture.md`](architecture.md)).

## Purpose

Declaring multiple agents or a concurrency limit in an AFL workflow (`for_each ... with (max_items: 3, parallel: N)` or `parallel(max_concurrency: N)`) does not by itself establish that the installed `af` engine executes jobs simultaneously or enforces configured capacity bounds. The offline simulator (`af lang test`, `crates/afl-sim`) validates language semantics under virtual time, whereas release qualification must verify actual scheduling behavior on the installed `af` engine (`crates/afl-engine`).

`scripts/measure-afl-parallelism.py` implements the repeatable installed-engine measurement harness (`af-parallelism-measurement/1`).

## Measurement Architecture

### Single-Process Monotonic Clock Observer

All job start and end timestamps are recorded by a single localhost HTTP observer (`MonotonicObserverServer`) running inside the harness process and stamped under a single lock with `time.monotonic_ns()`.

- **Zero cross-host clock drift:** Every interval carries the same `clock_id` and `clock_type = "python.time.monotonic_ns"`.
- **Fail-closed clock checks:** Mixed/unsynchronized `clock_id` values, non-monotonic timestamps (`end_ns < start_ns`), wall-clock timestamps, or missing job observations mark the trial **`INCONCLUSIVE`** (exit code `2`), never `PASS`.
- **No external network or paid spend:** The harness creates an isolated private temporary `$HOME` and `$XDG_*` sandbox, enrolls a local `codex-subscription` stub executable via `af worker enroll-provider --local --skip-probe`, and issues a local `af auth grant --providers codex-subscription --tokens unlimited --mode read-only` inside that sandbox. No developer `$HOME`, historical Store, real credentials, or external LLM providers are touched.

### Controlled Trials

| Case | AFL Construct | Limit | Pair Barrier | Required Acceptance Invariants |
|---|---|---:|---|---|
| `limit_2_for_each` | `for_each ... with (max_items: 3, parallel: 2)` | `2` | Enabled (bounded timeout) | All 3 jobs observed on one monotonic clock; first pair strictly overlaps (`max(s1, s2) < min(e1, e2)`); `peak_concurrency == 2`; `job3.start_ns >= min(e1, e2)`; deterministic join order `["job-1", "job-2", "job-3"]`; exact accounting (`run_id`, `pin_digest`, `attempts >= 3`, `tokens > 0`); zero leaked PIDs or temp files. |
| `limit_2_parallel` | `parallel(max_concurrency: 2, fail_fast: false)` | `2` | Enabled (bounded timeout) | Same strict invariants as `limit_2_for_each` for the `parallel(...)` block construct. |
| `limit_1_for_each` | `for_each ... with (max_items: 3, parallel: 1)` | `1` | **Disabled** (deadlock-free) | All 3 jobs observed; `peak_concurrency == 1`; zero pairwise overlap (`max(si, sj) >= min(ei, ej)` for all pairs); deterministic join order; exact accounting; zero leaked PIDs or temp files. |
| `sequential_control` | Three explicit sequential `agent.run` steps | `1` | **Disabled** | Control baseline proving the observer and stub report `peak_concurrency == 1`, zero overlap, deterministic output order, exact accounting, and clean teardown. |
| `timeout_propagation` | `for_each(..., parallel: 2)` with `timeout: 2s` | `2` | Disabled | Hung `job-2` (sleeping 12s with a child `sleep 30` in its process group) is terminated well below the hung sleep bound, `af` exits non-zero without emitting a successful join output, and zero worker/descendant PIDs or attempt scratch directories leak. |
| `error_propagation` | `for_each(..., parallel: 2)` with failing `job-2` | `2` | Disabled | Deterministic failure in `job-2` propagates truthfully (`exit_code != 0`, no successful join output), `runs.sqlite` remains intact, and zero PIDs or scratch files leak. |
| `cancellation_and_cleanup` | `for_each(..., parallel: 2)` interrupted by `SIGTERM` | `2` | Disabled | After observer confirms `job-1` and its child process are active, `SIGTERM` stops `af` within the bounded shutdown window (`exit_code != 0`), reaps both worker and descendant PIDs, removes attempt scratch directories, and preserves `runs.sqlite` (`PRAGMA integrity_check == "ok"`). |

### Bounded Pair Barrier Mechanics (Limit 2)

At `limit = 2`, the observer holds arrival #1 on a bounded `threading.Condition` (`--barrier-timeout-ms`, default `2500` ms) until arrival #2 starts:

- **On a concurrent engine:** Arrival #2 releases arrival #1 immediately (`barrier_satisfied = true`). Arrival #1 holds for `--overlap-hold-ms` (default `100` ms) while arrival #2 holds for `--slot-hold-ms` (default `250` ms). Arrival #1 finishes first while arrival #2 remains active, proving strict monotonic overlap and releasing one slot so job 3 can launch strictly after `min(end1, end2)` without exceeding `peak_concurrency == 2`.
- **On a sequential engine:** Arrival #2 never starts while arrival #1 is running, so the bounded barrier expires cleanly after `--barrier-timeout-ms` (`barrier_timed_out = true`, `barrier_exhausted = true`), avoiding deadlock. All three jobs complete sequentially, all three intervals are captured, and the evaluator fails closed with `FAIL` (`limit_2_peak_below_expected:1<2`, `limit_2_first_pair_no_overlap`).

## Exact Interval & Concurrency Semantics

- **Strict pairwise overlap:** Intervals `[s_a, e_a]` and `[s_b, e_b]` strictly overlap iff `max(s_a, s_b) < min(e_a, e_b)`. Touching endpoints (`e_a == s_b`) represent sequential handoff with `overlap_ns == 0`.
- **Peak concurrency:** Computed via half-open sweep-line over exact integer nanosecond endpoints, sorting end events (`-1`) before start events (`+1`) at identical timestamps so sequential handoffs do not inflate peak concurrency.
- **No speedup inference:** The schema validator (`validate_measurement_document`) requires `policy.speedup_inference_prohibited == true`, `policy.public_performance_claim == false`, and rejects any key containing `speedup`/`speed_up` (outside `$.policy.speedup_inference_prohibited`) or throughput/efficiency labels (`efficiency`, `throughput_gain`, `x_faster`, etc.).
- **Structured budgets & accounting:** Every case record includes a structured `budgets` object (`workflow_max_wall`, `workflow_max_active_wall`, `workflow_max_cost_usd`, `step_timeout_s`, `step_retries`, `context_max_tokens`, provider token caps, and grant budget mode), `accounting` (`run_id`, `pin_digest`, `attempts`, `tokens`), `cleanup_check`, and `sqlite_integrity_ok`.
- **Fail-closed offline re-evaluation (`--evaluate`):** `--evaluate` never trusts precomputed verdicts; it recomputes every known case directly from raw `observations` and `observer.clock_id`, rejects unknown cases, tampered metrics/verdicts, missing observations/budgets, and malformed JSON (exit `2` with structured JSON error, zero traceback), and unconditionally enforces default path/secret/email redaction checks (`/Users/...`, `/home/...`, `/var/folders/...`, tokens, private keys, emails).
- **Redaction:** Local host paths (`$HOME`, scratch root, and `af` binary path) are scrubbed to `<home>`, `<scratch>`, and `<af-binary>` before serialization and checked by both default regex scans and explicit substring scans.

## Exit Codes and Verdicts

| Overall Verdict | Exit Code | Meaning |
|---|---:|---|
| `PASS` | `0` | Every executed case met all acceptance criteria with complete single-clock observations and clean teardown. |
| `FAIL` | `1` | Observations were valid and complete, but one or more scheduling, limit, propagation, ordering, accounting, or cleanup assertions failed. |
| `INCONCLUSIVE` | `2` | Unsynchronized/mixed clocks, non-monotonic timestamps, missing observations, or schema validation failure prevented a valid measurement. |

## Usage

Run the full installed-engine measurement suite against a compiled or installed `af` binary:

```sh
python3 -I -B scripts/measure-afl-parallelism.py \
  --af /path/to/af \
  --source-sha "$(git rev-parse HEAD)" \
  --pretty \
  --out /tmp/afl-parallelism-report.json
```

Validate and recompute an existing measurement artifact offline (exits `0` for valid `PASS`, `1` for valid `FAIL`, `2` for `INCONCLUSIVE`, tampered verdict/metrics, redaction/policy violation, or malformed JSON):

```sh
python3 -I -B scripts/measure-afl-parallelism.py --evaluate /tmp/afl-parallelism-report.json
```

Run the unit and adversarial negative-control test suite:

```sh
python3 -I -B scripts/test-measure-afl-parallelism.py -v
```

## Qualification & Candidate Replay Notes

- Passing offline simulation tests (such as `crates/af/tests/it/lang_cli.rs::for_each_parallel_honors_capacity_and_joins_before_followup`) does **not** substitute for running `scripts/measure-afl-parallelism.py` against the installed `af` binary.
- Release candidate qualification replays this harness against the frozen candidate build and archives the redacted `af-parallelism-measurement/1` JSON output alongside raw intervals, limits, budgets, run identities, and cleanup checks.
