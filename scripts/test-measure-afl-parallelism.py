#!/usr/bin/env python3
"""Unit and adversarial negative-control tests for scripts/measure-afl-parallelism.py."""

from __future__ import annotations

import copy
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
import urllib.request

sys.dont_write_bytecode = True

SCRIPT_PATH = Path(__file__).with_name("measure-afl-parallelism.py")


def _load_module():
    spec = importlib.util.spec_from_file_location("measure_afl_parallelism", str(SCRIPT_PATH))
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


MOD = _load_module()


def _obs(
    job_id: str,
    start_ns: int,
    end_ns: int | None,
    *,
    clock_id: str = "observer:testclock",
    clock_type: str = MOD.CLOCK_TYPE,
) -> dict:
    return {
        "job_id": job_id,
        "clock_id": clock_id,
        "clock_type": clock_type,
        "start_ns": start_ns,
        "end_ns": end_ns,
        "duration_ns": (end_ns - start_ns) if end_ns is not None else None,
    }


def _clean_accounting(attempts: int = 3, tokens: int = 450) -> dict:
    return {
        "run_id": "run-test-001",
        "workflow_id": "ga23_test",
        "pin_digest": "sha256:" + "a" * 64,
        "grant_id": "grant-test-001",
        "af_version": "0.16.0",
        "attempts": attempts,
        "tokens": tokens,
        "cost_microusd": 0,
        "unknown_usage": False,
        "trace_verified": True,
    }


def _clean_hygiene(tracked: int = 3) -> dict:
    return {
        "checked": True,
        "tracked_pid_count": tracked,
        "leaked_pids": [],
        "leaked_temp_paths": [],
    }


def _post_observer(url: str, token: str, payload: dict) -> dict:
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "X-Observer-Token": token},
        method="POST",
    )
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=10.0) as resp:
        return json.loads(resp.read().decode("utf-8"))


class IntervalMathTests(unittest.TestCase):
    def test_touching_endpoints_have_peak_one_and_no_overlap(self) -> None:
        intervals = [
            _obs("job-1", 100, 200),
            _obs("job-2", 200, 300),
            _obs("job-3", 300, 400),
        ]
        self.assertEqual(MOD.compute_peak_concurrency(intervals), 1)
        pairs = MOD.compute_pairwise_overlaps(intervals)
        self.assertEqual(len(pairs), 3)
        self.assertFalse(any(p["strict_overlap"] for p in pairs))
        self.assertTrue(all(p["overlap_ns"] == 0 for p in pairs))

    def test_strict_overlap_of_two_and_third_waits_for_capacity(self) -> None:
        intervals = [
            _obs("job-1", 100, 300),
            _obs("job-2", 150, 450),
            _obs("job-3", 300, 400),
        ]
        self.assertEqual(MOD.compute_peak_concurrency(intervals), 2)
        pairs = {(p["job_a"], p["job_b"]): p for p in MOD.compute_pairwise_overlaps(intervals)}
        self.assertTrue(pairs[("job-1", "job-2")]["strict_overlap"])
        self.assertEqual(pairs[("job-1", "job-2")]["overlap_ns"], 150)
        self.assertFalse(pairs[("job-1", "job-3")]["strict_overlap"])
        self.assertTrue(pairs[("job-2", "job-3")]["strict_overlap"])
        self.assertEqual(pairs[("job-2", "job-3")]["overlap_ns"], 100)

    def test_three_simultaneous_intervals_have_peak_three(self) -> None:
        intervals = [
            _obs("job-1", 100, 500),
            _obs("job-2", 120, 480),
            _obs("job-3", 200, 300),
        ]
        self.assertEqual(MOD.compute_peak_concurrency(intervals), 3)

    def test_zero_duration_interval_edge_cases(self) -> None:
        self.assertEqual(MOD.compute_peak_concurrency([]), 0)
        self.assertEqual(MOD.compute_peak_concurrency([_obs("job-1", 10, 10)]), 1)
        self.assertEqual(
            MOD.compute_peak_concurrency([_obs("job-1", 10, 30), _obs("job-2", 20, 20)]),
            2,
        )
        self.assertEqual(
            MOD.compute_peak_concurrency([_obs("job-1", 10, 20), _obs("job-2", 20, 20)]),
            1,
        )

    def test_compute_peak_rejects_non_monotonic_interval(self) -> None:
        with self.assertRaises(ValueError):
            MOD.compute_peak_concurrency([_obs("job-1", 200, 100)])


