#!/usr/bin/env python3
"""Unit tests and adversarial negative controls for scripts/verify-afl-lifecycle-recovery.py (GA 20).

Runs strictly with Python stdlib (`python3 -I -B`) and zero access to ~/.local/state/af/
or real user credentials.
"""

from __future__ import annotations

import copy
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

SCRIPT_PATH = Path(__file__).resolve().with_name("verify-afl-lifecycle-recovery.py")
_SPEC = importlib.util.spec_from_file_location("verify_afl_lifecycle_recovery", str(SCRIPT_PATH))
assert _SPEC is not None and _SPEC.loader is not None
mod = importlib.util.module_from_spec(_SPEC)
sys.modules[mod.__name__] = mod
_SPEC.loader.exec_module(mod)


def _sample_completed_trial(trial_id: str = "T02_stop_after_checkpoint_resume_no_repeat") -> dict[str, Any]:
    return {
        "trial_id": trial_id,
        "title": "Stop after checkpoint & resume without repeating work",
        "category": "post_checkpoint_resume",
        "verdict": "PASS",
        "outcome_class": "completed",
        "requires_operator": False,
        "run_id": "run-exec-0123456789abcdef",
        "pin_digest": "sha256:" + "a" * 64,
        "workflow_id": "ga20_post_checkpoint",
        "store_schema": "afl/store@38",
        "state_transitions": [
            {
                "phase": "interrupted_after_critique_checkpoint",
                "command": "af lang run wf.afl --grant <GRANT> --json",
                "exit_code": -15,
                "observed_status": "interrupted",
                "sqlite_effects": [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "completed"}],
                "checkpoint_count": 5,
                "detail": "stopped before verdict",
            },
            {
                "phase": "resumed_replaying_checkpoint",
                "command": "af lang resume <RUN_ID> --json",
                "exit_code": 0,
                "observed_status": "succeeded",
                "sqlite_effects": [
                    {"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "completed"},
                    {"frame_key": "fk1:verdict", "op_id": "@std/agent@1.run@1", "state": "completed"},
                ],
                "checkpoint_count": 8,
                "detail": "completed cleanly",
            },
        ],
        "hooks_and_cleanups": {
            "cleanup_expected": 0,
            "cleanup_executed": 0,
            "step_hook_expected": 0,
            "step_hook_executed": 0,
            "obligation_count": 0,
        },
        "effect_witness": {
            "total_invocations": 2,
            "per_role_counts": {"critic": 1, "verifier": 1},
            "commits_per_role": {"critic": 1, "verifier": 1},
            "external_commits": 2,
            "replied_count": 2,
            "duplicate_commits": 0,
            "commit_ids": ["commit-critic-1", "commit-verifier-2"],
            "blind_retries": 0,
            "reconciliations_attempted": 0,
            "reconciliations_settled": 0,
        },
        "usage": {
            "tokens": 30,
            "cost_microusd": 0,
            "attempts": 2,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        },
        "assertions": [
            {"name": "prior_checkpointed_work_not_repeated", "passed": True, "detail": "critic=1, verifier=1"},
        ],
        "gating_refs": [],
        "contract_bounds": {
            "expected_max_commits": 2,
            "expected_min_commits": 2,
            "forbid_repeat_roles": ["critic", "verifier"],
        },
        "redacted_evidence": [{"phase": "resume", "exit_code": 0, "stdout": "{}"}],
    }


