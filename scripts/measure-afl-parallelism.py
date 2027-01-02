#!/usr/bin/env python3
"""Deterministic installed-engine AFL parallelism and scheduling-limit harness.

Measures controlled multi-job workflows on a real installed `af` binary using a
single-process monotonic clock observer (`time.monotonic_ns()`). Runs zero paid
LLM requests by enrolling an isolated local stub provider inside a private
temporary `$HOME` / `$XDG_*` sandbox.

Contract (`af-parallelism-measurement/1`):
  - Limit 2 (`for_each(..., parallel: 2)` and `parallel(max_concurrency: 2)`):
    holds the first pair at a bounded barrier until both are simultaneously
    active, releases one slot so job 3 runs after capacity frees, and requires:
      * strict overlap of the first pair: max(start1, start2) < min(end1, end2)
      * peak_concurrency == 2 (never > 2, never < 2)
      * job 3 waits for capacity: start3 >= min(end1, end2)
      * deterministic join output ordering, accounting, and zero leaked children
  - Limit 1 (`for_each(..., parallel: 1)`):
    disables the pair barrier so it cannot deadlock and requires:
      * peak_concurrency == 1
      * zero pairwise overlap across all 3 jobs
      * deterministic join output ordering, accounting, and zero leaked children
  - Control cases:
      * sequential_control: 3 explicit sequential steps
      * timeout_propagation: step timeout terminates process group & fails truthfully
      * error_propagation: failing job propagates error truthfully & verifies cleanup
      * cancellation_and_cleanup: SIGTERM terminates active worker + descendant & preserves SQLite
  - Fail-closed rules:
      * Unsynchronized/mixed clock IDs or non-monotonic timestamps (end < start) -> INCONCLUSIVE
      * Missing observations (e.g., 2 of 3 jobs observed) -> INCONCLUSIVE
      * Peak > configured limit or limit-2 zero overlap -> FAIL
      * Speedup inference is explicitly prohibited; raw monotonic intervals only.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import re
import shlex
import signal
import socketserver
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
import uuid

sys.dont_write_bytecode = True

SCHEMA_VERSION = "af-parallelism-measurement/1"
CLOCK_TYPE = "python.time.monotonic_ns"
DEFAULT_JOBS = ("job-1", "job-2", "job-3")
CASE_ORDER = (
    "limit_2_for_each",
    "limit_2_parallel",
    "limit_1_for_each",
    "sequential_control",
    "timeout_propagation",
    "error_propagation",
    "cancellation_and_cleanup",
)
FORBIDDEN_SPEEDUP_KEYS = frozenset(
    {
        "speedup",
        "speedup_ratio",
        "parallel_speedup",
        "speedup_factor",
        "efficiency",
        "parallel_efficiency",
        "throughput_gain",
        "x_faster",
        "wall_speedup",
    }
)

VERDICT_PASS = "PASS"
VERDICT_FAIL = "FAIL"
VERDICT_INCONCLUSIVE = "INCONCLUSIVE"


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(65536), b""):
            h.update(chunk)
    return f"sha256:{h.hexdigest()}"


def _is_strict_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def validate_observations(
    observations: Any,
    expected_jobs: list[str] | tuple[str, ...],
    expected_clock_id: str | None = None,
    *,
    allow_unended_jobs: set[str] | frozenset[str] = frozenset(),
    require_all_expected: bool = True,
) -> dict[str, Any]:
    """Validate raw monotonic interval records fail-closed.

    Returns a dict with keys:
      - ok: bool
      - reasons: list[str]
      - clock_ids: list[str]
      - complete_intervals: list[dict]
      - started_jobs: list[str]
      - missing_jobs: list[str]
    """
    reasons: list[str] = []
    clock_ids: set[str] = set()
    complete_intervals: list[dict[str, Any]] = []
    started_jobs: list[str] = []
    seen_jobs: set[str] = set()
    expected_list = list(expected_jobs)
    expected_set = set(expected_list)

    if not isinstance(observations, list):
        return {
            "ok": False,
            "reasons": ["observations_not_a_list"],
            "clock_ids": [],
            "complete_intervals": [],
            "started_jobs": [],
            "missing_jobs": expected_list,
        }

    for idx, obs in enumerate(observations):
        if not isinstance(obs, dict):
            reasons.append(f"observation_{idx}_not_object")
            continue
        job_id = obs.get("job_id")
        if not isinstance(job_id, str) or not job_id:
            reasons.append(f"observation_{idx}_invalid_job_id")
            continue
        if job_id in seen_jobs:
            reasons.append(f"duplicate_job_observation:{job_id}")
            continue
        seen_jobs.add(job_id)
        started_jobs.append(job_id)

        clock_id = obs.get("clock_id")
        clock_type = obs.get("clock_type")
        if not isinstance(clock_id, str) or not clock_id:
            reasons.append(f"missing_clock_id:{job_id}")
        else:
            clock_ids.add(clock_id)
        if clock_type != CLOCK_TYPE:
            reasons.append(f"invalid_clock_type:{job_id}")

        start_ns = obs.get("start_ns")
        end_ns = obs.get("end_ns")
        if not _is_strict_int(start_ns) or start_ns < 0:
            reasons.append(f"invalid_start_ns:{job_id}")
            continue

        if end_ns is None:
            if job_id not in allow_unended_jobs:
                reasons.append(f"missing_end_ns:{job_id}")
            continue

        if not _is_strict_int(end_ns) or end_ns < 0:
            reasons.append(f"invalid_end_ns:{job_id}")
            continue

        if end_ns < start_ns:
            reasons.append(f"non_monotonic_timestamp:{job_id}")
            continue

        duration_ns = obs.get("duration_ns")
        if duration_ns is not None:
            if not _is_strict_int(duration_ns) or duration_ns != end_ns - start_ns:
                reasons.append(f"inconsistent_duration_ns:{job_id}")
                continue

        if expected_set and job_id not in expected_set:
            reasons.append(f"unexpected_job_observation:{job_id}")

        complete_intervals.append(
            {
                "job_id": job_id,
                "clock_id": clock_id,
                "clock_type": clock_type,
                "start_ns": start_ns,
                "end_ns": end_ns,
                "duration_ns": end_ns - start_ns,
            }
        )

    if len(clock_ids) > 1:
        reasons.append("unsynchronized_or_mixed_clock_sources")
    if expected_clock_id is not None and clock_ids and clock_ids != {expected_clock_id}:
        reasons.append("clock_id_mismatch_with_observer")

    complete_ids = {item["job_id"] for item in complete_intervals}
    missing_jobs = [
        job
        for job in expected_list
        if job not in complete_ids and not (job in allow_unended_jobs and job in seen_jobs)
    ]
    if require_all_expected and missing_jobs:
        reasons.append(f"missing_job_observation:{','.join(missing_jobs)}")

    return {
        "ok": len(reasons) == 0,
        "reasons": reasons,
        "clock_ids": sorted(clock_ids),
        "complete_intervals": complete_intervals,
        "started_jobs": started_jobs,
        "missing_jobs": missing_jobs,
    }


def compute_pairwise_overlaps(intervals: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Compute exact pairwise interval overlap statistics in integer nanoseconds."""
    ordered = sorted(intervals, key=lambda item: (item["start_ns"], item["job_id"]))
    pairs: list[dict[str, Any]] = []
    for i in range(len(ordered)):
        a = ordered[i]
        for j in range(i + 1, len(ordered)):
            b = ordered[j]
            overlap_start = max(a["start_ns"], b["start_ns"])
            overlap_end = min(a["end_ns"], b["end_ns"])
            strict_overlap = overlap_start < overlap_end
            overlap_ns = max(0, overlap_end - overlap_start)
            pairs.append(
                {
                    "job_a": a["job_id"],
                    "job_b": b["job_id"],
                    "strict_overlap": strict_overlap,
                    "overlap_ns": overlap_ns,
                }
            )
    return pairs


def compute_peak_concurrency(intervals: list[dict[str, Any]]) -> int:
    """Compute exact peak simultaneous active intervals using half-open [start, end).

    Touching endpoints (`a.end_ns == b.start_ns`) are sequential handoffs, NOT
    simultaneous concurrency, so end events (-1) sort before start events (+1).
    """
    if not intervals:
        return 0
    events: list[tuple[int, int]] = []
    zero_points: list[int] = []
    positive_intervals: list[tuple[int, int]] = []
    for item in intervals:
        start_ns = item["start_ns"]
        end_ns = item["end_ns"]
        if end_ns < start_ns:
            raise ValueError(f"non-monotonic interval for {item.get('job_id')}: {end_ns} < {start_ns}")
        if start_ns == end_ns:
            zero_points.append(start_ns)
        else:
            positive_intervals.append((start_ns, end_ns))
            events.append((start_ns, 1))
            events.append((end_ns, -1))

    events.sort(key=lambda pair: (pair[0], pair[1]))
    active = 0
    peak = 0
    for _, delta in events:
        active += delta
        if active > peak:
            peak = active

    if zero_points:
        counts_by_t: dict[int, int] = {}
        for t in zero_points:
            counts_by_t[t] = counts_by_t.get(t, 0) + 1
        for t, count_at_t in counts_by_t.items():
            strictly_spanning = sum(1 for s, e in positive_intervals if s < t < e)
            peak = max(peak, strictly_spanning + count_at_t)

    return peak


def evaluate_cleanup_hygiene(cleanup_check: Any) -> tuple[bool, list[str]]:
    """Fail-closed verification that zero child processes or temp files leaked."""
    reasons: list[str] = []
    if not isinstance(cleanup_check, dict) or cleanup_check.get("checked") is not True:
        return False, ["cleanup_hygiene_unchecked"]
    leaked_pids = cleanup_check.get("leaked_pids")
    leaked_temp_paths = cleanup_check.get("leaked_temp_paths")
    if not isinstance(leaked_pids, list):
        reasons.append("cleanup_leaked_pids_invalid")
    elif leaked_pids:
        reasons.append(f"leaked_child_processes:{','.join(str(p) for p in leaked_pids)}")
    if not isinstance(leaked_temp_paths, list):
        reasons.append("cleanup_leaked_temp_paths_invalid")
    elif leaked_temp_paths:
        reasons.append(f"leaked_temp_files:{len(leaked_temp_paths)}")
    return len(reasons) == 0, reasons


def _check_accounting(
    accounting: Any,
    min_attempts: int,
    *,
    require_tokens: bool = True,
) -> list[str]:
    reasons: list[str] = []
    if not isinstance(accounting, dict):
        return ["missing_accounting"]
    run_id = accounting.get("run_id")
    if not isinstance(run_id, str) or not run_id:
        reasons.append("missing_run_id")
    pin_digest = accounting.get("pin_digest")
    if not isinstance(pin_digest, str) or not pin_digest.startswith("sha256:"):
        reasons.append("missing_pin_digest")
    attempts = accounting.get("attempts")
    if not _is_strict_int(attempts) or attempts < min_attempts:
        reasons.append(f"insufficient_recorded_attempts:{attempts}<{min_attempts}")
    if require_tokens:
        tokens = accounting.get("tokens")
        if not _is_strict_int(tokens) or tokens <= 0:
            reasons.append(f"missing_or_zero_recorded_tokens:{tokens}")
    return reasons