class LimitEvaluationPositiveAndNegativeTests(unittest.TestCase):
    def _base_limit_2_case(self, observations: list[dict]) -> dict:
        return {
            "construct": "for_each",
            "configured_limit": 2,
            "expected_jobs": ["job-1", "job-2", "job-3"],
            "expected_clock_id": "observer:testclock",
            "barrier_enabled": True,
            "exit_code": 0,
            "run_status": "succeeded",
            "join_output_order": ["job-1", "job-2", "job-3"],
            "accounting": _clean_accounting(),
            "cleanup_check": _clean_hygiene(),
            "observations": observations,
        }

    def _base_limit_1_case(self, observations: list[dict]) -> dict:
        return {
            "construct": "for_each",
            "configured_limit": 1,
            "expected_jobs": ["job-1", "job-2", "job-3"],
            "expected_clock_id": "observer:testclock",
            "barrier_enabled": False,
            "exit_code": 0,
            "run_status": "succeeded",
            "join_output_order": ["job-1", "job-2", "job-3"],
            "accounting": _clean_accounting(),
            "cleanup_check": _clean_hygiene(),
            "observations": observations,
        }

    def test_limit_2_passes_even_when_second_finishes_before_first(self) -> None:
        # job-2 finishes at 220 while job-1 holds until 400; job-3 starts at 230 >= min(400, 220).
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 400),
                _obs("job-2", 120, 220),
                _obs("job-3", 230, 350),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_PASS)
        self.assertEqual(ev["reasons"], [])
        self.assertEqual(ev["peak_concurrency"], 2)
        self.assertTrue(ev["first_pair_overlapped"])
        self.assertEqual(ev["first_pair_overlap_ns"], 100)
        self.assertTrue(ev["third_waited_for_capacity"])
        self.assertEqual(ev["third_wait_gap_ns"], 10)

    def test_limit_2_no_overlap_peak_one_fails(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 200),
                _obs("job-2", 210, 310),
                _obs("job-3", 320, 420),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertEqual(ev["peak_concurrency"], 1)
        self.assertIn("limit_2_peak_below_expected:1<2", ev["reasons"])
        self.assertIn("limit_2_first_pair_no_overlap", ev["reasons"])

    def test_limit_2_peak_three_exceeds_limit_fails(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 400),
                _obs("job-2", 120, 420),
                _obs("job-3", 150, 350),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertEqual(ev["peak_concurrency"], 3)
        self.assertIn("peak_exceeded_configured_limit:3>2", ev["reasons"])
        self.assertIn("limit_2_third_job_did_not_wait_for_capacity", ev["reasons"])

    def test_limit_1_passes_with_zero_overlap_and_barrier_disabled(self) -> None:
        case = self._base_limit_1_case(
            [
                _obs("job-1", 100, 250),
                _obs("job-2", 260, 300),
                _obs("job-3", 310, 400),
            ]
        )
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_PASS)
        self.assertEqual(ev["peak_concurrency"], 1)
        self.assertFalse(ev["any_overlap"])

    def test_limit_1_with_overlap_fails(self) -> None:
        case = self._base_limit_1_case(
            [
                _obs("job-1", 100, 250),
                _obs("job-2", 200, 350),
                _obs("job-3", 360, 450),
            ]
        )
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertEqual(ev["peak_concurrency"], 2)
        self.assertTrue(ev["any_overlap"])
        self.assertIn("peak_exceeded_configured_limit:2>1", ev["reasons"])
        self.assertIn("overlap_detected_at_limit_1", ev["reasons"])

    def test_limit_1_with_pair_barrier_enabled_fails(self) -> None:
        case = self._base_limit_1_case(
            [
                _obs("job-1", 100, 200),
                _obs("job-2", 210, 310),
                _obs("job-3", 320, 420),
            ]
        )
        case["barrier_enabled"] = True
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertIn("pair_barrier_must_be_disabled_at_limit_1", ev["reasons"])

    def test_unsynchronized_dual_clock_ids_is_inconclusive(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 300, clock_id="host-a:mono"),
                _obs("job-2", 150, 450, clock_id="host-a:mono"),
                _obs("job-3", 310, 410, clock_id="host-b:mono"),
            ]
        )
        case["expected_clock_id"] = None
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("unsynchronized_or_mixed_clock_sources", ev["reasons"])
        self.assertEqual(MOD.verdict_exit_code(ev["verdict"]), 2)

    def test_non_monotonic_end_before_start_is_inconclusive(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 300, 100),
                _obs("job-2", 150, 450),
                _obs("job-3", 310, 410),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("non_monotonic_timestamp:job-1", ev["reasons"])

    def test_wall_clock_type_is_inconclusive(self) -> None:
        case = self._base_limit_1_case(
            [
                _obs("job-1", 100, 200, clock_type="time.time_ns"),
                _obs("job-2", 210, 310, clock_type="time.time_ns"),
                _obs("job-3", 320, 420, clock_type="time.time_ns"),
            ]
        )
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertTrue(any(r.startswith("invalid_clock_type:") for r in ev["reasons"]))

    def test_missing_observation_two_of_three_jobs_is_inconclusive(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 300),
                _obs("job-2", 150, 450),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("missing_job_observation:job-3", ev["reasons"])

    def test_missing_end_timestamp_is_inconclusive(self) -> None:
        case = self._base_limit_2_case(
            [
                _obs("job-1", 100, 300),
                _obs("job-2", 150, 450),
                _obs("job-3", 310, None),
            ]
        )
        ev = MOD.evaluate_limit_2_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("missing_end_ns:job-3", ev["reasons"])

    def test_inconsistent_duration_and_duplicate_jobs_are_inconclusive(self) -> None:
        bad_dur = _obs("job-1", 100, 300)
        bad_dur["duration_ns"] = 999
        case = self._base_limit_1_case(
            [bad_dur, _obs("job-2", 310, 400), _obs("job-3", 410, 500)]
        )
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("inconsistent_duration_ns:job-1", ev["reasons"])

        dup = self._base_limit_1_case(
            [_obs("job-1", 100, 200), _obs("job-1", 210, 310), _obs("job-2", 320, 400)]
        )
        ev_dup = MOD.evaluate_limit_1_case(dup)
        self.assertEqual(ev_dup["verdict"], MOD.VERDICT_INCONCLUSIVE)
        self.assertIn("duplicate_job_observation:job-1", ev_dup["reasons"])

    def test_leaked_child_pid_and_temp_file_fail_cleanup_check(self) -> None:
        case = self._base_limit_1_case(
            [_obs("job-1", 100, 200), _obs("job-2", 210, 310), _obs("job-3", 320, 420)]
        )
        case["cleanup_check"] = {
            "checked": True,
            "tracked_pid_count": 3,
            "leaked_pids": [42424],
            "leaked_temp_paths": [".tmp-orphaned"],
        }
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertIn("leaked_child_processes:42424", ev["reasons"])
        self.assertIn("leaked_temp_files:1", ev["reasons"])

    def test_join_output_order_and_accounting_failures(self) -> None:
        case = self._base_limit_1_case(
            [_obs("job-1", 100, 200), _obs("job-2", 210, 310), _obs("job-3", 320, 420)]
        )
        case["join_output_order"] = ["job-2", "job-1", "job-3"]
        case["accounting"]["tokens"] = 0
        ev = MOD.evaluate_limit_1_case(case)
        self.assertEqual(ev["verdict"], MOD.VERDICT_FAIL)
        self.assertTrue(any(r.startswith("join_output_order_mismatch:") for r in ev["reasons"]))
        self.assertIn("missing_or_zero_recorded_tokens:0", ev["reasons"])


