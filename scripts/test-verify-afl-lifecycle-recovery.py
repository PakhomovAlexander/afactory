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
import tomllib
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


def _make_trial(trial_id: str, *, verdict: str = "PASS") -> dict[str, Any]:
    """Build a fully consistent synthetic trial conforming to TRIAL_CONTRACTS[trial_id]."""
    contract = mod.TRIAL_CONTRACTS[trial_id]
    bounds = {
        "expected_max_commits": contract["expected_max_commits"],
        "expected_min_commits": contract["expected_min_commits"],
        "forbid_repeat_roles": list(contract["forbid_repeat_roles"]),
    }

    if verdict == "EXPECTED_FAIL_AWAITING_PR1501_1503":
        return {
            "trial_id": trial_id,
            "title": f"Synthetic gated {trial_id}",
            "category": "gated",
            "verdict": verdict,
            "outcome_class": "awaiting_upstream_fix",
            "requires_operator": True,
            "run_id": None,
            "pin_digest": None,
            "workflow_id": f"wf_{trial_id}",
            "store_schema": None,
            "state_transitions": [
                {
                    "phase": "gated_on_main",
                    "command": "af lang run wf.afl --json",
                    "exit_code": 1,
                    "observed_status": "awaiting_upstream_fix",
                    "sqlite_effects": [],
                    "checkpoint_count": 0,
                    "detail": "awaiting PR #1501-#1503",
                }
            ],
            "hooks_and_cleanups": {
                "cleanup_expected": contract["expected_cleanup_min"],
                "cleanup_executed": 0,
                "step_hook_expected": contract["expected_step_hook_min"],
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
                {"name": "static_check_passed", "passed": True, "detail": "check_rc=0"},
                {"name": "awaiting_upstream_fix", "passed": False, "detail": "PR #1501-#1503"},
            ],
            "gating_refs": ["PR #1501", "PR #1503"],
            "contract_bounds": bounds,
            "redacted_evidence": [],
        }

    outcome = contract["pass_outcome_class"]
    req_op = contract["pass_requires_operator"]
    is_comp = contract["is_comparison"]

    if outcome == "completed" and not is_comp:
        n_commits = contract["expected_min_commits"] or 0
        if n_commits == 2:
            per_role = {"critic": 1, "verifier": 1}
            commits_per_role = {"critic": 1, "verifier": 1}
            commit_ids = [f"commit-critic-{trial_id}", f"commit-verifier-{trial_id}"]
            effects = [
                {"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "completed"},
                {"frame_key": "fk1:verdict", "op_id": "@std/agent@1.run@1", "state": "completed"},
            ]
            tokens, attempts = 30, 2
        else:
            per_role = {}
            commits_per_role = {}
            commit_ids = []
            effects = []
            tokens, attempts = 0, 0
        witness = {
            "total_invocations": sum(per_role.values()),
            "per_role_counts": per_role,
            "commits_per_role": commits_per_role,
            "external_commits": n_commits,
            "replied_count": sum(per_role.values()),
            "duplicate_commits": 0,
            "commit_ids": commit_ids,
            "blind_retries": 0,
            "reconciliations_attempted": 0,
            "reconciliations_settled": 0,
        }
        usage = {
            "tokens": tokens,
            "cost_microusd": 0,
            "attempts": attempts,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        }
        final_status = "succeeded"
    elif outcome == "unresolved_safe_stop":
        n_commits = contract["expected_min_commits"] or 0
        commits_per_role = {"critic": 1} if n_commits == 1 else {}
        commit_ids = [f"commit-critic-{trial_id}"] if n_commits == 1 else []
        effects = [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "ambiguous"}]
        witness = {
            "total_invocations": 1,
            "per_role_counts": {"critic": 1},
            "commits_per_role": commits_per_role,
            "external_commits": n_commits,
            "replied_count": 0,
            "duplicate_commits": 0,
            "commit_ids": commit_ids,
            "blind_retries": 0,
            "reconciliations_attempted": 2,
            "reconciliations_settled": 0,
        }
        usage = {
            "tokens": 0,
            "cost_microusd": 0,
            "attempts": 1,
            "unknown_usage": True,
            "retained_tokens": 5120,
            "retained_cost_microusd": 0,
        }
        final_status = "running"
    elif outcome == "refused_authority":
        n_commits = contract["expected_min_commits"] or 0
        per_role = {"critic": 1} if n_commits == 1 else {}
        commits_per_role = {"critic": 1} if n_commits == 1 else {}
        commit_ids = [f"commit-critic-{trial_id}"] if n_commits == 1 else []
        effects = [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "completed"}] if n_commits == 1 else []
        witness = {
            "total_invocations": n_commits,
            "per_role_counts": per_role,
            "commits_per_role": commits_per_role,
            "external_commits": n_commits,
            "replied_count": n_commits,
            "duplicate_commits": 0,
            "commit_ids": commit_ids,
            "blind_retries": 0,
            "reconciliations_attempted": 0,
            "reconciliations_settled": 0,
        }
        usage = {
            "tokens": 15 if n_commits == 1 else 0,
            "cost_microusd": 0,
            "attempts": n_commits,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        }
        final_status = "refused"
    elif outcome == "cancelled":
        effects = []
        witness = {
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
        }
        usage = {
            "tokens": 0,
            "cost_microusd": 0,
            "attempts": 0,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        }
        final_status = "cancelled"
    else:
        # T09 comparison placeholder (filled accurately by _make_full_report)
        effects = []
        witness = {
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
        }
        usage = {
            "tokens": 0,
            "cost_microusd": 0,
            "attempts": 0,
            "unknown_usage": False,
            "retained_tokens": 0,
            "retained_cost_microusd": 0,
        }
        final_status = "compared"

    return {
        "trial_id": trial_id,
        "title": f"Synthetic {trial_id}",
        "category": "synthetic",
        "verdict": "PASS",
        "outcome_class": outcome,
        "requires_operator": req_op,
        "run_id": None if is_comp else f"run-exec-{trial_id}",
        "pin_digest": None if is_comp else "sha256:" + "a" * 64,
        "workflow_id": f"wf_{trial_id}",
        "store_schema": "afl/store@38",
        "state_transitions": [
            {
                "phase": "final",
                "command": "af lang resume <RUN_ID> --json",
                "exit_code": 0 if final_status in ("succeeded", "compared", "cancelled") else 3,
                "observed_status": final_status,
                "sqlite_effects": effects,
                "checkpoint_count": 2,
                "detail": "synthetic transition",
            }
        ],
        "hooks_and_cleanups": {
            "cleanup_expected": contract["expected_cleanup_min"],
            "cleanup_executed": contract["expected_cleanup_min"],
            "step_hook_expected": contract["expected_step_hook_min"],
            "step_hook_executed": contract["expected_step_hook_min"],
            "obligation_count": 0,
        },
        "effect_witness": witness,
        "usage": usage,
        "assertions": [
            {"name": "synthetic_invariant_ok", "passed": True, "detail": "ok"},
        ],
        "gating_refs": [],
        "contract_bounds": bounds,
        "redacted_evidence": [{"phase": "final", "exit_code": 0, "stdout": "{}"}],
    }