def _check_budgets(budgets: Any) -> list[str]:
    reasons: list[str] = []
    if not isinstance(budgets, dict):
        return ["missing_budgets"]
    for str_key in ("workflow_max_wall", "workflow_max_active_wall", "grant_mode"):
        val = budgets.get(str_key)
        if not isinstance(val, str) or not val:
            reasons.append(f"invalid_budget_field:{str_key}")
    for nonneg_int_key in ("workflow_max_cost_usd", "step_retries"):
        val = budgets.get(nonneg_int_key)
        if not _is_strict_int(val) or val < 0:
            reasons.append(f"invalid_budget_field:{nonneg_int_key}")
    for pos_int_key in (
        "step_timeout_s",
        "context_max_tokens",
        "provider_max_input_tokens",
        "provider_max_output_tokens",
    ):
        val = budgets.get(pos_int_key)
        if not _is_strict_int(val) or val <= 0:
            reasons.append(f"invalid_budget_field:{pos_int_key}")
    grant_budget = budgets.get("grant_token_budget")
    if not (
        (isinstance(grant_budget, str) and bool(grant_budget))
        or (_is_strict_int(grant_budget) and grant_budget > 0)
    ):
        reasons.append("invalid_budget_field:grant_token_budget")
    return reasons


def _make_budgets(step_timeout_s: int) -> dict[str, Any]:
    return {
        "workflow_max_wall": "5m",
        "workflow_max_active_wall": "5m",
        "workflow_max_cost_usd": 1,
        "step_timeout_s": step_timeout_s,
        "step_retries": 0,
        "context_max_tokens": 512,
        "provider_max_input_tokens": 4096,
        "provider_max_output_tokens": 1024,
        "provider_max_attempt_cost_usd": 0.0,
        "grant_mode": "read-only",
        "grant_token_budget": "unlimited",
        "grant_budget_enforcement": "unlimited",
    }


def evaluate_limit_2_case(case: dict[str, Any]) -> dict[str, Any]:
    """Evaluate a 3-job concurrency=2 trial fail-closed."""
    raw_expected = case.get("expected_jobs", DEFAULT_JOBS)
    if (
        not isinstance(raw_expected, (list, tuple))
        or len(raw_expected) != 3
        or not all(isinstance(j, str) and bool(j) for j in raw_expected)
    ):
        return {
            "verdict": VERDICT_INCONCLUSIVE,
            "reasons": [
                f"expected_three_jobs_for_limit_2:{len(raw_expected) if isinstance(raw_expected, (list, tuple)) else type(raw_expected).__name__}"
            ],
            "peak_concurrency": None,
            "first_pair_overlapped": None,
            "first_pair_overlap_ns": None,
            "third_waited_for_capacity": None,
            "third_wait_gap_ns": None,
            "pairwise_overlaps": [],
        }
    expected_jobs = list(raw_expected)
    configured_limit = case.get("configured_limit", 2)
    validation = validate_observations(
        case.get("observations"),
        expected_jobs,
        expected_clock_id=case.get("expected_clock_id"),
    )
    if not validation["ok"] or len(validation["complete_intervals"]) != 3:
        reasons_inc = list(validation["reasons"])
        if len(validation["complete_intervals"]) != 3 and not reasons_inc:
            reasons_inc.append(f"expected_three_complete_intervals:{len(validation['complete_intervals'])}")
        return {
            "verdict": VERDICT_INCONCLUSIVE,
            "reasons": reasons_inc,
            "peak_concurrency": None,
            "first_pair_overlapped": None,
            "first_pair_overlap_ns": None,
            "third_waited_for_capacity": None,
            "third_wait_gap_ns": None,
            "pairwise_overlaps": [],
        }

    intervals = sorted(
        validation["complete_intervals"],
        key=lambda item: (item["start_ns"], item["job_id"]),
    )
    peak = compute_peak_concurrency(intervals)
    pairs = compute_pairwise_overlaps(intervals)

    first, second, third = intervals[0], intervals[1], intervals[2]
    first_pair_start = max(first["start_ns"], second["start_ns"])
    first_pair_end = min(first["end_ns"], second["end_ns"])
    first_pair_overlapped = first_pair_start < first_pair_end
    first_pair_overlap_ns = max(0, first_pair_end - first_pair_start)
    third_wait_gap_ns = third["start_ns"] - first_pair_end
    third_waited = third["start_ns"] >= first_pair_end

    reasons: list[str] = []
    if not _is_strict_int(configured_limit) or configured_limit != 2:
        reasons.append(f"unexpected_configured_limit:{configured_limit}")
    if case.get("barrier_enabled") is not True:
        reasons.append("pair_barrier_must_be_enabled_at_limit_2")
    exit_code = case.get("exit_code")
    if not _is_strict_int(exit_code) or exit_code != 0:
        reasons.append(f"nonzero_exit_code:{exit_code}")
    if case.get("run_status") != "succeeded":
        reasons.append(f"run_not_succeeded:{case.get('run_status')}")
    if peak > 2:
        reasons.append(f"peak_exceeded_configured_limit:{peak}>2")
    elif peak < 2:
        reasons.append(f"limit_2_peak_below_expected:{peak}<2")
    if not first_pair_overlapped:
        reasons.append("limit_2_first_pair_no_overlap")
    if not third_waited:
        reasons.append("limit_2_third_job_did_not_wait_for_capacity")

    actual_order = case.get("join_output_order")
    if actual_order != expected_jobs:
        reasons.append(f"join_output_order_mismatch:{actual_order}!={expected_jobs}")

    cleanup_ok, cleanup_reasons = evaluate_cleanup_hygiene(case.get("cleanup_check"))
    if not cleanup_ok:
        reasons.extend(cleanup_reasons)

    reasons.extend(_check_accounting(case.get("accounting"), len(expected_jobs)))

    return {
        "verdict": VERDICT_PASS if not reasons else VERDICT_FAIL,
        "reasons": reasons,
        "peak_concurrency": peak,
        "first_pair_jobs": [first["job_id"], second["job_id"]],
        "third_job": third["job_id"],
        "first_pair_overlapped": first_pair_overlapped,
        "first_pair_overlap_ns": first_pair_overlap_ns,
        "first_pair_min_end_ns": first_pair_end,
        "third_start_ns": third["start_ns"],
        "third_waited_for_capacity": third_waited,
        "third_wait_gap_ns": third_wait_gap_ns,
        "pairwise_overlaps": pairs,
    }


def evaluate_limit_1_case(case: dict[str, Any]) -> dict[str, Any]:
    """Evaluate a 3-job concurrency=1 or sequential control trial fail-closed."""
    raw_expected = case.get("expected_jobs", DEFAULT_JOBS)
    if (
        not isinstance(raw_expected, (list, tuple))
        or len(raw_expected) != 3
        or not all(isinstance(j, str) and bool(j) for j in raw_expected)
    ):
        return {
            "verdict": VERDICT_INCONCLUSIVE,
            "reasons": [
                f"expected_three_jobs_for_limit_1:{len(raw_expected) if isinstance(raw_expected, (list, tuple)) else type(raw_expected).__name__}"
            ],
            "peak_concurrency": None,
            "any_overlap": None,
            "pairwise_overlaps": [],
        }
    expected_jobs = list(raw_expected)
    configured_limit = case.get("configured_limit", 1)
    validation = validate_observations(
        case.get("observations"),
        expected_jobs,
        expected_clock_id=case.get("expected_clock_id"),
    )
    if not validation["ok"] or len(validation["complete_intervals"]) != 3:
        reasons_inc = list(validation["reasons"])
        if len(validation["complete_intervals"]) != 3 and not reasons_inc:
            reasons_inc.append(f"expected_three_complete_intervals:{len(validation['complete_intervals'])}")
        return {
            "verdict": VERDICT_INCONCLUSIVE,
            "reasons": reasons_inc,
            "peak_concurrency": None,
            "any_overlap": None,
            "pairwise_overlaps": [],
        }

    intervals = sorted(
        validation["complete_intervals"],
        key=lambda item: (item["start_ns"], item["job_id"]),
    )
    peak = compute_peak_concurrency(intervals)
    pairs = compute_pairwise_overlaps(intervals)
    any_overlap = any(pair["strict_overlap"] for pair in pairs)

    reasons: list[str] = []
    if not _is_strict_int(configured_limit) or configured_limit != 1:
        reasons.append(f"unexpected_configured_limit:{configured_limit}")
    if case.get("barrier_enabled") is not False:
        reasons.append("pair_barrier_must_be_disabled_at_limit_1")
    exit_code = case.get("exit_code")
    if not _is_strict_int(exit_code) or exit_code != 0:
        reasons.append(f"nonzero_exit_code:{exit_code}")
    if case.get("run_status") != "succeeded":
        reasons.append(f"run_not_succeeded:{case.get('run_status')}")
    if peak > 1:
        reasons.append(f"peak_exceeded_configured_limit:{peak}>1")
    elif peak < 1:
        reasons.append(f"no_concurrency_observed:{peak}")
    if any_overlap:
        reasons.append("overlap_detected_at_limit_1")

    actual_order = case.get("join_output_order")
    if actual_order != expected_jobs:
        reasons.append(f"join_output_order_mismatch:{actual_order}!={expected_jobs}")

    cleanup_ok, cleanup_reasons = evaluate_cleanup_hygiene(case.get("cleanup_check"))
    if not cleanup_ok:
        reasons.extend(cleanup_reasons)

    reasons.extend(_check_accounting(case.get("accounting"), len(expected_jobs)))

    return {
        "verdict": VERDICT_PASS if not reasons else VERDICT_FAIL,
        "reasons": reasons,
        "peak_concurrency": peak,
        "any_overlap": any_overlap,
        "pairwise_overlaps": pairs,
    }