class ControlCaseEvaluationTests(unittest.TestCase):
    def test_timeout_case_pass_and_negative_controls(self) -> None:
        ok_case = {
            "timeout_job": "job-2",
            "expected_jobs": ["job-1", "job-2", "job-3"],
            "expected_clock_id": "observer:testclock",
            "exit_code": 1,
            "run_status": "failed",
            "join_output_order": None,
            "wall_elapsed_ns": 2_400_000_000,
            "hung_sleep_ns": 12_000_000_000,
            "cleanup_check": _clean_hygiene(2),
            "cleanup_hook_observed": True,
            "observations": [_obs("job-1", 100, 200), _obs("job-2", 210, None)],
        }
        self.assertEqual(MOD.evaluate_timeout_case(ok_case)["verdict"], MOD.VERDICT_PASS)

        # Negative: exited 0 or hung past sleep bound
        bad = copy.deepcopy(ok_case)
        bad["exit_code"] = 0
        bad["run_status"] = "succeeded"
        bad["wall_elapsed_ns"] = 13_000_000_000
        ev_bad = MOD.evaluate_timeout_case(bad)
        self.assertEqual(ev_bad["verdict"], MOD.VERDICT_FAIL)
        self.assertIn("timeout_exited_zero", ev_bad["reasons"])
        self.assertIn("timeout_reported_succeeded", ev_bad["reasons"])

        # Negative: timeout job never observed -> INCONCLUSIVE
        missing = copy.deepcopy(ok_case)
        missing["observations"] = [_obs("job-1", 100, 200)]
        self.assertEqual(MOD.evaluate_timeout_case(missing)["verdict"], MOD.VERDICT_INCONCLUSIVE)

    def test_error_case_pass_and_negative_controls(self) -> None:
        ok_case = {
            "error_job": "job-2",
            "expected_jobs": ["job-1", "job-2", "job-3"],
            "expected_clock_id": "observer:testclock",
            "exit_code": 1,
            "run_status": "failed",
            "join_output_order": None,
            "cleanup_check": _clean_hygiene(2),
            "cleanup_hook_observed": True,
            "observations": [_obs("job-1", 100, 200), _obs("job-2", 210, 260)],
        }
        self.assertEqual(MOD.evaluate_error_case(ok_case)["verdict"], MOD.VERDICT_PASS)

        bad = copy.deepcopy(ok_case)
        bad["join_output_order"] = ["job-1", "job-2", "job-3"]
        ev_bad = MOD.evaluate_error_case(bad)
        self.assertEqual(ev_bad["verdict"], MOD.VERDICT_FAIL)
        self.assertIn("error_emitted_join_output", ev_bad["reasons"])

    def test_cancellation_case_pass_and_negative_controls(self) -> None:
        ok_case = {
            "cancel_job": "job-1",
            "expected_jobs": ["job-1", "job-2", "job-3"],
            "expected_clock_id": "observer:testclock",
            "signal_sent": "SIGTERM",
            "exit_code": -15,
            "run_status": None,
            "shutdown_duration_ns": 350_000_000,
            "max_shutdown_ns": 8_000_000_000,
            "cleanup_check": _clean_hygiene(2),
            "sqlite_integrity_ok": True,
            "observations": [_obs("job-1", 100, None)],
        }
        self.assertEqual(MOD.evaluate_cancellation_case(ok_case)["verdict"], MOD.VERDICT_PASS)

        bad = copy.deepcopy(ok_case)
        bad["sqlite_integrity_ok"] = False
        bad["cleanup_check"]["leaked_pids"] = [8888]
        ev_bad = MOD.evaluate_cancellation_case(bad)
        self.assertEqual(ev_bad["verdict"], MOD.VERDICT_FAIL)
        self.assertIn("sqlite_integrity_failed_after_cancellation", ev_bad["reasons"])
        self.assertIn("leaked_child_processes:8888", ev_bad["reasons"])