def _sample_safe_stop_trial(trial_id: str = "T05b_stop_after_commit_sigkill_af") -> dict[str, Any]:
    return {
        "trial_id": trial_id,
        "title": "Hard SIGKILL after external commit -> unresolved safe stop",
        "category": "post_commit_sigkill",
        "verdict": "PASS",
        "outcome_class": "unresolved_safe_stop",
        "requires_operator": True,
        "run_id": "run-exec-fedcba9876543210",
        "pin_digest": "sha256:" + "b" * 64,
        "workflow_id": "ga20_single_effect",
        "store_schema": "afl/store@38",
        "state_transitions": [
            {
                "phase": "sigkill_af_after_external_commit",
                "command": "af lang run wf.afl --grant <GRANT> --json [SIGKILL]",
                "exit_code": -9,
                "observed_status": "crashed_after_commit",
                "sqlite_effects": [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "reserved"}],
                "checkpoint_count": 2,
                "detail": "killed after external commit",
            },
            {
                "phase": "resume_transitions_reserved_to_ambiguous_safe_stop",
                "command": "af lang resume <RUN_ID> --json (x2)",
                "exit_code": 3,
                "observed_status": "running",
                "sqlite_effects": [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "ambiguous"}],
                "checkpoint_count": 2,
                "detail": "UnknownOutcome surfaced without blind retry",
            },
        ],
        "hooks_and_cleanups": {
            "cleanup_expected": 0,
            "cleanup_executed": 0,
            "step_hook_expected": 0,
            "step_hook_executed": 0,
            "obligation_count": 0,
        },
        "effect_witness": {
            "total_invocations": 1,
            "per_role_counts": {"critic": 1},
            "commits_per_role": {"critic": 1},
            "external_commits": 1,
            "replied_count": 0,
            "duplicate_commits": 0,
            "commit_ids": ["commit-critic-100"],
            "blind_retries": 0,
            "reconciliations_attempted": 2,
            "reconciliations_settled": 0,
        },
        "usage": {
            "tokens": 0,
            "cost_microusd": 0,
            "attempts": 1,
            "unknown_usage": True,
            "retained_tokens": 5120,
            "retained_cost_microusd": 0,
        },
        "assertions": [
            {"name": "committed_action_never_repeated", "passed": True, "detail": "commits=1, blind_retries=0"},
        ],
        "gating_refs": [],
        "contract_bounds": {
            "expected_max_commits": 1,
            "expected_min_commits": 1,
            "forbid_repeat_roles": ["critic"],
        },
        "redacted_evidence": [{"phase": "resume1", "exit_code": 3, "stdout": "unresolved"}],
    }


def _sample_gated_trial(trial_id: str = "T07b_expired_decision_decide_expired") -> dict[str, Any]:
    return {
        "trial_id": trial_id,
        "title": "Expired workflow decide(...) -> Cancelled('decide_expired') + teardown (PR #1501)",
        "category": "expired_decision",
        "verdict": "EXPECTED_FAIL_AWAITING_PR1501_1503",
        "outcome_class": "awaiting_upstream_fix",
        "requires_operator": True,
        "run_id": None,
        "pin_digest": None,
        "workflow_id": "ga20_expired_decision",
        "store_schema": None,
        "state_transitions": [
            {
                "phase": "oneshot_blocked_by_inc02",
                "command": "af lang run wf.afl --grant <GRANT> --json",
                "exit_code": 1,
                "observed_status": "awaiting_upstream_fix",
                "sqlite_effects": [],
                "checkpoint_count": 0,
                "detail": "E0406 empty owners",
            }
        ],
        "hooks_and_cleanups": {
            "cleanup_expected": 1,
            "cleanup_executed": 0,
            "step_hook_expected": 0,
            "step_hook_executed": 0,
            "obligation_count": 0,
        },
        "effect_witness": {
            "total_invocations": 0,
            "per_role_counts": {},
            "commits_per_role": {},
            "external_commits": 0,
            "replied_count": 0,
            "duplicate_commits": 0,
            "commit_ids": [],
            "blind_retries": 0,
            "reconciliations_attempted": 0,
            "reconciliations_settled": 0,
        },
        "usage": {
            "tokens": 0,
            "cost_microusd": 0,
            "attempts": 0,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        },
        "assertions": [
            {"name": "live_decide_blocked_on_main_by_inc02_and_pr1501", "passed": False, "detail": "awaiting #1501"},
        ],
        "gating_refs": ["PR #1501 (decide_expired + teardown)", "INC-02"],
        "contract_bounds": {
            "expected_max_commits": 0,
            "expected_min_commits": None,
            "forbid_repeat_roles": [],
        },
        "redacted_evidence": [],
    }