def evaluate_timeout_case(case: dict[str, Any]) -> dict[str, Any]:
    """Evaluate step timeout enforcement, failure truthfulness, and process-group cleanup."""
    timeout_job = case.get("timeout_job", "job-2")
    raw_expected = case.get("expected_jobs", DEFAULT_JOBS)
    if not isinstance(raw_expected, (list, tuple)) or not raw_expected:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["invalid_expected_jobs"]}
    expected_jobs = list(raw_expected)
    validation = validate_observations(
        case.get("observations"),
        expected_jobs,
        expected_clock_id=case.get("expected_clock_id"),
        allow_unended_jobs={timeout_job},
        require_all_expected=False,
    )
    if not validation["ok"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": validation["reasons"]}
    if timeout_job not in validation["started_jobs"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": [f"timeout_job_not_observed:{timeout_job}"]}

    elapsed_ns = case.get("wall_elapsed_ns")
    hung_sleep_ns = case.get("hung_sleep_ns")
    if not _is_strict_int(elapsed_ns) or not _is_strict_int(hung_sleep_ns):
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["missing_timeout_wall_bounds"]}

    reasons: list[str] = []
    configured_limit = case.get("configured_limit", 2)
    if not _is_strict_int(configured_limit) or configured_limit < 1:
        reasons.append(f"unexpected_configured_limit:{configured_limit}")
    exit_code = case.get("exit_code")
    if not _is_strict_int(exit_code) or exit_code == 0:
        reasons.append("timeout_exited_zero" if exit_code == 0 and _is_strict_int(exit_code) else f"invalid_exit_code:{exit_code}")
    if case.get("run_status") == "succeeded":
        reasons.append("timeout_reported_succeeded")
    if case.get("join_output_order") is not None:
        reasons.append("timeout_emitted_join_output")
    if elapsed_ns >= hung_sleep_ns:
        reasons.append(f"timeout_not_enforced_within_bound:{elapsed_ns}>={hung_sleep_ns}")

    cleanup_ok, cleanup_reasons = evaluate_cleanup_hygiene(case.get("cleanup_check"))
    if not cleanup_ok:
        reasons.extend(cleanup_reasons)

    if case.get("sqlite_integrity_ok") is not True:
        reasons.append("sqlite_integrity_failed_after_timeout")

    reasons.extend(_check_accounting(case.get("accounting"), min_attempts=1, require_tokens=False))

    return {
        "verdict": VERDICT_PASS if not reasons else VERDICT_FAIL,
        "reasons": reasons,
        "timeout_job_observed": True,
        "wall_elapsed_ns": elapsed_ns,
        "hung_sleep_ns": hung_sleep_ns,
        "cleanup_hook_observed": bool(case.get("cleanup_hook_observed", False)),
    }


def evaluate_error_case(case: dict[str, Any]) -> dict[str, Any]:
    """Evaluate deterministic job failure propagation and cleanup hygiene."""
    error_job = case.get("error_job", "job-2")
    raw_expected = case.get("expected_jobs", DEFAULT_JOBS)
    if not isinstance(raw_expected, (list, tuple)) or not raw_expected:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["invalid_expected_jobs"]}
    expected_jobs = list(raw_expected)
    validation = validate_observations(
        case.get("observations"),
        expected_jobs,
        expected_clock_id=case.get("expected_clock_id"),
        require_all_expected=False,
    )
    if not validation["ok"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": validation["reasons"]}
    if error_job not in validation["started_jobs"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": [f"error_job_not_observed:{error_job}"]}

    reasons: list[str] = []
    configured_limit = case.get("configured_limit", 2)
    if not _is_strict_int(configured_limit) or configured_limit < 1:
        reasons.append(f"unexpected_configured_limit:{configured_limit}")
    exit_code = case.get("exit_code")
    if not _is_strict_int(exit_code) or exit_code == 0:
        reasons.append("error_exited_zero" if exit_code == 0 and _is_strict_int(exit_code) else f"invalid_exit_code:{exit_code}")
    if case.get("run_status") == "succeeded":
        reasons.append("error_reported_succeeded")
    if case.get("join_output_order") is not None:
        reasons.append("error_emitted_join_output")

    cleanup_ok, cleanup_reasons = evaluate_cleanup_hygiene(case.get("cleanup_check"))
    if not cleanup_ok:
        reasons.extend(cleanup_reasons)

    if case.get("sqlite_integrity_ok") is not True:
        reasons.append("sqlite_integrity_failed_after_error")

    reasons.extend(_check_accounting(case.get("accounting"), min_attempts=1, require_tokens=False))

    return {
        "verdict": VERDICT_PASS if not reasons else VERDICT_FAIL,
        "reasons": reasons,
        "error_job_observed": True,
        "cleanup_hook_observed": bool(case.get("cleanup_hook_observed", False)),
    }


def evaluate_cancellation_case(case: dict[str, Any]) -> dict[str, Any]:
    """Evaluate SIGTERM cancellation, worker+descendant reaping, and SQLite integrity."""
    cancel_job = case.get("cancel_job", "job-1")
    raw_expected = case.get("expected_jobs", DEFAULT_JOBS)
    if not isinstance(raw_expected, (list, tuple)) or not raw_expected:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["invalid_expected_jobs"]}
    expected_jobs = list(raw_expected)
    validation = validate_observations(
        case.get("observations"),
        expected_jobs,
        expected_clock_id=case.get("expected_clock_id"),
        allow_unended_jobs=set(expected_jobs),
        require_all_expected=False,
    )
    if not validation["ok"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": validation["reasons"]}
    if cancel_job not in validation["started_jobs"]:
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": [f"cancel_job_not_observed:{cancel_job}"]}
    if case.get("signal_sent") != "SIGTERM":
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["sigterm_not_delivered"]}

    shutdown_ns = case.get("shutdown_duration_ns")
    max_shutdown_ns = case.get("max_shutdown_ns")
    if not _is_strict_int(shutdown_ns) or not _is_strict_int(max_shutdown_ns):
        return {"verdict": VERDICT_INCONCLUSIVE, "reasons": ["missing_shutdown_timing"]}

    reasons: list[str] = []
    configured_limit = case.get("configured_limit", 2)
    if not _is_strict_int(configured_limit) or configured_limit < 1:
        reasons.append(f"unexpected_configured_limit:{configured_limit}")
    exit_code = case.get("exit_code")
    if not _is_strict_int(exit_code) or exit_code == 0:
        reasons.append("cancellation_exited_zero" if exit_code == 0 and _is_strict_int(exit_code) else f"invalid_exit_code:{exit_code}")
    if case.get("run_status") == "succeeded":
        reasons.append("cancellation_reported_succeeded")
    if shutdown_ns > max_shutdown_ns:
        reasons.append(f"cancellation_shutdown_exceeded_bound:{shutdown_ns}>{max_shutdown_ns}")

    cleanup_ok, cleanup_reasons = evaluate_cleanup_hygiene(case.get("cleanup_check"))
    if not cleanup_ok:
        reasons.extend(cleanup_reasons)

    if case.get("sqlite_integrity_ok") is not True:
        reasons.append("sqlite_integrity_failed_after_cancellation")

    reasons.extend(_check_accounting(case.get("accounting"), min_attempts=1, require_tokens=False))

    return {
        "verdict": VERDICT_PASS if not reasons else VERDICT_FAIL,
        "reasons": reasons,
        "cancel_job_observed": True,
        "shutdown_duration_ns": shutdown_ns,
        "max_shutdown_ns": max_shutdown_ns,
    }


CASE_EVALUATORS = {
    "limit_2_for_each": evaluate_limit_2_case,
    "limit_2_parallel": evaluate_limit_2_case,
    "limit_1_for_each": evaluate_limit_1_case,
    "sequential_control": evaluate_limit_1_case,
    "timeout_propagation": evaluate_timeout_case,
    "error_propagation": evaluate_error_case,
    "cancellation_and_cleanup": evaluate_cancellation_case,
}


DEFAULT_REDACTION_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("unredacted_macos_home_path", re.compile(r"/Users/[^/\s\"']+")),
    ("unredacted_linux_home_path", re.compile(r"/home/[^/\s\"']+")),
    ("unredacted_macos_temp_path", re.compile(r"/(?:private/)?var/folders/[^\s\"']+")),
    ("leaked_github_token", re.compile(r"\b(?:ghp|gho|ghs|github_pat)_[A-Za-z0-9_]+\b")),
    ("leaked_api_key", re.compile(r"\bsk-[A-Za-z0-9_-]{12,}\b")),
    ("leaked_google_api_key", re.compile(r"\bAIza[0-9A-Za-z_-]{20,}\b")),
    ("leaked_aws_key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("leaked_private_key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("leaked_bearer_token", re.compile(r"Bearer\s+[A-Za-z0-9._~+/-]{12,}")),
    ("leaked_email_address", re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b")),
)


def aggregate_verdict(case_verdicts: dict[str, str]) -> str:
    """Fail-closed aggregation: any INCONCLUSIVE -> INCONCLUSIVE, else any FAIL -> FAIL."""
    if not case_verdicts:
        return VERDICT_INCONCLUSIVE
    values = list(case_verdicts.values())
    if any(v not in {VERDICT_PASS, VERDICT_FAIL, VERDICT_INCONCLUSIVE} for v in values):
        return VERDICT_INCONCLUSIVE
    if any(v == VERDICT_INCONCLUSIVE for v in values):
        return VERDICT_INCONCLUSIVE
    if any(v == VERDICT_FAIL for v in values):
        return VERDICT_FAIL
    return VERDICT_PASS


def verdict_exit_code(verdict: str) -> int:
    if verdict == VERDICT_PASS:
        return 0
    if verdict == VERDICT_FAIL:
        return 1
    return 2


def redact_paths(obj: Any, replacements: list[tuple[str, str]]) -> Any:
    """Deterministically replace sensitive local paths with stable placeholders."""
    ordered = sorted(
        [(src, dst) for src, dst in replacements if src],
        key=lambda pair: len(pair[0]),
        reverse=True,
    )
    if isinstance(obj, str):
        text = obj
        for src, dst in ordered:
            text = text.replace(src, dst)
        return text
    if isinstance(obj, list):
        return [redact_paths(item, ordered) for item in obj]
    if isinstance(obj, dict):
        return {
            redact_paths(k, ordered) if isinstance(k, str) else k: redact_paths(v, ordered)
            for k, v in obj.items()
        }
    return obj


def _is_forbidden_speedup_key(key: str, parent_path: str) -> bool:
    lower = key.lower()
    if parent_path == "$.policy" and lower == "speedup_inference_prohibited":
        return False
    if "speedup" in lower or "speed_up" in lower:
        return True
    return lower in FORBIDDEN_SPEEDUP_KEYS


def _find_forbidden_keys(obj: Any, path: str = "$") -> list[str]:
    hits: list[str] = []
    if isinstance(obj, dict):
        for key, value in obj.items():
            if isinstance(key, str) and _is_forbidden_speedup_key(key, path):
                hits.append(f"{path}.{key}")
            hits.extend(_find_forbidden_keys(value, f"{path}.{key}"))
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            hits.extend(_find_forbidden_keys(item, f"{path}[{idx}]"))
    return hits


def find_default_redaction_leaks(obj: Any) -> list[str]:
    """Scan a serialized document for default unredacted paths, secrets, and emails."""
    hits: list[str] = []

    def walk(node: Any, path: str) -> None:
        if isinstance(node, str):
            for label, pattern in DEFAULT_REDACTION_PATTERNS:
                if pattern.search(node):
                    hits.append(f"{label}:{path}")
        elif isinstance(node, dict):
            for k, v in node.items():
                if isinstance(k, str):
                    for label, pattern in DEFAULT_REDACTION_PATTERNS:
                        if pattern.search(k):
                            hits.append(f"{label}:{path}.<key>")
                walk(v, f"{path}.{k}")
        elif isinstance(node, list):
            for idx, item in enumerate(node):
                walk(item, f"{path}[{idx}]")

    walk(obj, "$")
    return hits


def find_unredacted_paths(obj: Any, forbidden_substrings: list[str]) -> list[str]:
    """Scan a serialized document for unredacted host/user/scratch path leakage."""
    hits: list[str] = []
    targets = [s for s in forbidden_substrings if s]

    def walk(node: Any, path: str) -> None:
        if isinstance(node, str):
            for target in targets:
                if target in node:
                    hits.append(f"{path} contains forbidden substring")
        elif isinstance(node, dict):
            for k, v in node.items():
                walk(k, f"{path}.<key>")
                walk(v, f"{path}.{k}")
        elif isinstance(node, list):
            for idx, item in enumerate(node):
                walk(item, f"{path}[{idx}]")

    walk(obj, "$")
    return hits


_RECOMPUTED_MATCH_KEYS = (
    "verdict",
    "reasons",
    "peak_concurrency",
    "first_pair_overlapped",
    "first_pair_overlap_ns",
    "third_waited_for_capacity",
    "third_wait_gap_ns",
    "any_overlap",
    "timeout_job_observed",
    "error_job_observed",
    "cancel_job_observed",
)


def validate_measurement_document(
    doc: Any,
    forbidden_substrings: list[str] | None = None,
) -> list[str]:
    """Validate `af-parallelism-measurement/1` schema, recomputing every case fail-closed."""
    errors: list[str] = []
    if not isinstance(doc, dict):
        return ["document_not_object"]
    if doc.get("schema") != SCHEMA_VERSION:
        errors.append(f"invalid_schema:{doc.get('schema')}")

    policy = doc.get("policy")
    if not isinstance(policy, dict):
        errors.append("missing_policy")
    else:
        if policy.get("speedup_inference_prohibited") is not True:
            errors.append("speedup_inference_must_be_prohibited")
        if policy.get("public_performance_claim") is not False:
            errors.append("public_performance_claim_must_be_false")
        if policy.get("clock_source_requirement") != "single_process_time_monotonic_ns":
            errors.append("invalid_clock_source_requirement")

    observer = doc.get("observer")
    observer_clock_id: str | None = None
    if not isinstance(observer, dict):
        errors.append("missing_observer")
    else:
        if observer.get("single_process_observer") is not True:
            errors.append("observer_must_be_single_process")
        if observer.get("clock_type") != CLOCK_TYPE:
            errors.append("invalid_observer_clock_type")
        if not isinstance(observer.get("clock_id"), str) or not observer.get("clock_id"):
            errors.append("missing_observer_clock_id")
        else:
            observer_clock_id = observer["clock_id"]

    cases = doc.get("cases")
    if not isinstance(cases, dict) or not cases:
        errors.append("missing_cases")
    else:
        recomputed_verdicts: dict[str, str] = {}
        for name, entry in cases.items():
            if name not in CASE_EVALUATORS:
                errors.append(f"unknown_case:{name}")
                continue
            if not isinstance(entry, dict):
                errors.append(f"case_{name}_not_object")
                continue
            if not isinstance(entry.get("observations"), list):
                errors.append(f"case_{name}_missing_observations")
                continue

            for b_err in _check_budgets(entry.get("budgets")):
                errors.append(f"case_{name}_{b_err}")

            if (
                observer_clock_id is not None
                and entry.get("expected_clock_id") is not None
                and entry.get("expected_clock_id") != observer_clock_id
            ):
                errors.append(f"case_{name}_expected_clock_id_mismatch")

            eval_input = dict(entry)
            if observer_clock_id is not None:
                eval_input["expected_clock_id"] = observer_clock_id
            recomputed = CASE_EVALUATORS[name](eval_input)
            recomputed_verdict = recomputed["verdict"]
            recomputed_verdicts[name] = recomputed_verdict

            stored_ev = entry.get("evaluation")
            if not isinstance(stored_ev, dict):
                errors.append(f"case_{name}_missing_evaluation")
                continue
            for field in _RECOMPUTED_MATCH_KEYS:
                if field in recomputed and stored_ev.get(field) != recomputed[field]:
                    errors.append(
                        f"case_{name}_evaluation_mismatch:{field}:{stored_ev.get(field)}!={recomputed[field]}"
                    )

        expected_verdict = aggregate_verdict(recomputed_verdicts)
        if doc.get("verdict") != expected_verdict:
            errors.append(f"verdict_mismatch:{doc.get('verdict')}!={expected_verdict}")

        summary = doc.get("summary")
        if isinstance(summary, dict):
            expected_counts = {
                "total_cases": len(recomputed_verdicts),
                "passed": sum(1 for v in recomputed_verdicts.values() if v == VERDICT_PASS),
                "failed": sum(1 for v in recomputed_verdicts.values() if v == VERDICT_FAIL),
                "inconclusive": sum(
                    1 for v in recomputed_verdicts.values() if v == VERDICT_INCONCLUSIVE
                ),
            }
            for k, expected_val in expected_counts.items():
                actual_val = summary.get(k)
                if not _is_strict_int(actual_val) or actual_val != expected_val:
                    errors.append(f"summary_mismatch:{k}:{actual_val}!={expected_val}")

    for forbidden_hit in _find_forbidden_keys(doc):
        errors.append(f"forbidden_speedup_key:{forbidden_hit}")

    for default_leak in find_default_redaction_leaks(doc):
        errors.append(f"redaction_leak:{default_leak}")

    if forbidden_substrings:
        for leak in find_unredacted_paths(doc, forbidden_substrings):
            errors.append(f"unredacted_path:{leak}")

    return errors


# ---------------------------------------------------------------------------
# Single-Process Monotonic Observer Server
# ---------------------------------------------------------------------------


class _TrialObserverState:
    def __init__(
        self,
        clock_id: str,
        origin_ns: int,
        *,
        barrier_enabled: bool,
        barrier_target: int,
        barrier_timeout_ms: int,
        overlap_hold_ms: int,
        slot_hold_ms: int,
        job_hold_ms: int,
        per_job_hold_ms: dict[str, int] | None = None,
    ) -> None:
        self.clock_id = clock_id
        self.origin_ns = origin_ns
        self.barrier_enabled = barrier_enabled
        self.barrier_target = barrier_target
        self.barrier_timeout_s = max(0.05, barrier_timeout_ms / 1000.0)
        self.overlap_hold_ms = overlap_hold_ms
        self.slot_hold_ms = slot_hold_ms
        self.job_hold_ms = job_hold_ms
        self.per_job_hold_ms = dict(per_job_hold_ms or {})

        self.lock = threading.Lock()
        self.cond = threading.Condition(self.lock)
        self.seq = 0
        self.in_flight = 0
        self.live_peak = 0
        self.observations: dict[str, dict[str, Any]] = {}
        self.order_started: list[str] = []
        self.barrier_arrivals: list[str] = []
        self.barrier_satisfied = False
        self.barrier_timed_out = False
        self.barrier_exhausted = False
        self.barrier_satisfied_ns: int | None = None
        self.cleanup_events: list[dict[str, Any]] = []
        self.tracked_pids: set[int] = set()
        self.descendant_pids: set[int] = set()
        self.started_events: dict[str, threading.Event] = {}

    def _event_for(self, job_id: str) -> threading.Event:
        ev = self.started_events.get(job_id)
        if ev is None:
            ev = threading.Event()
            self.started_events[job_id] = ev
        return ev

    def wait_for_job_start(self, job_id: str, timeout_s: float) -> bool:
        with self.lock:
            if job_id in self.observations:
                return True
            ev = self._event_for(job_id)
        return ev.wait(timeout=timeout_s)

    def handle_start(self, payload: dict[str, Any]) -> dict[str, Any]:
        job_id = str(payload.get("job_id", ""))
        worker_pid = payload.get("worker_pid")
        descendants = payload.get("descendant_pids") or []

        with self.cond:
            start_ns = time.monotonic_ns()
            self.seq += 1
            start_seq = self.seq
            self.in_flight += 1
            if self.in_flight > self.live_peak:
                self.live_peak = self.in_flight
            if _is_strict_int(worker_pid) and worker_pid > 0:
                self.tracked_pids.add(worker_pid)
            if isinstance(descendants, list):
                for pid in descendants:
                    if _is_strict_int(pid) and pid > 0:
                        self.tracked_pids.add(pid)
                        self.descendant_pids.add(pid)

            self.observations[job_id] = {
                "job_id": job_id,
                "clock_id": self.clock_id,
                "clock_type": CLOCK_TYPE,
                "start_ns": start_ns,
                "end_ns": None,
                "duration_ns": None,
                "rel_start_ns": start_ns - self.origin_ns,
                "rel_end_ns": None,
                "start_seq": start_seq,
                "end_seq": None,
                "in_flight_at_start": self.in_flight,
                "outcome": None,
            }
            self.order_started.append(job_id)
            self._event_for(job_id).set()

            barrier_waited = False
            hold_ms = self.per_job_hold_ms.get(job_id, self.job_hold_ms)

            if self.barrier_enabled and self.barrier_target >= 2:
                if not self.barrier_exhausted and len(self.barrier_arrivals) < self.barrier_target:
                    self.barrier_arrivals.append(job_id)
                    slot_rank = len(self.barrier_arrivals)
                    if slot_rank >= self.barrier_target:
                        self.barrier_satisfied = True
                        self.barrier_exhausted = True
                        self.barrier_satisfied_ns = time.monotonic_ns()
                        self.cond.notify_all()
                        # Arrival #2 holds longer so arrival #1 exits first and frees one slot
                        # while arrival #2 is still active, giving job 3 a deterministic capacity handoff.
                        hold_ms = self.slot_hold_ms
                    else:
                        barrier_waited = True
                        deadline = time.monotonic() + self.barrier_timeout_s
                        while not self.barrier_satisfied and not self.barrier_exhausted:
                            remaining = deadline - time.monotonic()
                            if remaining <= 0:
                                self.barrier_timed_out = True
                                self.barrier_exhausted = True
                                self.cond.notify_all()
                                break
                            self.cond.wait(timeout=remaining)
                        if self.barrier_satisfied:
                            hold_ms = self.overlap_hold_ms
                        else:
                            hold_ms = 0

            return {
                "ok": True,
                "hold_ms": hold_ms,
                "barrier_waited": barrier_waited,
                "barrier_satisfied": self.barrier_satisfied,
                "barrier_timed_out": self.barrier_timed_out,
            }

    def handle_end(self, payload: dict[str, Any]) -> dict[str, Any]:
        job_id = str(payload.get("job_id", ""))
        outcome = str(payload.get("outcome", "ok"))
        with self.cond:
            end_ns = time.monotonic_ns()
            self.seq += 1
            end_seq = self.seq
            if self.in_flight > 0:
                self.in_flight -= 1
            obs = self.observations.get(job_id)
            if obs is not None:
                obs["end_ns"] = end_ns
                obs["rel_end_ns"] = end_ns - self.origin_ns
                obs["duration_ns"] = end_ns - obs["start_ns"]
                obs["end_seq"] = end_seq
                obs["outcome"] = outcome
            return {"ok": True}

    def handle_cleanup(self, payload: dict[str, Any]) -> dict[str, Any]:
        phase = str(payload.get("phase", "event"))
        step_id = str(payload.get("step_id", "cleanup-step"))
        worker_pid = payload.get("worker_pid")
        with self.cond:
            ts_ns = time.monotonic_ns()
            self.seq += 1
            if _is_strict_int(worker_pid) and worker_pid > 0:
                self.tracked_pids.add(worker_pid)
            self.cleanup_events.append(
                {
                    "step_id": step_id,
                    "phase": phase,
                    "clock_id": self.clock_id,
                    "clock_type": CLOCK_TYPE,
                    "ts_ns": ts_ns,
                    "rel_ts_ns": ts_ns - self.origin_ns,
                    "seq": self.seq,
                }
            )
            return {"ok": True}

    def snapshot(self) -> dict[str, Any]:
        with self.lock:
            observations = [dict(self.observations[job]) for job in self.order_started]
            return {
                "clock_id": self.clock_id,
                "clock_type": CLOCK_TYPE,
                "observations": observations,
                "live_peak_observed": self.live_peak,
                "barrier_enabled": self.barrier_enabled,
                "barrier_target": self.barrier_target,
                "barrier_arrivals": list(self.barrier_arrivals),
                "barrier_satisfied": self.barrier_satisfied,
                "barrier_timed_out": self.barrier_timed_out,
                "barrier_satisfied_ns": self.barrier_satisfied_ns,
                "cleanup_events": list(self.cleanup_events),
                "tracked_pids": sorted(self.tracked_pids),
                "descendant_pids": sorted(self.descendant_pids),
            }


class _ThreadedHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class MonotonicObserverServer:
    """Single-process localhost HTTP observer using one shared `time.monotonic_ns()` clock."""

    def __init__(self) -> None:
        self.clock_id = f"observer:{uuid.uuid4().hex[:12]}"
        self.origin_ns = time.monotonic_ns()
        self.token = uuid.uuid4().hex
        self._state_lock = threading.Lock()
        self._trial_state: _TrialObserverState | None = None
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
                return

            def do_POST(self) -> None:  # noqa: N802
                if self.headers.get("X-Observer-Token") != parent.token:
                    self.send_response(403)
                    self.end_headers()
                    return
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(min(length, 65536))
                try:
                    payload = json.loads(raw.decode("utf-8")) if raw else {}
                except Exception:
                    self.send_response(400)
                    self.end_headers()
                    return
                with parent._state_lock:
                    trial = parent._trial_state
                if trial is None:
                    self.send_response(503)
                    self.end_headers()
                    return

                if self.path == "/start":
                    resp = trial.handle_start(payload)
                elif self.path == "/end":
                    resp = trial.handle_end(payload)
                elif self.path == "/cleanup":
                    resp = trial.handle_cleanup(payload)
                else:
                    self.send_response(404)
                    self.end_headers()
                    return

                body = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self._server = _ThreadedHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self._server.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.05},
            daemon=True,
        )
        self._thread.start()

    def begin_trial(
        self,
        *,
        barrier_enabled: bool,
        barrier_target: int = 2,
        barrier_timeout_ms: int = 2500,
        overlap_hold_ms: int = 100,
        slot_hold_ms: int = 250,
        job_hold_ms: int = 60,
        per_job_hold_ms: dict[str, int] | None = None,
    ) -> _TrialObserverState:
        state = _TrialObserverState(
            self.clock_id,
            self.origin_ns,
            barrier_enabled=barrier_enabled,
            barrier_target=barrier_target,
            barrier_timeout_ms=barrier_timeout_ms,
            overlap_hold_ms=overlap_hold_ms,
            slot_hold_ms=slot_hold_ms,
            job_hold_ms=job_hold_ms,
            per_job_hold_ms=per_job_hold_ms,
        )
        with self._state_lock:
            self._trial_state = state
        return state

    def close(self) -> None:
        self._server.shutdown()
        self._server.server_close()
        self._thread.join(timeout=2.0)