class SchemaPolicyRedactionAndLiveObserverTests(unittest.TestCase):
    def _sample_doc(self, verdict: str = MOD.VERDICT_PASS) -> dict:
        return {
            "schema": MOD.SCHEMA_VERSION,
            "generated_utc": "2026-12-29T12:00:00Z",
            "policy": {
                "speedup_inference_prohibited": True,
                "public_performance_claim": False,
                "clock_source_requirement": "single_process_time_monotonic_ns",
            },
            "environment": {"os": "Darwin", "arch": "arm64"},
            "observer": {
                "clock_id": "observer:abc123",
                "clock_type": MOD.CLOCK_TYPE,
                "single_process_observer": True,
                "origin_ns": 1000,
            },
            "verdict": verdict,
            "cases": {
                "limit_1_for_each": {"evaluation": {"verdict": verdict}},
            },
        }

    def test_schema_validation_rejects_speedup_keys_and_unredacted_paths(self) -> None:
        doc = self._sample_doc()
        self.assertEqual(MOD.validate_measurement_document(doc), [])

        with_speedup = copy.deepcopy(doc)
        with_speedup["cases"]["limit_1_for_each"]["speedup_ratio"] = 1.9
        errs = MOD.validate_measurement_document(with_speedup)
        self.assertTrue(any("forbidden_speedup_key" in e for e in errs))

        leaked = copy.deepcopy(doc)
        leaked["cases"]["limit_1_for_each"]["stderr_excerpt"] = "error in /Users/alice/secret"
        errs_leak = MOD.validate_measurement_document(
            leaked, forbidden_substrings=["/Users/alice"]
        )
        self.assertTrue(any("unredacted_path" in e for e in errs_leak))

        redacted = MOD.redact_paths(leaked, [("/Users/alice", "<home>")])
        self.assertEqual(
            MOD.validate_measurement_document(redacted, forbidden_substrings=["/Users/alice"]),
            [],
        )
        self.assertEqual(
            redacted["cases"]["limit_1_for_each"]["stderr_excerpt"],
            "error in <home>/secret",
        )

    def test_live_monotonic_observer_barrier_limit_2_overlap_and_limit_1_serial(self) -> None:
        observer = MOD.MonotonicObserverServer()
        try:
            # 1) Simulate a genuine concurrency=2 scheduler via Semaphore(2)
            trial2 = observer.begin_trial(
                barrier_enabled=True,
                barrier_target=2,
                barrier_timeout_ms=2000,
                overlap_hold_ms=60,
                slot_hold_ms=160,
                job_hold_ms=40,
            )
            sem2 = threading.Semaphore(2)

            def run_job(job_id: str, sem: threading.Semaphore) -> None:
                with sem:
                    reply = _post_observer(
                        f"{observer.base_url}/start",
                        observer.token,
                        {"job_id": job_id, "worker_pid": 0, "descendant_pids": []},
                    )
                    hold_ms = int(reply.get("hold_ms", 0))
                    if hold_ms > 0:
                        time.sleep(hold_ms / 1000.0)
                    _post_observer(
                        f"{observer.base_url}/end",
                        observer.token,
                        {"job_id": job_id, "outcome": "ok"},
                    )

            threads = [
                threading.Thread(target=run_job, args=(jid, sem2))
                for jid in ("job-1", "job-2", "job-3")
            ]
            for idx, t in enumerate(threads):
                t.start()
                if idx == 1:
                    time.sleep(0.01)
            for t in threads:
                t.join(timeout=5.0)

            snap2 = trial2.snapshot()
            self.assertTrue(snap2["barrier_satisfied"])
            self.assertFalse(snap2["barrier_timed_out"])
            ev2 = MOD.evaluate_limit_2_case(
                {
                    "construct": "for_each",
                    "configured_limit": 2,
                    "expected_jobs": ["job-1", "job-2", "job-3"],
                    "expected_clock_id": observer.clock_id,
                    "barrier_enabled": True,
                    "exit_code": 0,
                    "run_status": "succeeded",
                    "join_output_order": ["job-1", "job-2", "job-3"],
                    "accounting": _clean_accounting(),
                    "cleanup_check": _clean_hygiene(),
                    "observations": snap2["observations"],
                }
            )
            self.assertEqual(ev2["verdict"], MOD.VERDICT_PASS, ev2)
            self.assertEqual(ev2["peak_concurrency"], 2)
            self.assertTrue(ev2["first_pair_overlapped"])
            self.assertTrue(ev2["third_waited_for_capacity"])

            # 2) Simulate a sequential engine hitting the bounded limit=2 barrier -> no deadlock, FAIL!
            trial_seq_on_2 = observer.begin_trial(
                barrier_enabled=True,
                barrier_target=2,
                barrier_timeout_ms=100,
                overlap_hold_ms=50,
                slot_hold_ms=120,
                job_hold_ms=20,
            )
            sem1 = threading.Semaphore(1)
            for jid in ("job-1", "job-2", "job-3"):
                run_job(jid, sem1)
            snap_seq2 = trial_seq_on_2.snapshot()
            self.assertFalse(snap_seq2["barrier_satisfied"])
            self.assertTrue(snap_seq2["barrier_timed_out"])
            ev_seq2 = MOD.evaluate_limit_2_case(
                {
                    "construct": "for_each",
                    "configured_limit": 2,
                    "expected_jobs": ["job-1", "job-2", "job-3"],
                    "expected_clock_id": observer.clock_id,
                    "barrier_enabled": True,
                    "exit_code": 0,
                    "run_status": "succeeded",
                    "join_output_order": ["job-1", "job-2", "job-3"],
                    "accounting": _clean_accounting(),
                    "cleanup_check": _clean_hygiene(),
                    "observations": snap_seq2["observations"],
                }
            )
            self.assertEqual(ev_seq2["verdict"], MOD.VERDICT_FAIL)
            self.assertEqual(ev_seq2["peak_concurrency"], 1)

            # 3) Limit 1 with barrier disabled -> PASS with peak=1, zero overlap
            trial1 = observer.begin_trial(barrier_enabled=False, job_hold_ms=25)
            for jid in ("job-1", "job-2", "job-3"):
                run_job(jid, sem1)
            snap1 = trial1.snapshot()
            ev1 = MOD.evaluate_limit_1_case(
                {
                    "construct": "for_each",
                    "configured_limit": 1,
                    "expected_jobs": ["job-1", "job-2", "job-3"],
                    "expected_clock_id": observer.clock_id,
                    "barrier_enabled": False,
                    "exit_code": 0,
                    "run_status": "succeeded",
                    "join_output_order": ["job-1", "job-2", "job-3"],
                    "accounting": _clean_accounting(),
                    "cleanup_check": _clean_hygiene(),
                    "observations": snap1["observations"],
                }
            )
            self.assertEqual(ev1["verdict"], MOD.VERDICT_PASS, ev1)
            self.assertEqual(ev1["peak_concurrency"], 1)
            self.assertFalse(ev1["any_overlap"])
        finally:
            observer.close()

    def test_cli_evaluate_mode_exit_codes(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ga23-eval-cli-") as tmp:
            for verdict, expected_rc in (
                (MOD.VERDICT_PASS, 0),
                (MOD.VERDICT_FAIL, 1),
                (MOD.VERDICT_INCONCLUSIVE, 2),
            ):
                p = Path(tmp) / f"{verdict.lower()}.json"
                p.write_text(json.dumps(self._sample_doc(verdict)), encoding="utf-8")
                self.assertEqual(MOD.main(["--evaluate", str(p)]), expected_rc)


if __name__ == "__main__":
    unittest.main()