def _sample_report(trials: list[dict[str, Any]], *, ga20_qualified: bool = True) -> dict[str, Any]:
    counts: dict[str, int] = {k: 0 for k in sorted(mod.VALID_VERDICTS)}
    outcome_counts: dict[str, int] = {k: 0 for k in sorted(mod.VALID_OUTCOME_CLASSES)}
    holds = []
    for t in trials:
        counts[t["verdict"]] += 1
        outcome_counts[t["outcome_class"]] += 1
        if t["verdict"] != "PASS":
            holds.append({"trial_id": t["trial_id"], "verdict": t["verdict"], "gating_refs": t["gating_refs"]})
    return {
        "schema": mod.SCHEMA_VERSION,
        "ga_revision": mod.GA_REVISION,
        "internal_only": True,
        "ga10_public_demo_excluded": True,
        "started_utc": "2026-12-29T12:00:00Z",
        "elapsed_seconds": 4.2,
        "os_arch": "darwin/arm64",
        "source_sha": "a35bcf99af575034d654c6fa2f58601a31b39ffd",
        "af_version": "af 0.16.0",
        "af_binary_sha256": "sha256:" + "c" * 64,
        "af_binary_name": "af",
        "store_isolation": "fresh_per_trial_tmp_0700_zero_historical_store_access",
        "ga20_qualified": ga20_qualified,
        "summary": {
            "total_trials": len(trials),
            "verdict_counts": counts,
            "outcome_class_counts": outcome_counts,
            "total_duplicate_commits": sum(t["effect_witness"]["duplicate_commits"] for t in trials),
            "total_blind_retries": sum(t["effect_witness"]["blind_retries"] for t in trials),
        },
        "holds": holds,
        "trials": trials,
    }


class CryptoAndCanonicalJsonTests(unittest.TestCase):
    def test_ed25519_matches_rfc8032_test_vector_1(self) -> None:
        # RFC 8032 Section 7.1 TEST 1 (empty message)
        seed = bytes.fromhex(
            "9d61b19deffd5a60ba844af492ec2cc4"
            "4449c5697b326919703bac031cae7f60"
        )
        expected_pub = bytes.fromhex(
            "d75a980182b10ab7d54bfed3c964073a"
            "0ee172f3daa62325af021a68f707511a"
        )
        expected_sig = bytes.fromhex(
            "e5564300c360ac729086e2cc806e828a"
            "84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46b"
            "d25bf5f0595bbe24655141438e7a100b"
        )
        self.assertEqual(mod.ed25519_public_key(seed), expected_pub)
        self.assertEqual(mod.ed25519_sign(seed, b""), expected_sig)
        self.assertTrue(mod.ed25519_af_pubkey(seed).startswith("ed25519:"))
        self.assertTrue(mod.ed25519_af_signature(seed, b"hello").startswith("ed25519:"))

    def test_canonical_json_sorts_keys_deterministically(self) -> None:
        doc = {"z": 1, "a": {"d": True, "b": None}, "m": [3, 2, 1]}
        self.assertEqual(
            mod.canonical_json_str(doc),
            '{"a":{"b":null,"d":true},"m":[3,2,1],"z":1}',
        )

    def test_sign_decision_receipt_produces_v3_signed_envelope(self) -> None:
        seed = bytes(range(32))
        inspected = {
            "choice_preimages": {
                "deny": {
                    "canonical_jcs_object": {
                        "choice": "deny",
                        "run_id": "run-1",
                        "nonce": "n-1",
                    }
                }
            }
        }
        receipt = json.loads(mod._sign_decision_receipt(inspected, "deny", "principal:afl-local-dev", seed))
        self.assertEqual(receipt["schema"], "afl/signed-decision@3")
        self.assertEqual(receipt["canonical_preimage_jcs"], '{"choice":"deny","nonce":"n-1","run_id":"run-1"}')
        self.assertEqual(len(receipt["signatures"]), 1)
        self.assertEqual(receipt["signatures"][0]["signer"], "principal:afl-local-dev")
        self.assertTrue(receipt["signatures"][0]["signature"].startswith("ed25519:"))