# ---------------------------------------------------------------------------
# Controlled Stub Provider & AFL Workflow Templates
# ---------------------------------------------------------------------------

STUB_WORKER_SOURCE = r'''#!/usr/bin/env python3
"""Local zero-spend Codex-CLI-compatible stub worker for GA 23 measurement."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import urllib.request

sys.dont_write_bytecode = True


def post_json(url: str, token: str, payload: dict) -> dict:
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=data,
        headers={
            "Content-Type": "application/json",
            "X-Observer-Token": token,
        },
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=30.0) as resp:
        return json.loads(resp.read().decode("utf-8"))


def emit_codex_turn(reason: str, accepted: bool = True, input_tokens: int = 120, output_tokens: int = 30) -> None:
    reply_json = json.dumps({"accepted": accepted, "reason": reason})
    events = [
        {"type": "thread.started", "thread_id": f"ga23-{os.getpid()}"},
        {"type": "turn.started"},
        {
            "type": "item.completed",
            "item": {"id": "item_1", "type": "agent_message", "text": reply_json},
        },
        {
            "type": "turn.completed",
            "usage": {"input_tokens": input_tokens, "output_tokens": output_tokens},
        },
    ]
    for ev in events:
        sys.stdout.write(json.dumps(ev) + "\n")
    sys.stdout.flush()


def main() -> int:
    argv = sys.argv[1:]
    for i in range(len(argv) - 1):
        if argv[i] == "login" and argv[i + 1] == "status":
            sys.stdout.write("Logged in using ChatGPT\n")
            sys.stdout.flush()
            return 0

    codex_home = Path(os.environ["CODEX_HOME"])
    cfg = json.loads((codex_home / "trial_config.json").read_text(encoding="utf-8"))
    base_url = cfg["observer_url"]
    token = cfg["observer_token"]
    behaviors = cfg.get("job_behaviors", {})

    prompt = sys.stdin.read()

    # Touch a temporary file inside af's per-attempt scratch dir ($TMPDIR) to verify
    # that af drops the scratch directory cleanly after completion, error, timeout, or cancel.
    tmpdir = os.environ.get("TMPDIR")
    if tmpdir:
        marker = Path(tmpdir) / f"ga23-attempt-{os.getpid()}.tmp"
        marker.write_text("ga23-scratch-marker\n", encoding="utf-8")

    cleanup_match = re.search(r"GA23_CLEANUP::([A-Za-z0-9_-]+)", prompt)
    if cleanup_match:
        step_id = cleanup_match.group(1)
        post_json(f"{base_url}/cleanup", token, {"step_id": step_id, "phase": "start", "worker_pid": os.getpid()})
        time.sleep(0.02)
        post_json(f"{base_url}/cleanup", token, {"step_id": step_id, "phase": "end", "worker_pid": os.getpid()})
        emit_codex_turn(step_id, accepted=True, input_tokens=40, output_tokens=10)
        return 0

    job_match = re.search(r"GA23_JOB::([A-Za-z0-9_-]+)", prompt)
    job_id = job_match.group(1) if job_match else "unknown-job"
    spec = behaviors.get(job_id, {"mode": "normal"})
    mode = spec.get("mode", "normal")

    if mode in ("timeout", "cancel_hold"):
        # Spawn a harmless bounded child inside our own process group so af-process
        # KillProcessGroup cleanup is empirically verified on timeout and SIGTERM.
        child = subprocess.Popen(
            [sys.executable, "-I", "-B", "-c", "import time; time.sleep(30)"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        post_json(
            f"{base_url}/start",
            token,
            {"job_id": job_id, "worker_pid": os.getpid(), "descendant_pids": [child.pid]},
        )
        sleep_s = float(spec.get("sleep_s", 15.0))
        time.sleep(sleep_s)
        # If we were not killed by af's timeout/cancellation, clean up child and report it.
        try:
            child.terminate()
            child.wait(timeout=2.0)
        except Exception:
            child.kill()
        post_json(f"{base_url}/end", token, {"job_id": job_id, "outcome": f"{mode}_not_terminated"})
        emit_codex_turn(job_id, accepted=True)
        return 0

    if mode == "error":
        post_json(f"{base_url}/start", token, {"job_id": job_id, "worker_pid": os.getpid(), "descendant_pids": []})
        time.sleep(float(spec.get("hold_ms", 30)) / 1000.0)
        post_json(f"{base_url}/end", token, {"job_id": job_id, "outcome": "error"})
        sys.stderr.write(f"GA23 deterministic injected failure in {job_id}\n")
        sys.stderr.flush()
        return 1

    # Normal controlled job
    start_reply = post_json(
        f"{base_url}/start",
        token,
        {"job_id": job_id, "worker_pid": os.getpid(), "descendant_pids": []},
    )
    hold_ms = int(start_reply.get("hold_ms", 0))
    if hold_ms > 0:
        time.sleep(hold_ms / 1000.0)
    post_json(f"{base_url}/end", token, {"job_id": job_id, "outcome": "ok"})
    emit_codex_turn(job_id, accepted=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
'''