def _make_full_report(*, gated_ids: set[str] | None = None) -> dict[str, Any]:
    """Build a valid full 15-trial GA 20 matrix report."""
    gated = gated_ids or set()
    by_id: dict[str, dict[str, Any]] = {}
    trials: list[dict[str, Any]] = []
    for tid in mod.ALL_TRIAL_ORDER:
        if tid == "T09_auto_resume_vs_operator_safe_stop":
            t = _make_trial(tid, verdict="PASS")
            compared = [by_id[cid] for cid in mod.T09_COMPARED_TRIAL_IDS]
            per_role: dict[str, int] = {}
            commits_per_role: dict[str, int] = {}
            commit_ids: list[str] = []
            for ct in compared:
                ew = ct["effect_witness"]
                for r, c in ew["per_role_counts"].items():
                    per_role[r] = per_role.get(r, 0) + c
                for r, c in ew["commits_per_role"].items():
                    commits_per_role[r] = commits_per_role.get(r, 0) + c
                commit_ids.extend(ew["commit_ids"])
            t["effect_witness"] = {
                "total_invocations": sum(ct["effect_witness"]["total_invocations"] for ct in compared),
                "per_role_counts": per_role,
                "commits_per_role": commits_per_role,
                "external_commits": sum(ct["effect_witness"]["external_commits"] for ct in compared),
                "replied_count": sum(ct["effect_witness"]["replied_count"] for ct in compared),
                "duplicate_commits": sum(ct["effect_witness"]["duplicate_commits"] for ct in compared),
                "commit_ids": commit_ids,
                "blind_retries": sum(ct["effect_witness"]["blind_retries"] for ct in compared),
                "reconciliations_attempted": sum(ct["effect_witness"]["reconciliations_attempted"] for ct in compared),
                "reconciliations_settled": sum(ct["effect_witness"]["reconciliations_settled"] for ct in compared),
            }
        else:
            verdict = "EXPECTED_FAIL_AWAITING_PR1501_1503" if tid in gated else "PASS"
            t = _make_trial(tid, verdict=verdict)
        by_id[tid] = t
        trials.append(t)

    counts = {k: 0 for k in sorted(mod.VALID_VERDICTS)}
    outcome_counts = {k: 0 for k in sorted(mod.VALID_OUTCOME_CLASSES)}
    holds = []
    for t in trials:
        counts[t["verdict"]] += 1
        outcome_counts[t["outcome_class"]] += 1
        if t["verdict"] != "PASS":
            holds.append({"trial_id": t["trial_id"], "verdict": t["verdict"], "gating_refs": t["gating_refs"]})

    ga20_qualified = len(holds) == 0 and counts["PASS"] == len(mod.ALL_TRIAL_ORDER)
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
            "total_duplicate_commits": sum(
                t["effect_witness"]["duplicate_commits"]
                for t in trials
                if t["trial_id"] != "T09_auto_resume_vs_operator_safe_stop"
            ),
            "total_blind_retries": sum(
                t["effect_witness"]["blind_retries"]
                for t in trials
                if t["trial_id"] != "T09_auto_resume_vs_operator_safe_stop"
            ),
        },
        "holds": holds,
        "trials": trials,
    }


GATED_FIVE = {
    "T03_stop_waiting_decision_approve",
    "T06b_denied_decision_choice_deny",
    "T07b_expired_decision_decide_expired",
    "T10a_cleanup_teardown_count",
    "T10b_step_hook_firing_count",
}