class PositiveLifecycleValidationTests(unittest.TestCase):
    def test_valid_completed_and_safe_stop_matrix_passes_strict_mode(self) -> None:
        report = _sample_report([_sample_completed_trial(), _sample_safe_stop_trial()], ga20_qualified=True)
        ok, errors = mod.evaluate_matrix(report, allow_expected_upstream_gaps=False)
        self.assertTrue(ok, f"unexpected validation errors: {errors}")
        self.assertEqual(errors, [])

    def test_baseline_matrix_with_expected_upstream_gaps_passes_baseline_and_fails_strict(self) -> None:
        report = _sample_report(
            [_sample_completed_trial(), _sample_safe_stop_trial(), _sample_gated_trial()],
            ga20_qualified=False,
        )
        ok_baseline, err_baseline = mod.evaluate_matrix(report, allow_expected_upstream_gaps=True)
        self.assertTrue(ok_baseline, f"baseline mode should allow documented PR #1501-#1503 gaps: {err_baseline}")

        ok_strict, err_strict = mod.evaluate_matrix(report, allow_expected_upstream_gaps=False)
        self.assertFalse(ok_strict, "strict mode MUST reject remaining upstream-gated trials")
        self.assertTrue(any("strict mode rejects upstream-gated trials" in e for e in err_strict))

    def test_markdown_renderer_enforces_internal_only_ga10_banner(self) -> None:
        report = _sample_report([_sample_completed_trial(), _sample_safe_stop_trial(), _sample_gated_trial()], ga20_qualified=False)
        md = mod.render_markdown_matrix(report)
        self.assertIn("INTERNAL QUALIFICATION ARTIFACT ONLY", md)
        self.assertIn("GA 10", md)
        self.assertIn("T05b_stop_after_commit_sigkill_af", md)
        self.assertIn("EXPECTED_FAIL_AWAITING_PR1501_1503", md)
        self.assertIn("Retest Command After PR `#1501`", md)

    def test_validate_report_cli_accepts_valid_and_rejects_tampered(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ga20-ut-") as td:
            good_path = Path(td) / "good.json"
            good_path.write_text(
                json.dumps(_sample_report([_sample_completed_trial(), _sample_safe_stop_trial()], ga20_qualified=True)),
                encoding="utf-8",
            )
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = mod.main(["--validate-report", str(good_path)])
            self.assertEqual(rc, 0, err.getvalue())
            self.assertIn("ga20-verify: OK", out.getvalue())

            bad = _sample_report([_sample_completed_trial(), _sample_safe_stop_trial()], ga20_qualified=True)
            bad["trials"][1]["effect_witness"]["duplicate_commits"] = 1
            bad_path = Path(td) / "bad.json"
            bad_path.write_text(json.dumps(bad), encoding="utf-8")
            out2, err2 = io.StringIO(), io.StringIO()
            with redirect_stdout(out2), redirect_stderr(err2):
                rc2 = mod.main(["--validate-report", str(bad_path)])
            self.assertEqual(rc2, 1)
            self.assertIn("duplicate committed external action", err2.getvalue())


class AdversarialNegativeControlTests(unittest.TestCase):
    def test_duplicate_committed_write_must_fail(self) -> None:
        trial = _sample_safe_stop_trial()
        trial["effect_witness"]["external_commits"] = 2
        trial["effect_witness"]["duplicate_commits"] = 1
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("duplicate committed external action" in e for e in errors), errors)
        self.assertTrue(any("exceeded allowed maximum 1" in e for e in errors), errors)

    def test_blind_retry_after_unknown_outcome_must_fail(self) -> None:
        trial = _sample_safe_stop_trial()
        trial["effect_witness"]["blind_retries"] = 1
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("blind retry detected" in e for e in errors), errors)

    def test_repeated_checkpointed_work_on_resume_must_fail(self) -> None:
        trial = _sample_completed_trial()
        trial["effect_witness"]["per_role_counts"]["critic"] = 2
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("checkpointed role `critic` repeated" in e for e in errors), errors)

    def test_misclassifying_unresolved_safe_stop_as_completed_must_fail(self) -> None:
        trial = _sample_safe_stop_trial()
        trial["outcome_class"] = "completed"
        trial["requires_operator"] = False
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("misclassified unresolved effect as completed" in e for e in errors), errors)
        self.assertTrue(any("completed trial cannot have unknown_usage=true" in e for e in errors), errors)

    def test_safe_stop_reporting_succeeded_or_zero_retained_tokens_must_fail(self) -> None:
        trial = _sample_safe_stop_trial()
        trial["state_transitions"][-1]["observed_status"] = "succeeded"
        trial["usage"]["retained_tokens"] = 0
        trial["requires_operator"] = False
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("must set requires_operator=true" in e for e in errors), errors)
        self.assertTrue(any("must never report final CLI status 'succeeded'" in e for e in errors), errors)
        self.assertTrue(any("must retain conservative token reservation > 0" in e for e in errors), errors)

    def test_denied_permission_with_external_write_must_fail(self) -> None:
        trial = _sample_completed_trial("T06a_denied_permission_unauthorized_grant")
        trial["outcome_class"] = "refused_authority"
        trial["requires_operator"] = True
        trial["contract_bounds"] = {"expected_max_commits": 0, "expected_min_commits": None, "forbid_repeat_roles": []}
        trial["effect_witness"]["external_commits"] = 1
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("external_commits=1 exceeded allowed maximum 0" in e for e in errors), errors)

    def test_fake_ga20_qualified_true_with_upstream_holds_must_fail(self) -> None:
        report = _sample_report([_sample_completed_trial(), _sample_gated_trial()], ga20_qualified=True)
        ok, errors = mod.evaluate_matrix(report, allow_expected_upstream_gaps=True)
        self.assertFalse(ok)
        self.assertTrue(any("ga20_qualified cannot be true" in e for e in errors), errors)

    def test_expected_upstream_gap_without_gating_refs_must_fail(self) -> None:
        trial = _sample_gated_trial()
        trial["gating_refs"] = []
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("must cite gating_refs" in e for e in errors), errors)

    def test_pass_with_zero_assertions_or_failing_assertion_must_fail(self) -> None:
        t1 = _sample_completed_trial()
        t1["assertions"] = []
        self.assertTrue(any("zero recorded assertions" in e for e in mod.evaluate_trial_invariants(t1)))

        t2 = _sample_completed_trial()
        t2["assertions"] = [{"name": "check", "passed": False, "detail": "broken"}]
        self.assertTrue(any("failing assertion" in e for e in mod.evaluate_trial_invariants(t2)))

    def test_redaction_scrubs_secrets_and_home_paths_and_validator_rejects_leaks(self) -> None:
        raw_samples = [
            "path=/Users/exampleuser/.local/state/af/runs.sqlite",
            "linux=/home/devuser/work/af",
            "tmp=/private/var/folders/ab/cdef1234/T/ga20-secret",
            "openai=sk-proj-ABCDEFGHIJKLMNOP1234567890",
            "gh=ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "hdr=Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "env=OPENAI_API_KEY=sk-live-secret1234567890",
            "pem=-----BEGIN PRIVATE KEY-----",
        ]
        for raw in raw_samples:
            # Unredacted raw sample MUST fail validate_redaction!
            leaks = mod.validate_redaction({"evidence": raw})
            self.assertTrue(leaks, f"validate_redaction failed to catch leak in: {raw}")

            # After redact_text, validate_redaction MUST pass cleanly!
            scrubbed = mod.redact_text(raw)
            self.assertEqual(
                mod.validate_redaction({"evidence": scrubbed}),
                [],
                f"redacted output still contained leak: {scrubbed}",
            )

    def test_isolated_env_strips_sensitive_vars_and_isolates_home(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ga20-env-ut-") as td:
            root = Path(td).resolve()
            old_env = os.environ.copy()
            try:
                os.environ["AF_TEST_INJECTED"] = "should-be-removed"
                os.environ["OPENAI_API_KEY"] = "sk-test-should-be-removed-12345"
                os.environ["GH_TOKEN"] = "ghp_shouldberemoved123456"
                isolated = mod.build_isolated_env(root)
            finally:
                os.environ.clear()
                os.environ.update(old_env)

            self.assertEqual(isolated["HOME"], str(root))
            self.assertEqual(isolated["XDG_STATE_HOME"], str(root / "state"))
            self.assertEqual(isolated["XDG_CONFIG_HOME"], str(root / "config"))
            self.assertNotIn("AF_TEST_INJECTED", isolated)
            self.assertNotIn("OPENAI_API_KEY", isolated)
            self.assertNotIn("GH_TOKEN", isolated)
            self.assertNotEqual(isolated["HOME"], str(Path.home().resolve()))

    def test_noop_fake_af_binary_must_fail_harness(self) -> None:
        """Negative control: substituting a no-op `/usr/bin/true`-like binary MUST fail."""
        with tempfile.TemporaryDirectory(prefix="ga20-noop-bin-") as td:
            fake_af = Path(td) / "fake-af"
            fake_af.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            os.chmod(fake_af, 0o700)
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--af-bin",
                    str(fake_af),
                    "--trials",
                    "T01_stop_before_checkpoint_restart",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0, "no-op af binary MUST fail GA 20 harness")


if __name__ == "__main__":
    unittest.main()