def render_env_toml() -> str:
    return """schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[providers.stub_codex]
backend = "codex-subscription"
endpoint = "codex-cli"
model = "gpt-5.4"
reasoning_effort = "medium"
credential_ref = "codex-profile:ga23-stub"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
"""


def render_foreach_workflow(
    workflow_name: str,
    parallel_limit: int,
    step_timeout_s: int = 20,
    include_cleanup: bool = False,
) -> str:
    cleanup_block = ""
    if include_cleanup:
        cleanup_block = """
  cleanup(on: always) {
    context cleanup_ctx {
      include: ["GA23_CLEANUP::cleanup-step"]
      max_tokens: 512
      on_overflow: fail
    }
    step cleanup_call = agent.run(
      agent: job_worker
      context: cleanup_ctx
    )
  }
"""
    return f"""afl 1

agent template worker_tmpl {{
  provider: env.stub_codex
  read_only: true
  timeout: {step_timeout_s}s
  retries: 0
  result_schema: "@std/agent@1/EvalVerdict"
}}

workflow {workflow_name} {{
  inputs {{
    items: List<Text>
  }}

  limits {{
    max_active_wall: 5m
    max_wall: 5m
    max_cost_usd: 1
  }}

  agent job_worker from worker_tmpl {{
    role: "ga23-controlled-job"
  }}
{cleanup_block}
  step results = for_each item in in.items with (max_items: 3, parallel: {parallel_limit}) {{
    context job_ctx {{
      include: ["GA23_JOB::" + item]
      max_tokens: 512
      on_overflow: fail
    }}
    step work = agent.run(
      agent: job_worker
      context: job_ctx
    )
    yield work.reason
  }}

  outputs {{
    ordered: results
  }}
}}
"""


def render_parallel_workflow(
    workflow_name: str,
    max_concurrency: int,
    step_timeout_s: int = 20,
) -> str:
    return f"""afl 1

agent template worker_tmpl {{
  provider: env.stub_codex
  read_only: true
  timeout: {step_timeout_s}s
  retries: 0
  result_schema: "@std/agent@1/EvalVerdict"
}}

workflow {workflow_name} {{
  inputs {{
    job1: Text
    job2: Text
    job3: Text
  }}

  limits {{
    max_active_wall: 5m
    max_wall: 5m
    max_cost_usd: 1
  }}

  agent job_worker from worker_tmpl {{
    role: "ga23-controlled-job"
  }}

  context ctx1 {{
    include: ["GA23_JOB::" + in.job1]
    max_tokens: 512
    on_overflow: fail
  }}
  context ctx2 {{
    include: ["GA23_JOB::" + in.job2]
    max_tokens: 512
    on_overflow: fail
  }}
  context ctx3 {{
    include: ["GA23_JOB::" + in.job3]
    max_tokens: 512
    on_overflow: fail
  }}

  step fan = parallel(max_concurrency: {max_concurrency}, fail_fast: false) {{
    a1: agent.run(agent: job_worker, context: ctx1)
    a2: agent.run(agent: job_worker, context: ctx2)
    a3: agent.run(agent: job_worker, context: ctx3)
  }}

  outputs {{
    ordered: [fan.a1.reason, fan.a2.reason, fan.a3.reason]
  }}
}}
"""