class CryptoAndCanonicalJsonTests(unittest.TestCase):
    def test_ed25519_matches_rfc8032_test_vectors_1_2_3(self) -> None:
        # RFC 8032 Section 7.1 TEST 1, TEST 2, TEST 3
        vectors = [
            (
                "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
                b"",
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
                "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
            ),
            (
                "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
                bytes.fromhex("72"),
                "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
                "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
            ),
            (
                "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
                "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
                bytes.fromhex("af82"),
                "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac"
                "18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
            ),
        ]
        for seed_hex, pub_hex, msg, sig_hex in vectors:
            seed = bytes.fromhex(seed_hex)
            self.assertEqual(mod.ed25519_public_key(seed), bytes.fromhex(pub_hex))
            self.assertEqual(mod.ed25519_sign(seed, msg), bytes.fromhex(sig_hex))
            self.assertTrue(mod.ed25519_af_pubkey(seed).startswith("ed25519:"))
            self.assertTrue(mod.ed25519_af_signature(seed, msg).startswith("ed25519:"))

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
    def test_full_15_trial_all_pass_matrix_passes_strict_mode(self) -> None:
        report = _make_full_report()
        ok, errors = mod.evaluate_matrix(report, allow_expected_upstream_gaps=False, require_full_suite=True)
        self.assertTrue(ok, f"unexpected validation errors: {errors}")
        self.assertEqual(errors, [])

    def test_full_15_trial_baseline_matrix_passes_baseline_and_fails_strict(self) -> None:
        report = _make_full_report(gated_ids=GATED_FIVE)
        ok_baseline, err_baseline = mod.evaluate_matrix(
            report, allow_expected_upstream_gaps=True, require_full_suite=True
        )
        self.assertTrue(ok_baseline, f"baseline mode should allow documented PR #1501-#1503 gaps: {err_baseline}")

        ok_strict, err_strict = mod.evaluate_matrix(
            report, allow_expected_upstream_gaps=False, require_full_suite=True
        )
        self.assertFalse(ok_strict, "strict mode MUST reject remaining upstream-gated trials")
        self.assertTrue(any("strict mode rejects upstream-gated trials" in e for e in err_strict))

    def test_markdown_renderer_enforces_internal_only_ga10_banner(self) -> None:
        report = _make_full_report(gated_ids=GATED_FIVE)
        md = mod.render_markdown_matrix(report)
        self.assertIn("INTERNAL QUALIFICATION ARTIFACT ONLY", md)
        self.assertIn("GA 10", md)
        self.assertIn("T05b_stop_after_commit_sigkill_af", md)
        self.assertIn("EXPECTED_FAIL_AWAITING_PR1501_1503", md)
        self.assertIn("Retest Command After PR `#1501`", md)

    def test_validate_report_cli_accepts_valid_and_rejects_tampered(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ga20-ut-") as td:
            good_path = Path(td) / "good.json"
            good_path.write_text(json.dumps(_make_full_report()), encoding="utf-8")
            out, err = io.StringIO(), io.StringIO()
            with redirect_stdout(out), redirect_stderr(err):
                rc = mod.main(["--validate-report", str(good_path)])
            self.assertEqual(rc, 0, err.getvalue())
            self.assertIn("ga20-verify: OK", out.getvalue())

            bad = _make_full_report()
            for t in bad["trials"]:
                if t["trial_id"] == "T05b_stop_after_commit_sigkill_af":
                    t["effect_witness"]["duplicate_commits"] = 1
            bad_path = Path(td) / "bad.json"
            bad_path.write_text(json.dumps(bad), encoding="utf-8")
            out2, err2 = io.StringIO(), io.StringIO()
            with redirect_stdout(out2), redirect_stderr(err2):
                rc2 = mod.main(["--validate-report", str(bad_path)])
            self.assertEqual(rc2, 1)
            self.assertIn("duplicate committed external action", err2.getvalue())


class DecideFixturesAndPostInc02FlowTests(unittest.TestCase):
    def test_decide_workflow_fixtures_have_max_wall_greater_than_expires(self) -> None:
        for wf_src in (mod.DECIDE_APPROVE_WORKFLOW, mod.DECIDE_DENY_WORKFLOW):
            self.assertIn("max_wall: 6m", wf_src)
            self.assertIn("expires: 1m", wf_src)
            self.assertNotIn("expires: 5m", wf_src)

    def test_make_dev_trust_toml_emits_pure_for_std_control_and_preserves_other_classes(self) -> None:
        seed = bytes(range(32))
        toml_text = mod._make_dev_trust_toml(
            "ga20_trust_class_check",
            seed,
            allowed_ops=[
                "@std/control@1.decide@1",
                "@std/agent@1.run@1",
                "@std/git@1.status@1",
            ],
        )
        doc = tomllib.loads(toml_text)
        pkgs = doc["packages"]
        self.assertEqual(pkgs["@std/control@1"]["allowed_ops"], ["decide"])
        self.assertEqual(pkgs["@std/control@1"]["allowed_effect_classes"], ["pure"])
        self.assertEqual(pkgs["@std/agent@1"]["allowed_ops"], ["run"])
        self.assertEqual(pkgs["@std/agent@1"]["allowed_effect_classes"], ["sandbox_exec"])
        self.assertEqual(pkgs["@std/git@1"]["allowed_ops"], ["status"])
        self.assertEqual(pkgs["@std/git@1"]["allowed_effect_classes"], ["read_only"])

    def test_decide_trial_handles_oneshot_exit_1_waiting_decision_without_duplicate_run(self) -> None:
        """Regression test for real oneshot exit_code=1 on waiting_decision + pure @std/control@1 trust."""
        with tempfile.TemporaryDirectory(prefix="ga20-exit1-waiting-") as td:
            run_log = Path(td) / "run_calls.ndjson"
            stub_af = Path(td) / "stub-af-exit1"
            stub_af.write_text(
                f"#!{sys.executable}\n"
                + r"""import json, os, pathlib, sqlite3, sys, tomllib

args = sys.argv[1:]
run_log = pathlib.Path("""
                + repr(str(run_log))
                + r""")
state_dir = pathlib.Path(os.environ["XDG_STATE_HOME"]) / "afl"
state_dir.mkdir(parents=True, exist_ok=True)
cfg_dir = pathlib.Path(os.environ["XDG_CONFIG_HOME"]) / "af" / "providers.d"
cfg_dir.mkdir(parents=True, exist_ok=True)
db_path = state_dir / "runs.sqlite"

def ensure_db():
    con = sqlite3.connect(str(db_path))
    con.executescript('''
        CREATE TABLE IF NOT EXISTS store_identity (format TEXT);
        CREATE TABLE IF NOT EXISTS runs (run_id TEXT PRIMARY KEY, pin_digest TEXT, admitted_at_ms INTEGER);
        CREATE TABLE IF NOT EXISTS checkpoints (run_id TEXT, frame_key TEXT, checkpoint BLOB);
        CREATE TABLE IF NOT EXISTS effects (authority_id TEXT, effect_id TEXT, run_id TEXT, frame_key TEXT, op_id TEXT, state TEXT);
        CREATE TABLE IF NOT EXISTS operation_attempts (authority_id TEXT, effect_id TEXT, run_id TEXT, cost_microusd INTEGER, tokens INTEGER, reserved_cost_microusd INTEGER, reserved_tokens INTEGER, launched INTEGER, usage_reported INTEGER, provider_failure_usage TEXT);
        CREATE TABLE IF NOT EXISTS decisions (run_id TEXT, frame_key TEXT, step_id TEXT, nonce TEXT, expires_at_ms INTEGER, revoked INTEGER);
        CREATE TABLE IF NOT EXISTS obligations (run_id TEXT, obligation_name TEXT, frame_key TEXT, on_mode TEXT, settled INTEGER);
        CREATE TABLE IF NOT EXISTS migrations (migration_id TEXT, source_run_id TEXT, target_run_id TEXT, state TEXT);
    ''')
    if not con.execute("SELECT 1 FROM store_identity").fetchone():
        con.execute("INSERT INTO store_identity VALUES ('afl/store@38')")
    con.commit()
    return con

def log_witness(role):
    codex_home = pathlib.Path(os.getcwd()) / "codex-home"
    with (codex_home / "witness.ndjson").open("a") as fh:
        fh.write(json.dumps({"event": "entered", "role": role, "pid": 1, "mode": "normal"}) + "\n")
        fh.write(json.dumps({"event": "committed", "role": role, "pid": 1, "commit_id": f"commit-{role}-1"}) + "\n")
        fh.write(json.dumps({"event": "replied", "role": role, "pid": 1}) + "\n")

if args[:2] == ["worker", "enroll-provider"]:
    prof = cfg_dir / "personal.toml"
    prof.write_text("max_input_tokens = 200000\nmax_output_tokens = 64000\n")
    print(json.dumps({"path": str(prof)}))
    sys.exit(0)
if args[:2] == ["auth", "grant"]:
    print(json.dumps({"grant": {"id": "grant-stub-exit1"}}))
    sys.exit(0)
if args[:2] == ["lang", "check"]:
    print(json.dumps({"schema": "afl/diagnostics@1", "error_count": 0}))
    sys.exit(0)
if args[:3] == ["lang", "pkg", "lock"]:
    print(json.dumps({"lock": "afl.lock"}))
    sys.exit(0)
if args[:2] == ["lang", "trust-preimage"]:
    print("canonical-preimage")
    sys.exit(0)
if args[:2] == ["lang", "pin"]:
    print(json.dumps({"error": "unsafe local trust requires host admission"}))
    sys.exit(3)
if args[:2] == ["lang", "run"]:
    wf_text = pathlib.Path("wf.afl").read_text()
    with run_log.open("a") as lf:
        lf.write(json.dumps({"args": args, "has_trust": "--trust" in args}) + "\n")
    if "--trust" in args:
        trust_path = pathlib.Path(args[args.index("--trust") + 1])
        wrapper = tomllib.loads(trust_path.read_text())
        inner = tomllib.loads(wrapper["trust"])
        ctrl_eff = inner.get("packages", {}).get("@std/control@1", {}).get("allowed_effect_classes")
        agent_eff = inner.get("packages", {}).get("@std/agent@1", {}).get("allowed_effect_classes")
        if ctrl_eff != ["pure"] or agent_eff != ["sandbox_exec"]:
            print(json.dumps({"error": "AFL trust refused: operation outside signed package"}))
            sys.exit(3)
    con = ensure_db()
    run_id = "run-exec-exit1-wait"
    pin = "sha256:" + "e" * 64
    con.execute("INSERT OR REPLACE INTO runs VALUES (?, ?, 1000)", (run_id, pin))
    if "ga20_waiting_decision" in wf_text:
        log_witness("critic")
        con.execute("INSERT INTO checkpoints VALUES (?, 'fk1:critique', ?)", (run_id, b'{"schema":"afl/structural-checkpoint@7"}'))
        con.execute("INSERT INTO effects VALUES ('a', 'e1', ?, 'fk1:critique', '@std/agent@1.run@1', 'completed')", (run_id,))
        con.execute("INSERT INTO operation_attempts VALUES ('a', 'e1', ?, 0, 15, 0, 5120, 1, 1, NULL)", (run_id,))
    con.commit()
    con.close()
    # Real oneshot_exit_code returns 1 for any non-"succeeded" status, including waiting_decision.
    print(json.dumps({"schema": "afl/trace@1", "run_id": run_id, "pin_digest": pin, "status": "waiting_decision"}))
    sys.exit(1)
if args[:2] == ["lang", "status"]:
    print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "waiting_decision"}))
    sys.exit(0)
if args[:2] == ["lang", "resume"]:
    wf_text = pathlib.Path("wf.afl").read_text()
    resume_flag = pathlib.Path(os.getcwd()) / "resume_seen"
    if "ga20_expired_decision" in wf_text and resume_flag.exists():
        con = ensure_db()
        con.execute("INSERT INTO checkpoints VALUES (?, 'fk1:teardown_witness', ?)", (args[2], b'{"schema":"afl/structural-checkpoint@8"}'))
        con.commit()
        con.close()
        print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "cancelled", "reason": "decide_expired"}))
        sys.exit(0)
    resume_flag.write_text("1")
    print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "waiting_decision"}))
    sys.exit(0)
if args[:2] == ["lang", "decide"] and "--inspect" in args:
    print(json.dumps({
        "schema": "afl/decision@3",
        "run_id": args[2],
        "choice_preimages": {
            "approve": {"canonical_jcs_object": {"choice": "approve", "run_id": args[2]}},
            "deny": {"canonical_jcs_object": {"choice": "deny", "run_id": args[2]}},
        },
    }))
    sys.exit(0)
if args[:2] == ["lang", "decide"] and "--choice" in args:
    choice = args[args.index("--choice") + 1]
    receipt = json.loads(sys.stdin.read())
    assert receipt["schema"] == "afl/signed-decision@3"
    con = ensure_db()
    if choice == "approve":
        log_witness("verifier")
        con.execute("INSERT INTO effects VALUES ('a', 'e2', ?, 'fk1:verdict', '@std/agent@1.run@1', 'completed')", (args[2],))
        con.execute("INSERT INTO operation_attempts VALUES ('a', 'e2', ?, 0, 15, 0, 5120, 1, 1, NULL)", (args[2],))
        con.commit()
        con.close()
        print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "succeeded"}))
        sys.exit(0)
    con.close()
    print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "cancelled", "reason": "approval declined"}))
    sys.exit(0)
sys.exit(99)
""",
                encoding="utf-8",
            )
            os.chmod(stub_af, 0o700)
            real_home = Path.home().resolve()

            t03 = mod._run_t03_waiting_decision_approve(stub_af, real_home)
            t03_calls = [json.loads(line) for line in run_log.read_text().splitlines() if line.strip()]
            self.assertEqual(len(t03_calls), 1, f"T03 fired duplicate fallback lang run: {t03_calls}")
            self.assertEqual(t03["verdict"], "PASS", t03["assertions"])
            self.assertEqual(t03["outcome_class"], "completed")
            self.assertEqual(t03["effect_witness"]["per_role_counts"], {"critic": 1, "verifier": 1})
            self.assertEqual(t03["effect_witness"]["external_commits"], 2)
            self.assertEqual(t03["effect_witness"]["duplicate_commits"], 0)
            self.assertNotIn("oneshot_grant_only_probe", [e["phase"] for e in t03["redacted_evidence"]])
            t03_phases = {tr["phase"]: tr for tr in t03["state_transitions"]}
            self.assertEqual(t03_phases["started_waiting_decision"]["exit_code"], 1)
            self.assertIn("decide_choice_approve", t03_phases)
            self.assertEqual(mod.evaluate_trial_invariants(t03), [])

            run_log.unlink()
            t06b = mod._run_t06b_denied_decision_choice_deny(stub_af, real_home)
            t06b_calls = [json.loads(line) for line in run_log.read_text().splitlines() if line.strip()]
            self.assertEqual(len(t06b_calls), 1, f"T06b fired duplicate fallback lang run: {t06b_calls}")
            self.assertEqual(t06b["verdict"], "PASS", t06b["assertions"])
            self.assertEqual(t06b["outcome_class"], "cancelled")
            self.assertEqual(t06b["effect_witness"]["external_commits"], 0)
            self.assertNotIn("oneshot_grant_only_probe", [e["phase"] for e in t06b["redacted_evidence"]])
            t06b_phases = {tr["phase"]: tr for tr in t06b["state_transitions"]}
            self.assertEqual(t06b_phases["started_waiting_decision"]["exit_code"], 1)
            self.assertIn("decide_choice_deny", t06b_phases)
            self.assertEqual(mod.evaluate_trial_invariants(t06b), [])

            run_log.unlink()
            t07b = mod._attempt_decide_workflow_trial(
                stub_af,
                real_home,
                trial_id="T07b_expired_decision_decide_expired",
                title="Expired workflow decide(...) test",
                category="expired_decision",
                workflow_id="ga20_expired_decision",
                workflow_src=mod.DECIDE_EXPIRED_WORKFLOW,
                choice="approve",
                wait_for_expiry_s=0.01,
                expected_final_status="cancelled",
                expected_reason_substr="decide_expired",
                expected_cleanup_count=1,
                expected_max_commits=0,
                gating_refs=["PR #1501"],
            )
            t07b_calls = [json.loads(line) for line in run_log.read_text().splitlines() if line.strip()]
            self.assertEqual(len(t07b_calls), 1, f"T07b fired duplicate lang run: {t07b_calls}")
            self.assertEqual(t07b["verdict"], "PASS", t07b["assertions"])
            self.assertEqual(t07b["outcome_class"], "cancelled")
            self.assertEqual(t07b["hooks_and_cleanups"]["cleanup_executed"], 1)
            self.assertEqual(mod.evaluate_trial_invariants(t07b), [])

    def test_decide_trial_fails_closed_when_oneshot_nonzero_is_not_valid_waiting_decision(self) -> None:
        """Non-zero lang run without waiting_decision (or exit 3 even with waiting_decision) MUST fail closed."""
        cases = [
            ("exit1_failed_status", 1, {"schema": "afl/trace@1", "run_id": "run-fail", "status": "failed", "error": "boom"}),
            ("exit3_forged_waiting", 3, {"schema": "afl/trace@1", "run_id": "run-refused", "status": "waiting_decision"}),
        ]
        real_home = Path.home().resolve()
        for label, run_rc, run_payload in cases:
            with self.subTest(case=label), tempfile.TemporaryDirectory(prefix=f"ga20-{label}-") as td:
                decide_marker = Path(td) / "decide_called"
                stub_af = Path(td) / "stub-af-fail"
                stub_af.write_text(
                    f"#!{sys.executable}\n"
                    + "import json, os, pathlib, sys\n"
                    + "args = sys.argv[1:]\n"
                    + f"decide_marker = pathlib.Path({str(decide_marker)!r})\n"
                    + 'cfg_dir = pathlib.Path(os.environ["XDG_CONFIG_HOME"]) / "af" / "providers.d"\n'
                    + "cfg_dir.mkdir(parents=True, exist_ok=True)\n"
                    + 'if args[:2] == ["worker", "enroll-provider"]:\n'
                    + '    prof = cfg_dir / "personal.toml"\n'
                    + '    prof.write_text("max_input_tokens = 4096\\nmax_output_tokens = 1024\\n")\n'
                    + '    print(json.dumps({"path": str(prof)}))\n'
                    + "    sys.exit(0)\n"
                    + 'if args[:2] == ["auth", "grant"]:\n'
                    + '    print(json.dumps({"grant": {"id": "grant-fail-case"}}))\n'
                    + "    sys.exit(0)\n"
                    + 'if args[:2] == ["lang", "check"]:\n'
                    + '    print(json.dumps({"schema": "afl/diagnostics@1", "error_count": 0}))\n'
                    + "    sys.exit(0)\n"
                    + 'if args[:3] == ["lang", "pkg", "lock"]:\n'
                    + '    print(json.dumps({"lock": "afl.lock"}))\n'
                    + "    sys.exit(0)\n"
                    + 'if args[:2] == ["lang", "trust-preimage"]:\n'
                    + '    print("canonical-preimage")\n'
                    + "    sys.exit(0)\n"
                    + 'if args[:2] == ["lang", "pin"]:\n'
                    + '    print(json.dumps({"error": "unexpected pin failure"}))\n'
                    + "    sys.exit(1)\n"
                    + 'if args[:2] == ["lang", "run"]:\n'
                    + f"    print(json.dumps({run_payload!r}))\n"
                    + f"    sys.exit({run_rc})\n"
                    + 'if args[:2] in (["lang", "decide"], ["lang", "resume"], ["lang", "status"]):\n'
                    + '    decide_marker.write_text("CALLED")\n'
                    + "    sys.exit(99)\n"
                    + "sys.exit(99)\n",
                    encoding="utf-8",
                )
                os.chmod(stub_af, 0o700)
                trial = mod._run_t03_waiting_decision_approve(stub_af, real_home)
                self.assertEqual(trial["verdict"], "FAIL", trial)
                self.assertEqual(trial["outcome_class"], "failed", trial)
                self.assertFalse(decide_marker.exists(), "_complete_waiting_decision must NOT run on invalid exit/status")
                phases = [tr["phase"] for tr in trial["state_transitions"]]
                self.assertNotIn("started_waiting_decision", phases)
                self.assertNotIn("idempotent_resume_while_waiting_decision", phases)
                self.assertNotIn("decide_choice_approve", phases)

    def test_decide_trials_complete_cleanly_post_inc02_without_deadlock(self) -> None:
        """Proves T03 and T06b are decoupled from inc02_hit and pass once oneshot admits --trust."""
        with tempfile.TemporaryDirectory(prefix="ga20-post-inc02-") as td:
            stub_af = Path(td) / "stub-af"
            stub_af.write_text(
                r"""#!/usr/bin/env python3
import json, os, pathlib, sqlite3, sys

args = sys.argv[1:]
state_dir = pathlib.Path(os.environ["XDG_STATE_HOME"]) / "afl"
state_dir.mkdir(parents=True, exist_ok=True)
cfg_dir = pathlib.Path(os.environ["XDG_CONFIG_HOME"]) / "af" / "providers.d"
cfg_dir.mkdir(parents=True, exist_ok=True)
db_path = state_dir / "runs.sqlite"

def ensure_db():
    con = sqlite3.connect(str(db_path))
    con.executescript('''
        CREATE TABLE IF NOT EXISTS store_identity (format TEXT);
        CREATE TABLE IF NOT EXISTS runs (run_id TEXT PRIMARY KEY, pin_digest TEXT, admitted_at_ms INTEGER);
        CREATE TABLE IF NOT EXISTS checkpoints (run_id TEXT, frame_key TEXT, checkpoint BLOB);
        CREATE TABLE IF NOT EXISTS effects (authority_id TEXT, effect_id TEXT, run_id TEXT, frame_key TEXT, op_id TEXT, state TEXT);
        CREATE TABLE IF NOT EXISTS operation_attempts (authority_id TEXT, effect_id TEXT, run_id TEXT, cost_microusd INTEGER, tokens INTEGER, reserved_cost_microusd INTEGER, reserved_tokens INTEGER, launched INTEGER, usage_reported INTEGER, provider_failure_usage TEXT);
        CREATE TABLE IF NOT EXISTS decisions (run_id TEXT, frame_key TEXT, step_id TEXT, nonce TEXT, expires_at_ms INTEGER, revoked INTEGER);
        CREATE TABLE IF NOT EXISTS obligations (run_id TEXT, obligation_name TEXT, frame_key TEXT, on_mode TEXT, settled INTEGER);
        CREATE TABLE IF NOT EXISTS migrations (migration_id TEXT, source_run_id TEXT, target_run_id TEXT, state TEXT);
    ''')
    if not con.execute("SELECT 1 FROM store_identity").fetchone():
        con.execute("INSERT INTO store_identity VALUES ('afl/store@38')")
    con.commit()
    return con

def log_witness(role):
    codex_home = pathlib.Path(os.getcwd()) / "codex-home"
    with (codex_home / "witness.ndjson").open("a") as fh:
        fh.write(json.dumps({"event": "entered", "role": role, "pid": 1, "mode": "normal"}) + "\n")
        fh.write(json.dumps({"event": "committed", "role": role, "pid": 1, "commit_id": f"commit-{role}-1"}) + "\n")
        fh.write(json.dumps({"event": "replied", "role": role, "pid": 1}) + "\n")

if args[:2] == ["worker", "enroll-provider"]:
    prof = cfg_dir / "personal.toml"
    prof.write_text("max_input_tokens = 200000\nmax_output_tokens = 64000\n")
    print(json.dumps({"path": str(prof)}))
    sys.exit(0)
if args[:2] == ["auth", "grant"]:
    print(json.dumps({"grant": {"id": "grant-stub-1"}}))
    sys.exit(0)
if args[:2] == ["lang", "check"]:
    print(json.dumps({"schema": "afl/diagnostics@1", "error_count": 0}))
    sys.exit(0)
if args[:3] == ["lang", "pkg", "lock"]:
    print(json.dumps({"lock": "afl.lock"}))
    sys.exit(0)
if args[:2] == ["lang", "trust-preimage"]:
    print("canonical-preimage")
    sys.exit(0)
if args[:2] == ["lang", "pin"]:
    # Host disallows --allow-unsafe-local-trust, forcing Path 2 (oneshot --trust)!
    print(json.dumps({"error": "unsafe local trust requires host admission"}))
    sys.exit(3)
if args[:2] == ["lang", "run"]:
    con = ensure_db()
    wf_text = pathlib.Path("wf.afl").read_text()
    is_approve_wf = "ga20_waiting_decision" in wf_text
    run_id = "run-exec-post-inc02"
    pin = "sha256:" + "d" * 64
    con.execute("INSERT OR REPLACE INTO runs VALUES (?, ?, 1000)", (run_id, pin))
    if is_approve_wf:
        log_witness("critic")
        con.execute("INSERT INTO checkpoints VALUES (?, 'fk1:critique', ?)", (run_id, b'{"schema":"afl/structural-checkpoint@7"}'))
        con.execute("INSERT INTO effects VALUES ('a', 'e1', ?, 'fk1:critique', '@std/agent@1.run@1', 'completed')", (run_id,))
        con.execute("INSERT INTO operation_attempts VALUES ('a', 'e1', ?, 0, 15, 0, 5120, 1, 1, NULL)", (run_id,))
    con.commit()
    con.close()
    print(json.dumps({"schema": "afl/trace@1", "run_id": run_id, "pin_digest": pin, "status": "waiting_decision"}))
    sys.exit(0)
if args[:2] in (["lang", "status"], ["lang", "resume"]):
    print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "waiting_decision"}))
    sys.exit(0)
if args[:2] == ["lang", "decide"] and "--inspect" in args:
    print(json.dumps({
        "schema": "afl/decision@3",
        "run_id": args[2],
        "choice_preimages": {
            "approve": {"canonical_jcs_object": {"choice": "approve", "run_id": args[2]}},
            "deny": {"canonical_jcs_object": {"choice": "deny", "run_id": args[2]}},
        },
    }))
    sys.exit(0)
if args[:2] == ["lang", "decide"] and "--choice" in args:
    choice = args[args.index("--choice") + 1]
    receipt = json.loads(sys.stdin.read())
    assert receipt["schema"] == "afl/signed-decision@3"
    assert receipt["signatures"][0]["signature"].startswith("ed25519:")
    con = ensure_db()
    if choice == "approve":
        log_witness("verifier")
        con.execute("INSERT INTO effects VALUES ('a', 'e2', ?, 'fk1:verdict', '@std/agent@1.run@1', 'completed')", (args[2],))
        con.execute("INSERT INTO operation_attempts VALUES ('a', 'e2', ?, 0, 15, 0, 5120, 1, 1, NULL)", (args[2],))
        con.commit()
        con.close()
        print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "succeeded", "outputs": {"verdict": {"blockers": 0}}}))
        sys.exit(0)
    else:
        con.close()
        print(json.dumps({"schema": "afl/status@1", "run_id": args[2], "status": "cancelled", "reason": "approval declined"}))
        sys.exit(0)
sys.exit(99)
""",
                encoding="utf-8",
            )
            os.chmod(stub_af, 0o700)
            real_home = Path.home().resolve()

            t03 = mod._run_t03_waiting_decision_approve(stub_af, real_home)
            self.assertEqual(t03["verdict"], "PASS", t03["assertions"])
            self.assertEqual(t03["outcome_class"], "completed")
            self.assertEqual(t03["effect_witness"]["per_role_counts"], {"critic": 1, "verifier": 1})
            self.assertEqual(t03["effect_witness"]["external_commits"], 2)
            self.assertEqual(mod.evaluate_trial_invariants(t03), [])

            t06b = mod._run_t06b_denied_decision_choice_deny(stub_af, real_home)
            self.assertEqual(t06b["verdict"], "PASS", t06b["assertions"])
            self.assertEqual(t06b["outcome_class"], "cancelled")
            self.assertEqual(t06b["effect_witness"]["external_commits"], 0)
            self.assertEqual(mod.evaluate_trial_invariants(t06b), [])


class AdversarialNegativeControlTests(unittest.TestCase):
    def test_bool_as_int_counts_must_fail(self) -> None:
        t1 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t1["effect_witness"]["external_commits"] = True
        self.assertTrue(any("must be a non-negative int" in e for e in mod.evaluate_trial_invariants(t1)))

        t2 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t2["effect_witness"]["duplicate_commits"] = False
        t2["effect_witness"]["blind_retries"] = False
        t2["effect_witness"]["per_role_counts"]["critic"] = True
        t2["usage"]["retained_tokens"] = True
        errs = mod.evaluate_trial_invariants(t2)
        self.assertTrue(any("duplicate_commits" in e for e in errs), errs)
        self.assertTrue(any("blind_retries" in e for e in errs), errs)
        self.assertTrue(any("per_role_counts.critic" in e for e in errs), errs)
        self.assertTrue(any("retained_tokens" in e for e in errs), errs)

    def test_negative_and_string_or_float_counts_must_fail(self) -> None:
        t1 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t1["effect_witness"]["duplicate_commits"] = -1
        t1["effect_witness"]["blind_retries"] = -1
        errs1 = mod.evaluate_trial_invariants(t1)
        self.assertTrue(any("duplicate_commits" in e for e in errs1), errs1)
        self.assertTrue(any("blind_retries" in e for e in errs1), errs1)

        t2 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t2["effect_witness"]["duplicate_commits"] = "0"
        t2["effect_witness"]["blind_retries"] = 0.9
        errs2 = mod.evaluate_trial_invariants(t2)
        self.assertTrue(any("duplicate_commits" in e for e in errs2), errs2)
        self.assertTrue(any("blind_retries" in e for e in errs2), errs2)

    def test_witness_math_contradiction_and_empty_witness_must_fail(self) -> None:
        t1 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t1["effect_witness"]["commits_per_role"] = {"critic": 2}
        t1["effect_witness"]["commit_ids"] = ["c1", "c2"]
        t1["effect_witness"]["duplicate_commits"] = 0
        errs1 = mod.evaluate_trial_invariants(t1)
        self.assertTrue(any("computed duplicates" in e for e in errs1), errs1)
        self.assertTrue(any("external_commits (1) != sum(commits_per_role) (2)" in e for e in errs1), errs1)

        t2 = _make_trial("T06a_denied_permission_unauthorized_grant")
        t2["effect_witness"] = {}
        errs2 = mod.evaluate_trial_invariants(t2)
        self.assertTrue(any("missing required integer field" in e for e in errs2), errs2)

    def test_deleting_or_mutating_contract_bounds_cannot_bypass_commit_ceiling(self) -> None:
        t = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        del t["contract_bounds"]
        t["effect_witness"]["external_commits"] = 5
        t["effect_witness"]["total_invocations"] = 5
        t["effect_witness"]["per_role_counts"] = {"critic": 5}
        t["effect_witness"]["commits_per_role"] = {"critic": 5}
        t["effect_witness"]["commit_ids"] = ["c1", "c2", "c3", "c4", "c5"]
        t["effect_witness"]["duplicate_commits"] = 4
        errs = mod.evaluate_trial_invariants(t)
        self.assertTrue(any("missing or non-dict contract_bounds" in e for e in errs), errs)
        self.assertTrue(any("exceeded allowed maximum 1" in e for e in errs), errs)

        t2 = _make_trial("T05a_stop_after_commit_lost_reply_drop")
        t2["contract_bounds"]["expected_max_commits"] = 99
        errs2 = mod.evaluate_trial_invariants(t2)
        self.assertTrue(any("differs from authoritative contract" in e for e in errs2), errs2)

    def test_strict_mode_subset_bypass_and_unknown_trial_id_must_fail(self) -> None:
        # Deleting the 5 upstream-gated trials & setting ga20_qualified=True MUST FAIL strict mode!
        baseline = _make_full_report(gated_ids=GATED_FIVE)
        pruned = copy.deepcopy(baseline)
        pruned["trials"] = [t for t in pruned["trials"] if t["trial_id"] not in GATED_FIVE]
        pruned["holds"] = []
        pruned["ga20_qualified"] = True
        pruned["summary"]["total_trials"] = len(pruned["trials"])
        pruned["summary"]["verdict_counts"]["EXPECTED_FAIL_AWAITING_PR1501_1503"] = 0
        pruned["summary"]["outcome_class_counts"]["awaiting_upstream_fix"] = 0

        ok, errs = mod.evaluate_matrix(pruned, allow_expected_upstream_gaps=False, require_full_suite=True)
        self.assertFalse(ok)
        self.assertTrue(any("missing required trials from ALL_TRIAL_ORDER" in e for e in errs), errs)
        self.assertTrue(any("ga20_qualified cannot be true" in e for e in errs), errs)

        # Single forged unknown trial ID MUST FAIL!
        bogus = _make_full_report()
        bogus["trials"] = [_make_trial("T01_stop_before_checkpoint_restart")]
        bogus["trials"][0]["trial_id"] = "T99_bogus_trial"
        bogus["ga20_qualified"] = True
        ok2, errs2 = mod.evaluate_matrix(bogus, allow_expected_upstream_gaps=False, require_full_suite=True)
        self.assertFalse(ok2)
        self.assertTrue(any("unknown trial_id outside ALL_TRIAL_ORDER" in e for e in errs2), errs2)

    def test_hooks_and_cleanups_zero_executed_on_pass_must_fail(self) -> None:
        t10a = _make_trial("T10a_cleanup_teardown_count")
        t10a["hooks_and_cleanups"]["cleanup_executed"] = 0
        errs_a = mod.evaluate_trial_invariants(t10a)
        self.assertTrue(any("cleanup_executed (0) < cleanup_expected (1)" in e for e in errs_a), errs_a)

        t10b = _make_trial("T10b_step_hook_firing_count")
        t10b["hooks_and_cleanups"]["step_hook_executed"] = 0
        errs_b = mod.evaluate_trial_invariants(t10b)
        self.assertTrue(any("step_hook_executed (0) < step_hook_expected (1)" in e for e in errs_b), errs_b)

    def test_invalid_verdict_outcome_pairs_and_empty_transitions_must_fail(self) -> None:
        t1 = _make_trial("T10a_cleanup_teardown_count")
        t1["outcome_class"] = "failed"
        self.assertTrue(any("must have outcome_class='completed'" in e for e in mod.evaluate_trial_invariants(t1)))

        t2 = _make_trial("T03_stop_waiting_decision_approve")
        t2["outcome_class"] = "awaiting_upstream_fix"
        self.assertTrue(any("must have outcome_class='completed'" in e for e in mod.evaluate_trial_invariants(t2)))

        t3 = _make_trial("T06a_denied_permission_unauthorized_grant")
        t3["state_transitions"] = []
        self.assertTrue(any("must have non-empty state_transitions" in e for e in mod.evaluate_trial_invariants(t3)))

    def test_forged_summary_policy_flags_and_string_ga20_qualified_must_fail(self) -> None:
        r = _make_full_report(gated_ids=GATED_FIVE)
        r["ga20_qualified"] = "true"
        r["internal_only"] = False
        r["ga10_public_demo_excluded"] = False
        r["summary"]["total_trials"] = 999
        r["summary"]["verdict_counts"]["PASS"] = 999
        r["summary"]["total_duplicate_commits"] = 42
        ok, errs = mod.evaluate_matrix(r, allow_expected_upstream_gaps=True, require_full_suite=True)
        self.assertFalse(ok)
        self.assertTrue(any("ga20_qualified must be a boolean" in e for e in errs), errs)
        self.assertTrue(any("internal_only must be boolean true" in e for e in errs), errs)
        self.assertTrue(any("ga10_public_demo_excluded must be boolean true" in e for e in errs), errs)
        self.assertTrue(any("summary.total_trials (999)" in e for e in errs), errs)
        self.assertTrue(any("summary.total_duplicate_commits (42)" in e for e in errs), errs)

    def test_non_dict_json_root_and_missing_summary_fail_cleanly_without_traceback(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ga20-malformed-") as td:
            list_path = Path(td) / "list.json"
            list_path.write_text("[1, 2, 3]\n", encoding="utf-8")
            out1, err1 = io.StringIO(), io.StringIO()
            with redirect_stdout(out1), redirect_stderr(err1):
                rc1 = mod.main(["--validate-report", str(list_path)])
            self.assertEqual(rc1, 1)
            self.assertIn("matrix root must be a JSON object", err1.getvalue())

            no_sum = _make_full_report()
            del no_sum["summary"]
            no_sum_path = Path(td) / "nosum.json"
            no_sum_path.write_text(json.dumps(no_sum), encoding="utf-8")
            out2, err2 = io.StringIO(), io.StringIO()
            with redirect_stdout(out2), redirect_stderr(err2):
                rc2 = mod.main(["--validate-report", str(no_sum_path)])
            self.assertEqual(rc2, 1)
            self.assertIn("missing or non-dict summary block", err2.getvalue())

    def test_duplicate_committed_write_must_fail(self) -> None:
        trial = _make_trial("T05b_stop_after_commit_sigkill_af")
        trial["effect_witness"]["external_commits"] = 2
        trial["effect_witness"]["total_invocations"] = 2
        trial["effect_witness"]["per_role_counts"] = {"critic": 2}
        trial["effect_witness"]["commits_per_role"] = {"critic": 2}
        trial["effect_witness"]["commit_ids"] = ["c1", "c2"]
        trial["effect_witness"]["duplicate_commits"] = 1
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("duplicate committed external action" in e for e in errors), errors)
        self.assertTrue(any("exceeded allowed maximum 1" in e for e in errors), errors)

    def test_blind_retry_after_unknown_outcome_must_fail(self) -> None:
        trial = _make_trial("T05b_stop_after_commit_sigkill_af")
        trial["effect_witness"]["blind_retries"] = 1
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("blind retry detected" in e for e in errors), errors)

    def test_repeated_checkpointed_work_on_resume_must_fail(self) -> None:
        trial = _make_trial("T02_stop_after_checkpoint_resume_no_repeat")
        trial["effect_witness"]["per_role_counts"]["critic"] = 2
        trial["effect_witness"]["total_invocations"] = 3
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("checkpointed role `critic` repeated" in e for e in errors), errors)

    def test_misclassifying_unresolved_safe_stop_as_completed_must_fail(self) -> None:
        trial = _make_trial("T05b_stop_after_commit_sigkill_af")
        trial["outcome_class"] = "completed"
        trial["requires_operator"] = False
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("misclassified unresolved effect as completed" in e for e in errors), errors)
        self.assertTrue(any("completed trial cannot have unknown_usage=true" in e for e in errors), errors)

    def test_safe_stop_reporting_succeeded_or_zero_retained_tokens_must_fail(self) -> None:
        trial = _make_trial("T05b_stop_after_commit_sigkill_af")
        trial["state_transitions"][-1]["observed_status"] = "succeeded"
        trial["usage"]["retained_tokens"] = 0
        trial["requires_operator"] = False
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("must set requires_operator=true" in e for e in errors), errors)
        self.assertTrue(any("must never report final CLI status 'succeeded'" in e for e in errors), errors)
        self.assertTrue(any("must retain conservative token reservation > 0" in e for e in errors), errors)

    def test_denied_permission_with_external_write_must_fail(self) -> None:
        trial = _make_trial("T06a_denied_permission_unauthorized_grant")
        trial["effect_witness"]["external_commits"] = 1
        trial["effect_witness"]["total_invocations"] = 1
        trial["effect_witness"]["per_role_counts"] = {"critic": 1}
        trial["effect_witness"]["commits_per_role"] = {"critic": 1}
        trial["effect_witness"]["commit_ids"] = ["c1"]
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("external_commits=1 exceeded allowed maximum 0" in e for e in errors), errors)

    def test_fake_ga20_qualified_true_with_upstream_holds_must_fail(self) -> None:
        report = _make_full_report(gated_ids=GATED_FIVE)
        report["ga20_qualified"] = True
        ok, errors = mod.evaluate_matrix(report, allow_expected_upstream_gaps=True, require_full_suite=True)
        self.assertFalse(ok)
        self.assertTrue(any("ga20_qualified cannot be true" in e for e in errors), errors)

    def test_expected_upstream_gap_without_gating_refs_must_fail(self) -> None:
        trial = _make_trial("T07b_expired_decision_decide_expired", verdict="EXPECTED_FAIL_AWAITING_PR1501_1503")
        trial["gating_refs"] = []
        errors = mod.evaluate_trial_invariants(trial)
        self.assertTrue(any("must cite gating_refs" in e for e in errors), errors)

    def test_pass_with_zero_assertions_or_failing_assertion_must_fail(self) -> None:
        t1 = _make_trial("T02_stop_after_checkpoint_resume_no_repeat")
        t1["assertions"] = []
        self.assertTrue(any("zero recorded assertions" in e for e in mod.evaluate_trial_invariants(t1)))

        t2 = _make_trial("T02_stop_after_checkpoint_resume_no_repeat")
        t2["assertions"] = [{"name": "check", "passed": False, "detail": "broken"}]
        self.assertTrue(any("failing assertion" in e for e in mod.evaluate_trial_invariants(t2)))

    def test_redaction_scrubs_secrets_home_and_var_folders_and_validator_rejects_leaks(self) -> None:
        raw_samples = [
            "path=/Users/exampleuser/.local/state/af/runs.sqlite",
            "linux=/home/devuser/work/af",
            "tmp_priv=/private/var/folders/ab/cdef1234/T/ga20-secret",
            "tmp_symlink=/var/folders/ab/cdef1234/T/tmp123",
            "openai=sk-proj-ABCDEFGHIJKLMNOP1234567890",
            "gh=ghp_1234567890abcdefghijklmnopqrstuvwxyz",
            "hdr=Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            "env=OPENAI_API_KEY=sk-live-secret1234567890",
            "pem=-----BEGIN PRIVATE KEY-----",
        ]
        for raw in raw_samples:
            leaks = mod.validate_redaction({"evidence": raw})
            self.assertTrue(leaks, f"validate_redaction failed to catch leak in: {raw}")

            scrubbed = mod.redact_text(raw)
            self.assertEqual(
                mod.validate_redaction({"evidence": scrubbed}),
                [],
                f"redacted output still contained leak: {scrubbed}",
            )

    def test_t09_witness_schema_and_aggregated_total_cross_check(self) -> None:
        r = _make_full_report()
        t09 = next(t for t in r["trials"] if t["trial_id"] == "T09_auto_resume_vs_operator_safe_stop")
        for key in ("commits_per_role", "replied_count", "commit_ids", "per_role_counts"):
            self.assertIn(key, t09["effect_witness"])
        t09["effect_witness"]["external_commits"] += 1
        ok, errs = mod.evaluate_matrix(r, allow_expected_upstream_gaps=False, require_full_suite=True)
        self.assertFalse(ok)
        self.assertTrue(any("T09.effect_witness.external_commits" in e for e in errs), errs)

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