def render_sequential_workflow(workflow_name: str, step_timeout_s: int = 20) -> str:
    return f"""afl 1

agent template worker_tmpl {{
  provider: env.stub_codex
  read_only: true
  timeout: {step_timeout_s}s
  retries: 0
  result_schema: "@std/agent@1/EvalVerdict"
}}

workflow {workflow_name} {{
  inputs {{
    job1: Text
    job2: Text
    job3: Text
  }}

  limits {{
    max_active_wall: 5m
    max_wall: 5m
    max_cost_usd: 1
  }}

  agent job_worker from worker_tmpl {{
    role: "ga23-controlled-job"
  }}

  context ctx1 {{
    include: ["GA23_JOB::" + in.job1]
    max_tokens: 512
    on_overflow: fail
  }}
  context ctx2 {{
    include: ["GA23_JOB::" + in.job2]
    max_tokens: 512
    on_overflow: fail
  }}
  context ctx3 {{
    include: ["GA23_JOB::" + in.job3]
    max_tokens: 512
    on_overflow: fail
  }}

  step s1 = agent.run(agent: job_worker, context: ctx1)
  step s2 = agent.run(agent: job_worker, context: ctx2)
  step s3 = agent.run(agent: job_worker, context: ctx3)

  outputs {{
    ordered: [s1.reason, s2.reason, s3.reason]
  }}
}}
"""


# ---------------------------------------------------------------------------
# Process & Scratch Hygiene Helpers
# ---------------------------------------------------------------------------


def _pid_is_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def check_cleanup_hygiene(
    tracked_pids: list[int],
    codex_home: Path,
    allowed_codex_home_entries: set[str],
    *,
    reap_grace_s: float = 0.6,
) -> dict[str, Any]:
    """Wait briefly for kernel reaping, then verify zero leaked PIDs or scratch files."""
    deadline = time.monotonic() + reap_grace_s
    leaked_pids: list[int] = []
    while True:
        leaked_pids = [pid for pid in tracked_pids if _pid_is_alive(pid)]
        if not leaked_pids or time.monotonic() >= deadline:
            break
        time.sleep(0.05)

    # Best-effort emergency reap of any truly leaked test PIDs AFTER recording the leak
    # so the test harness never leaves orphans behind on the developer machine.
    for pid in leaked_pids:
        try:
            os.kill(pid, signal.SIGKILL)
        except OSError:
            pass

    leaked_temp_paths: list[str] = []
    if codex_home.is_dir():
        for entry in sorted(codex_home.iterdir()):
            if entry.name not in allowed_codex_home_entries:
                leaked_temp_paths.append(entry.name)

    return {
        "checked": True,
        "tracked_pid_count": len(tracked_pids),
        "leaked_pids": leaked_pids,
        "leaked_temp_paths": leaked_temp_paths,
    }


def check_sqlite_integrity(state_dir: Path) -> bool:
    db_path = state_dir / "afl" / "runs.sqlite"
    if not db_path.is_file():
        return False
    try:
        conn = sqlite3.connect(str(db_path))
        try:
            row = conn.execute("PRAGMA integrity_check").fetchone()
            return bool(row and row[0] == "ok")
        finally:
            conn.close()
    except sqlite3.Error:
        return False


def list_store_runs(state_dir: Path) -> list[tuple[str, str]]:
    """Read-only inspection of `(run_id, pin_digest)` pairs recorded in `runs.sqlite`."""
    db_path = state_dir / "afl" / "runs.sqlite"
    if not db_path.is_file():
        return []
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        try:
            rows = conn.execute(
                "SELECT run_id, pin_digest FROM runs ORDER BY admitted_at_ms ASC, run_id ASC"
            ).fetchall()
            return [(str(r[0]), str(r[1])) for r in rows]
        finally:
            conn.close()
    except sqlite3.Error:
        return []


def query_store_attempt_counts(state_dir: Path, run_id: str) -> dict[str, int]:
    """Read-only query of recorded attempt/token totals in `runs.sqlite` for one run."""
    db_path = state_dir / "afl" / "runs.sqlite"
    if not db_path.is_file():
        return {"attempts": 0, "tokens": 0}
    try:
        conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
        try:
            row = conn.execute(
                "SELECT COUNT(*), COALESCE(SUM(tokens), 0) FROM operation_attempts WHERE run_id = ?",
                (run_id,),
            ).fetchone()
            if row:
                return {"attempts": int(row[0] or 0), "tokens": int(row[1] or 0)}
        finally:
            conn.close()
    except sqlite3.Error:
        pass
    return {"attempts": 0, "tokens": 0}


def _parse_json_stdout(raw: str) -> dict[str, Any] | None:
    text = raw.strip()
    if not text:
        return None
    try:
        val = json.loads(text)
        return val if isinstance(val, dict) else None
    except json.JSONDecodeError:
        # Handle occasional trailing/leading lines by scanning JSON object lines from end.
        for line in reversed(text.splitlines()):
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                try:
                    val = json.loads(line)
                    if isinstance(val, dict):
                        return val
                except json.JSONDecodeError:
                    continue
        return None


# ---------------------------------------------------------------------------
# Isolated Sandbox Runner
# ---------------------------------------------------------------------------


class IsolatedAfSandbox:
    """Private `/tmp` HOME/XDG environment with enrolled zero-spend local stub provider."""

    def __init__(self, af_binary: Path, observer: MonotonicObserverServer) -> None:
        self.af_binary = af_binary.resolve(strict=True)
        self.observer = observer
        self._tempdir = tempfile.TemporaryDirectory(prefix="af-ga23-parallel-")
        self.root = Path(self._tempdir.name).resolve()
        self.root.chmod(0o700)

        self.home = self.root / "home"
        self.config_dir = self.root / "config"
        self.state_dir = self.root / "state"
        self.cache_dir = self.root / "cache"
        self.data_dir = self.root / "data"
        self.bin_dir = self.root / "bin"
        self.tmp_dir = self.root / "tmp"
        self.codex_home = self.root / "codex-home"
        self.work_dir = self.root / "work"

        for d in (
            self.home,
            self.config_dir,
            self.state_dir,
            self.cache_dir,
            self.data_dir,
            self.bin_dir,
            self.tmp_dir,
            self.codex_home,
            self.work_dir,
        ):
            d.mkdir(mode=0o700, parents=True, exist_ok=True)

        self.env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("AF_", "XDG_", "CODEX_"))
        }
        self.env["HOME"] = str(self.home)
        self.env["XDG_CONFIG_HOME"] = str(self.config_dir)
        self.env["XDG_STATE_HOME"] = str(self.state_dir)
        self.env["XDG_CACHE_HOME"] = str(self.cache_dir)
        self.env["XDG_DATA_HOME"] = str(self.data_dir)
        self.env["XDG_BIN_HOME"] = str(self.bin_dir)
        self.env["TMPDIR"] = str(self.tmp_dir)
        self.env["AF_SELF_OFFLINE"] = "1"
        self.env["NO_COLOR"] = "1"

        # Write stub worker script + wrapper executable
        self.stub_py = self.codex_home / "stub_worker.py"
        self.stub_py.write_text(STUB_WORKER_SOURCE, encoding="utf-8")
        self.stub_py.chmod(0o600)

        self.fake_codex = self.bin_dir / "fake-codex"
        wrapper = (
            "#!/bin/sh\n"
            f'exec {shlex.quote(sys.executable)} -I -B "$CODEX_HOME/stub_worker.py" "$@"\n'
        )
        self.fake_codex.write_text(wrapper, encoding="utf-8")
        self.fake_codex.chmod(0o755)

        self.allowed_codex_entries = {"stub_worker.py", "trial_config.json"}
        self.grant_id: str | None = None
        self.enrollment_info: dict[str, Any] = {}

    def provision(self) -> None:
        # Enroll local stub provider profile in isolated XDG_CONFIG_HOME/af/providers.d
        enroll = subprocess.run(
            [
                str(self.af_binary),
                "worker",
                "enroll-provider",
                "codex-subscription",
                "--local",
                "--name",
                "stub_codex",
                "--executable",
                str(self.fake_codex),
                "--home",
                str(self.codex_home),
                "--credential-ref",
                "codex-profile:ga23-stub",
                "--skip-probe",
                "--json",
            ],
            cwd=self.work_dir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if enroll.returncode != 0:
            raise RuntimeError(
                f"af worker enroll-provider failed ({enroll.returncode}): "
                f"{enroll.stdout}\n{enroll.stderr}"
            )
        self.enrollment_info = _parse_json_stdout(enroll.stdout) or {}
        profile_path_str = self.enrollment_info.get("path")
        if isinstance(profile_path_str, str) and profile_path_str:
            profile_path = Path(profile_path_str)
            raw_toml = profile_path.read_text(encoding="utf-8")
            raw_toml = re.sub(r"(?m)^max_input_tokens\s*=\s*\d+$", "max_input_tokens = 4096", raw_toml)
            raw_toml = re.sub(r"(?m)^max_output_tokens\s*=\s*\d+$", "max_output_tokens = 1024", raw_toml)
            profile_path.write_text(raw_toml, encoding="utf-8")
            profile_path.chmod(0o600)

        # Authorize unlimited read-only grant inside isolated sandbox (codex-subscription requires unlimited)
        grant = subprocess.run(
            [
                str(self.af_binary),
                "auth",
                "grant",
                "--providers",
                "codex-subscription",
                "--tokens",
                "unlimited",
                "--mode",
                "read-only",
                "--ttl",
                "1h",
                "--note",
                "ga23-local-zero-spend-measurement",
                "--json",
            ],
            cwd=self.work_dir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if grant.returncode != 0:
            raise RuntimeError(
                f"af auth grant failed ({grant.returncode}): {grant.stdout}\n{grant.stderr}"
            )
        grant_doc = _parse_json_stdout(grant.stdout) or {}
        self.grant_id = (
            (grant_doc.get("grant") or {}).get("id")
            or grant_doc.get("grant_id")
            or (grant_doc.get("scope") or {}).get("id")
            or grant_doc.get("id")
        )

    def write_trial_config(self, job_behaviors: dict[str, dict[str, Any]]) -> None:
        cfg_path = self.codex_home / "trial_config.json"
        cfg_path.write_text(
            json.dumps(
                {
                    "observer_url": self.observer.base_url,
                    "observer_token": self.observer.token,
                    "job_behaviors": job_behaviors,
                }
            ),
            encoding="utf-8",
        )
        cfg_path.chmod(0o600)

    def prepare_workflow(
        self,
        case_name: str,
        afl_source: str,
        inputs: dict[str, Any],
    ) -> tuple[Path, Path, Path]:
        case_dir = self.work_dir / case_name
        case_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        wf_path = case_dir / f"{case_name}.afl"
        env_path = case_dir / "afl.env.toml"
        inputs_path = case_dir / "inputs.json"
        wf_path.write_text(afl_source, encoding="utf-8")
        env_path.write_text(render_env_toml(), encoding="utf-8")
        inputs_path.write_text(json.dumps(inputs), encoding="utf-8")
        return wf_path, env_path, inputs_path

    def run_af_lang_run(
        self,
        wf_path: Path,
        env_path: Path,
        inputs_path: Path,
        *,
        timeout_s: float,
    ) -> dict[str, Any]:
        cmd = [
            str(self.af_binary),
            "lang",
            "run",
            str(wf_path),
            "--env",
            str(env_path),
            "--inputs",
            str(inputs_path),
            "--repo",
            "local/ga23",
            "--json",
        ]
        if self.grant_id:
            cmd.extend(["--grant", self.grant_id])

        started_ns = time.monotonic_ns()
        try:
            proc = subprocess.run(
                cmd,
                cwd=wf_path.parent,
                env=self.env,
                capture_output=True,
                text=True,
                timeout=timeout_s,
                check=False,
            )
            elapsed_ns = time.monotonic_ns() - started_ns
            return {
                "exit_code": proc.returncode,
                "timed_out_outer": False,
                "wall_elapsed_ns": elapsed_ns,
                "stdout_json": _parse_json_stdout(proc.stdout),
                "stdout_excerpt": proc.stdout.strip()[:800],
                "stderr_excerpt": proc.stderr.strip()[:800],
            }
        except subprocess.TimeoutExpired as exc:
            elapsed_ns = time.monotonic_ns() - started_ns
            return {
                "exit_code": -124,
                "timed_out_outer": True,
                "wall_elapsed_ns": elapsed_ns,
                "stdout_json": None,
                "stdout_excerpt": (exc.stdout or "")[:400] if isinstance(exc.stdout, str) else "",
                "stderr_excerpt": "outer_harness_timeout_expired",
            }

    def fetch_trace_json(self, run_id: str) -> dict[str, Any] | None:
        proc = subprocess.run(
            [str(self.af_binary), "lang", "trace", run_id, "--json"],
            cwd=self.work_dir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        if proc.returncode != 0:
            return None
        return _parse_json_stdout(proc.stdout)

    def fetch_status_json(self, run_id: str) -> dict[str, Any] | None:
        proc = subprocess.run(
            [str(self.af_binary), "lang", "status", run_id, "--json"],
            cwd=self.work_dir,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        if proc.returncode != 0:
            return None
        return _parse_json_stdout(proc.stdout)

    def close(self) -> None:
        self._tempdir.cleanup()


def _extract_accounting_and_outputs(
    run_result: dict[str, Any],
    sandbox: IsolatedAfSandbox,
) -> tuple[str | None, list[str] | None, dict[str, Any], str | None]:
    doc = run_result.get("stdout_json") or {}
    run_id = doc.get("run_id") if isinstance(doc.get("run_id"), str) else None
    trace = sandbox.fetch_trace_json(run_id) if run_id else None
    source = trace if isinstance(trace, dict) else doc

    run_status = source.get("status") if isinstance(source.get("status"), str) else None
    outputs = source.get("outputs")
    join_order = None
    if isinstance(outputs, dict) and isinstance(outputs.get("ordered"), list):
        join_order = outputs["ordered"]

    usage = source.get("usage") if isinstance(source.get("usage"), dict) else {}
    error_message = None
    if isinstance(doc.get("error"), str):
        error_message = doc["error"]
    elif isinstance(source.get("reason"), str):
        error_message = source["reason"]
    accounting = {
        "run_id": source.get("run_id"),
        "workflow_id": source.get("workflow_id"),
        "pin_digest": source.get("pin_digest"),
        "grant_id": source.get("grant_id") or sandbox.grant_id,
        "af_version": source.get("af_version"),
        "attempts": usage.get("attempts"),
        "tokens": usage.get("tokens"),
        "cost_microusd": usage.get("cost_microusd"),
        "unknown_usage": usage.get("unknown_usage"),
        "trace_verified": trace is not None,
    }
    return run_status, join_order, accounting, error_message


# ---------------------------------------------------------------------------
# Case Execution Suite
# ---------------------------------------------------------------------------


def run_installed_suite(
    af_binary: Path,
    *,
    selected_cases: list[str] | None = None,
    barrier_timeout_ms: int = 2500,
    overlap_hold_ms: int = 100,
    slot_hold_ms: int = 250,
    job_hold_ms: int = 60,
    step_timeout_s: int = 2,
    run_timeout_s: int = 30,
    source_sha: str | None = None,
) -> dict[str, Any]:
    """Execute the controlled scheduling & parallelism suite against a real `af` binary."""
    cases_to_run = list(selected_cases) if selected_cases else list(CASE_ORDER)
    af_resolved = af_binary.resolve(strict=True)
    af_sha256 = sha256_file(af_resolved)
    ver_proc = subprocess.run(
        [str(af_resolved), "--version"],
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    af_version = ver_proc.stdout.strip() if ver_proc.returncode == 0 else "unknown"

    observer = MonotonicObserverServer()
    sandbox = IsolatedAfSandbox(af_resolved, observer)
    case_records: dict[str, dict[str, Any]] = {}
    try:
        sandbox.provision()

        # 1. Limit 2 via for_each(..., parallel: 2)
        if "limit_2_for_each" in cases_to_run:
            trial = observer.begin_trial(
                barrier_enabled=True,
                barrier_target=2,
                barrier_timeout_ms=barrier_timeout_ms,
                overlap_hold_ms=overlap_hold_ms,
                slot_hold_ms=slot_hold_ms,
                job_hold_ms=job_hold_ms,
            )
            sandbox.write_trial_config({})
            wf, env_p, inp = sandbox.prepare_workflow(
                "limit_2_for_each",
                render_foreach_workflow("ga23_limit2_foreach", parallel_limit=2),
                {"items": list(DEFAULT_JOBS)},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            raw_case = {
                "construct": "for_each",
                "configured_limit": 2,
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "barrier_enabled": True,
                "barrier_timeout_ms": barrier_timeout_ms,
                "barrier_arrivals": snap["barrier_arrivals"],
                "barrier_satisfied": snap["barrier_satisfied"],
                "barrier_timed_out": snap["barrier_timed_out"],
                "live_peak_observed": snap["live_peak_observed"],
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=20),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_limit_2_case(raw_case)
            case_records["limit_2_for_each"] = raw_case

        # 2. Limit 2 via parallel(max_concurrency: 2)
        if "limit_2_parallel" in cases_to_run:
            trial = observer.begin_trial(
                barrier_enabled=True,
                barrier_target=2,
                barrier_timeout_ms=barrier_timeout_ms,
                overlap_hold_ms=overlap_hold_ms,
                slot_hold_ms=slot_hold_ms,
                job_hold_ms=job_hold_ms,
            )
            sandbox.write_trial_config({})
            wf, env_p, inp = sandbox.prepare_workflow(
                "limit_2_parallel",
                render_parallel_workflow("ga23_limit2_parallel", max_concurrency=2),
                {"job1": DEFAULT_JOBS[0], "job2": DEFAULT_JOBS[1], "job3": DEFAULT_JOBS[2]},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            raw_case = {
                "construct": "parallel",
                "configured_limit": 2,
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "barrier_enabled": True,
                "barrier_timeout_ms": barrier_timeout_ms,
                "barrier_arrivals": snap["barrier_arrivals"],
                "barrier_satisfied": snap["barrier_satisfied"],
                "barrier_timed_out": snap["barrier_timed_out"],
                "live_peak_observed": snap["live_peak_observed"],
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=20),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_limit_2_case(raw_case)
            case_records["limit_2_parallel"] = raw_case

        # 3. Limit 1 via for_each(..., parallel: 1) — pair barrier DISABLED, asymmetric holds
        if "limit_1_for_each" in cases_to_run:
            trial = observer.begin_trial(
                barrier_enabled=False,
                job_hold_ms=job_hold_ms,
                per_job_hold_ms={
                    DEFAULT_JOBS[0]: job_hold_ms + 40,
                    DEFAULT_JOBS[1]: max(20, job_hold_ms - 20),
                    DEFAULT_JOBS[2]: job_hold_ms,
                },
            )
            sandbox.write_trial_config({})
            wf, env_p, inp = sandbox.prepare_workflow(
                "limit_1_for_each",
                render_foreach_workflow("ga23_limit1_foreach", parallel_limit=1),
                {"items": list(DEFAULT_JOBS)},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            raw_case = {
                "construct": "for_each",
                "configured_limit": 1,
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "barrier_enabled": False,
                "live_peak_observed": snap["live_peak_observed"],
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=20),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_limit_1_case(raw_case)
            case_records["limit_1_for_each"] = raw_case

        # 4. Sequential control baseline (3 explicit steps)
        if "sequential_control" in cases_to_run:
            trial = observer.begin_trial(
                barrier_enabled=False,
                job_hold_ms=job_hold_ms,
            )
            sandbox.write_trial_config({})
            wf, env_p, inp = sandbox.prepare_workflow(
                "sequential_control",
                render_sequential_workflow("ga23_sequential_control"),
                {"job1": DEFAULT_JOBS[0], "job2": DEFAULT_JOBS[1], "job3": DEFAULT_JOBS[2]},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            raw_case = {
                "construct": "sequential_steps",
                "configured_limit": 1,
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "barrier_enabled": False,
                "live_peak_observed": snap["live_peak_observed"],
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=20),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_limit_1_case(raw_case)
            case_records["sequential_control"] = raw_case

        # 5. Timeout propagation & process-group reaping
        if "timeout_propagation" in cases_to_run:
            prior_runs = {rid for rid, _ in list_store_runs(sandbox.state_dir)}
            hung_sleep_s = max(step_timeout_s + 10, 12)
            trial = observer.begin_trial(barrier_enabled=False, job_hold_ms=30)
            sandbox.write_trial_config(
                {"job-2": {"mode": "timeout", "sleep_s": hung_sleep_s}}
            )
            wf, env_p, inp = sandbox.prepare_workflow(
                "timeout_propagation",
                render_foreach_workflow(
                    "ga23_timeout_propagation",
                    parallel_limit=2,
                    step_timeout_s=step_timeout_s,
                    include_cleanup=False,
                ),
                {"items": list(DEFAULT_JOBS)},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            new_runs = [pair for pair in list_store_runs(sandbox.state_dir) if pair[0] not in prior_runs]
            if new_runs and not accounting.get("run_id"):
                rid, pdig = new_runs[-1]
                accounting["run_id"] = rid
                accounting["pin_digest"] = pdig
                counts = query_store_attempt_counts(sandbox.state_dir, rid)
                accounting["attempts"] = counts["attempts"]
                accounting["tokens"] = counts["tokens"]
                st_doc = sandbox.fetch_status_json(rid)
                if st_doc and run_status is None:
                    run_status = st_doc.get("status")
            raw_case = {
                "construct": "for_each",
                "configured_limit": 2,
                "step_timeout_s": step_timeout_s,
                "timeout_job": "job-2",
                "hung_sleep_ns": hung_sleep_s * 1_000_000_000,
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=step_timeout_s),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "cleanup_hook_observed": len(snap["cleanup_events"]) > 0,
                "cleanup_events": snap["cleanup_events"],
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_timeout_case(raw_case)
            case_records["timeout_propagation"] = raw_case

        # 6. Error propagation & cleanup observation
        if "error_propagation" in cases_to_run:
            prior_runs = {rid for rid, _ in list_store_runs(sandbox.state_dir)}
            trial = observer.begin_trial(barrier_enabled=False, job_hold_ms=30)
            sandbox.write_trial_config({"job-2": {"mode": "error", "hold_ms": 30}})
            wf, env_p, inp = sandbox.prepare_workflow(
                "error_propagation",
                render_foreach_workflow(
                    "ga23_error_propagation",
                    parallel_limit=2,
                    step_timeout_s=15,
                    include_cleanup=False,
                ),
                {"items": list(DEFAULT_JOBS)},
            )
            res = sandbox.run_af_lang_run(wf, env_p, inp, timeout_s=run_timeout_s)
            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            run_status, join_order, accounting, error_message = _extract_accounting_and_outputs(
                res, sandbox
            )
            new_runs = [pair for pair in list_store_runs(sandbox.state_dir) if pair[0] not in prior_runs]
            if new_runs and not accounting.get("run_id"):
                rid, pdig = new_runs[-1]
                accounting["run_id"] = rid
                accounting["pin_digest"] = pdig
                counts = query_store_attempt_counts(sandbox.state_dir, rid)
                accounting["attempts"] = counts["attempts"]
                accounting["tokens"] = counts["tokens"]
                st_doc = sandbox.fetch_status_json(rid)
                if st_doc and run_status is None:
                    run_status = st_doc.get("status")
            raw_case = {
                "construct": "for_each",
                "configured_limit": 2,
                "error_job": "job-2",
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "exit_code": res["exit_code"],
                "run_status": run_status,
                "error_message": error_message,
                "wall_elapsed_ns": res["wall_elapsed_ns"],
                "join_output_order": join_order,
                "budgets": _make_budgets(step_timeout_s=15),
                "accounting": accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": check_sqlite_integrity(sandbox.state_dir),
                "cleanup_hook_observed": len(snap["cleanup_events"]) > 0,
                "cleanup_events": snap["cleanup_events"],
                "observations": snap["observations"],
                "stderr_excerpt": res["stderr_excerpt"],
            }
            raw_case["evaluation"] = evaluate_error_case(raw_case)
            case_records["error_propagation"] = raw_case

        # 7. Cancellation (SIGTERM) & zero-orphan / SQLite integrity check
        if "cancellation_and_cleanup" in cases_to_run:
            prior_runs = {rid for rid, _ in list_store_runs(sandbox.state_dir)}
            trial = observer.begin_trial(barrier_enabled=False, job_hold_ms=30)
            sandbox.write_trial_config({"job-1": {"mode": "cancel_hold", "sleep_s": 20.0}})
            wf, env_p, inp = sandbox.prepare_workflow(
                "cancellation_and_cleanup",
                render_foreach_workflow(
                    "ga23_cancellation_cleanup",
                    parallel_limit=2,
                    step_timeout_s=25,
                    include_cleanup=False,
                ),
                {"items": list(DEFAULT_JOBS)},
            )
            cmd = [
                str(sandbox.af_binary),
                "lang",
                "run",
                str(wf),
                "--env",
                str(env_p),
                "--inputs",
                str(inp),
                "--repo",
                "local/ga23",
                "--json",
            ]
            if sandbox.grant_id:
                cmd.extend(["--grant", sandbox.grant_id])

            max_shutdown_s = 8.0
            proc = subprocess.Popen(
                cmd,
                cwd=wf.parent,
                env=sandbox.env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            signal_sent = None
            signal_sent_ns = None
            shutdown_duration_ns = None
            try:
                started = trial.wait_for_job_start("job-1", timeout_s=15.0)
                if started:
                    time.sleep(0.15)
                    signal_sent_ns = time.monotonic_ns()
                    proc.send_signal(signal.SIGTERM)
                    signal_sent = "SIGTERM"
                stdout_raw, stderr_raw = proc.communicate(timeout=max_shutdown_s + 2.0)
                ended_ns = time.monotonic_ns()
                if signal_sent_ns is not None:
                    shutdown_duration_ns = ended_ns - signal_sent_ns
                exit_code = proc.returncode
            except subprocess.TimeoutExpired:
                proc.kill()
                stdout_raw, stderr_raw = proc.communicate(timeout=5.0)
                ended_ns = time.monotonic_ns()
                if signal_sent_ns is not None:
                    shutdown_duration_ns = ended_ns - signal_sent_ns
                exit_code = proc.returncode

            snap = trial.snapshot()
            cleanup = check_cleanup_hygiene(
                snap["tracked_pids"], sandbox.codex_home, sandbox.allowed_codex_entries
            )
            sqlite_ok = check_sqlite_integrity(sandbox.state_dir)
            parsed_out = _parse_json_stdout(stdout_raw) or {}
            cancel_accounting: dict[str, Any] = {
                "run_id": None,
                "pin_digest": None,
                "grant_id": sandbox.grant_id,
                "attempts": None,
                "tokens": None,
            }
            cancel_status = parsed_out.get("status")
            new_runs = [pair for pair in list_store_runs(sandbox.state_dir) if pair[0] not in prior_runs]
            if new_runs:
                rid, pdig = new_runs[-1]
                counts = query_store_attempt_counts(sandbox.state_dir, rid)
                cancel_accounting.update(
                    {
                        "run_id": rid,
                        "pin_digest": pdig,
                        "attempts": counts["attempts"],
                        "tokens": counts["tokens"],
                    }
                )
                st_doc = sandbox.fetch_status_json(rid)
                if st_doc and cancel_status is None:
                    cancel_status = st_doc.get("status")
            raw_case = {
                "construct": "for_each",
                "configured_limit": 2,
                "cancel_job": "job-1",
                "expected_jobs": list(DEFAULT_JOBS),
                "expected_clock_id": observer.clock_id,
                "signal_sent": signal_sent,
                "exit_code": exit_code,
                "run_status": cancel_status,
                "shutdown_duration_ns": shutdown_duration_ns,
                "max_shutdown_ns": int(max_shutdown_s * 1_000_000_000),
                "budgets": _make_budgets(step_timeout_s=25),
                "accounting": cancel_accounting,
                "cleanup_check": cleanup,
                "sqlite_integrity_ok": sqlite_ok,
                "observations": snap["observations"],
                "stderr_excerpt": stderr_raw.strip()[:800],
            }
            raw_case["evaluation"] = evaluate_cancellation_case(raw_case)
            case_records["cancellation_and_cleanup"] = raw_case

        case_verdicts = {name: rec["evaluation"]["verdict"] for name, rec in case_records.items()}
        overall = aggregate_verdict(case_verdicts)

        doc = {
            "schema": SCHEMA_VERSION,
            "generated_utc": utc_now_iso(),
            "policy": {
                "speedup_inference_prohibited": True,
                "public_performance_claim": False,
                "clock_source_requirement": "single_process_time_monotonic_ns",
            },
            "environment": {
                "os": platform.system(),
                "arch": platform.machine(),
                "python_version": platform.python_version(),
                "af_version": af_version,
                "af_binary_sha256": af_sha256,
                "source_sha": source_sha,
                "provider_backend": "codex-subscription",
                "provider_mode": "local_stub_zero_spend",
            },
            "observer": {
                "clock_id": observer.clock_id,
                "clock_type": CLOCK_TYPE,
                "single_process_observer": True,
                "origin_ns": observer.origin_ns,
            },
            "verdict": overall,
            "summary": {
                "total_cases": len(case_records),
                "passed": sum(1 for v in case_verdicts.values() if v == VERDICT_PASS),
                "failed": sum(1 for v in case_verdicts.values() if v == VERDICT_FAIL),
                "inconclusive": sum(1 for v in case_verdicts.values() if v == VERDICT_INCONCLUSIVE),
                "passed_cases": [k for k, v in case_verdicts.items() if v == VERDICT_PASS],
                "failed_cases": [k for k, v in case_verdicts.items() if v == VERDICT_FAIL],
                "inconclusive_cases": [k for k, v in case_verdicts.items() if v == VERDICT_INCONCLUSIVE],
            },
            "cases": case_records,
            "notes": [
                "Raw monotonic intervals only; speedup inference is explicitly prohibited.",
                "Any public performance statement requires a separate supported measurement.",
            ],
        }

        replacements = [
            (str(sandbox.root), "<scratch>"),
            (str(af_resolved), "<af-binary>"),
            (str(Path.home()), "<home>"),
        ]
        # Also catch macOS /private/var vs /var aliases of scratch root.
        if str(sandbox.root).startswith("/private/"):
            replacements.append((str(sandbox.root)[len("/private") :], "<scratch>"))

        redacted = redact_paths(doc, replacements)
        schema_errors = validate_measurement_document(
            redacted,
            forbidden_substrings=[str(sandbox.root), str(Path.home())],
        )
        if schema_errors:
            raise RuntimeError(f"measurement output failed self-validation: {schema_errors}")
        return redacted
    finally:
        sandbox.close()
        observer.close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--af",
        "--af-bin",
        dest="af",
        type=Path,
        help="Path to the installed `af` executable.",
    )
    parser.add_argument(
        "--evaluate",
        type=Path,
        help="Validate and recompute an existing `af-parallelism-measurement/1` JSON report offline.",
    )
    parser.add_argument("--out", type=Path, help="Write JSON report to this path.")
    parser.add_argument("--source-sha", help="Optional source commit SHA recorded in metadata.")
    parser.add_argument(
        "--cases",
        help=f"Comma-separated subset of cases (default: all: {','.join(CASE_ORDER)}).",
    )
    parser.add_argument("--barrier-timeout-ms", type=int, default=2500)
    parser.add_argument("--overlap-hold-ms", type=int, default=100)
    parser.add_argument("--slot-hold-ms", type=int, default=250)
    parser.add_argument("--job-hold-ms", type=int, default=60)
    parser.add_argument("--step-timeout-s", type=int, default=2)
    parser.add_argument("--run-timeout-s", type=int, default=30)
    parser.add_argument("--pretty", action="store_true", help="Pretty-print JSON output.")
    args = parser.parse_args(argv)

    if args.evaluate is not None:
        try:
            raw = json.loads(args.evaluate.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
            sys.stderr.write(
                json.dumps(
                    {
                        "valid": False,
                        "verdict": VERDICT_INCONCLUSIVE,
                        "errors": [f"malformed_json_or_io:{type(exc).__name__}"],
                    }
                )
                + "\n"
            )
            return 2
        errors = validate_measurement_document(raw)
        if errors:
            sys.stderr.write(
                json.dumps(
                    {
                        "valid": False,
                        "verdict": VERDICT_INCONCLUSIVE,
                        "errors": errors,
                    }
                )
                + "\n"
            )
            return 2
        return verdict_exit_code(raw["verdict"])

    if args.af is None:
        parser.error("--af is required unless --evaluate is given")

    selected = None
    if args.cases:
        selected = [c.strip() for c in args.cases.split(",") if c.strip()]
        unknown = [c for c in selected if c not in CASE_ORDER]
        if unknown:
            parser.error(f"unknown cases: {', '.join(unknown)}")

    report = run_installed_suite(
        args.af,
        selected_cases=selected,
        barrier_timeout_ms=args.barrier_timeout_ms,
        overlap_hold_ms=args.overlap_hold_ms,
        slot_hold_ms=args.slot_hold_ms,
        job_hold_ms=args.job_hold_ms,
        step_timeout_s=args.step_timeout_s,
        run_timeout_s=args.run_timeout_s,
        source_sha=args.source_sha,
    )

    rendered = json.dumps(report, indent=2 if args.pretty else None, sort_keys=False) + "\n"
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(rendered, encoding="utf-8")
    sys.stdout.write(rendered)
    return verdict_exit_code(report["verdict"])


if __name__ == "__main__":
    raise SystemExit(main())
