#!/usr/bin/env python3
"""Unit, negative, and workflow-contract tests for scripts/publish-gate-verdict.py (B7)."""
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"

_spec = importlib.util.spec_from_file_location("publish_gate_verdict", SCRIPTS / "publish-gate-verdict.py")
pgv = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(pgv)

BASE_SHA = "1" * 40
HEAD_SHA = "2" * 40
MG_SHA = "3" * 40
PR2_HEAD_SHA = "4" * 40


def make_pin_receipt(
    *,
    classification="non_pin",
    pin_changed=False,
    is_pin_only=False,
    skip_extra_build=False,
    published_reconciled=False,
    verdict="pass",
    base_sha=BASE_SHA,
    head_sha=HEAD_SHA,
    trusted_base_sha=None,
    nobuild_disallowed=False,
    classifier_modified=False,
    reasons=None,
):
    return {
        "schema": "af.pin-gate-receipt/1",
        "repository": "fixture/repo",
        "event_name": "pull_request_target",
        "pr_number": 42,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "trusted_base_sha": trusted_base_sha if trusted_base_sha is not None else base_sha,
        "classification": classification,
        "pin_changed": pin_changed,
        "is_pin_only": is_pin_only,
        "base_version": "0.2.0",
        "head_version": "0.3.0" if pin_changed else "0.2.0",
        "fast_path_flag_enabled": skip_extra_build,
        "skip_extra_build": skip_extra_build,
        "requires_pin_verification": pin_changed,
        "published_reconciliation_performed": published_reconciled,
        "classifier_or_policy_modified": classifier_modified,
        "nobuild_requested": nobuild_disallowed,
        "nobuild_disallowed": nobuild_disallowed,
        "verdict": verdict,
        "reasons": reasons or [],
    }


def make_pr_report(
    *,
    pr_number=42,
    base_sha=BASE_SHA,
    head_sha=HEAD_SHA,
    body="## What\nChange.\n\n## Why\nReason.\n",
    afl_verdict="not-required",
    exempt=False,
    status="completed",
    conclusion="success",
    run_id=200,
    run_attempt=1,
    body_digest_override=None,
):
    digest = body_digest_override or pgv.body_sha256(body)
    receipt = pgv.build_pr_report_receipt(
        repository="fixture/repo",
        pr_number=pr_number,
        base_sha=base_sha,
        head_sha=head_sha,
        body_digest=digest,
        exempt=exempt,
        afl_verdict=afl_verdict,
        run_id=run_id,
        run_attempt=run_attempt,
    )
    return {
        "run_id": run_id,
        "run_attempt": run_attempt,
        "status": status,
        "conclusion": conclusion,
        "receipt": receipt,
    }


def make_ci_run(
    *,
    head_sha=HEAD_SHA,
    event="pull_request",
    status="completed",
    conclusion="success",
    run_id=100,
    run_attempt=1,
    jobs=None,
):
    if jobs is None:
        jobs = [
            {"name": "validation / lint", "status": "completed", "conclusion": "success"},
            {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
        ]
    return {
        "run_id": run_id,
        "run_attempt": run_attempt,
        "event": event,
        "head_sha": head_sha,
        "status": status,
        "conclusion": conclusion,
        "jobs": jobs,
    }


def make_pr_snapshot(**overrides):
    body = "## What\nChange.\n\n## Why\nReason.\n"
    snap = {
        "repository": "fixture/repo",
        "event_kind": "pull_request",
        "base_sha": BASE_SHA,
        "head_sha": HEAD_SHA,
        "mode": "enforcing",
        "fast_path_enabled": False,
        "labels": [],
        "pin_gate": {
            "run_id": 300,
            "run_attempt": 1,
            "status": "completed",
            "conclusion": "success",
            "receipt": make_pin_receipt(),
        },
        "ci_run": make_ci_run(),
        "pr": {
            "number": 42,
            "base_sha": BASE_SHA,
            "head_sha": HEAD_SHA,
            "body_sha256": pgv.body_sha256(body),
            "draft": False,
            "head_ref": "feat/demo",
            "labels": [],
        },
        "pr_report": make_pr_report(body=body),
    }
    snap.update(overrides)
    return snap


class GateVerdictTests(unittest.TestCase):
    def test_pr_full_ci_and_pr_report_pass(self):
        verdict, state = pgv.evaluate_gate_verdict(make_pr_snapshot())
        self.assertEqual(verdict["status"], "completed")
        self.assertEqual(verdict["conclusion"], "success")
        self.assertEqual(verdict["check_name"], "ci / gate-verdict")
        self.assertEqual(state["generation"], 1)

    def test_pr_pin_fast_path_skips_extra_build_only_when_flag_enabled_and_reconciled(self):
        pin_receipt = make_pin_receipt(
            classification="pin_only",
            pin_changed=True,
            is_pin_only=True,
            skip_extra_build=True,
            published_reconciled=True,
        )
        # Fast path ON: passes without ci_run because Pin Gate reconciled published release.
        snap_on = make_pr_snapshot(
            fast_path_enabled=True,
            ci_run=None,
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": pin_receipt},
            pr_report=make_pr_report(exempt=True),
        )
        verdict_on, _ = pgv.evaluate_gate_verdict(snap_on)
        self.assertEqual(verdict_on["status"], "completed")
        self.assertEqual(verdict_on["conclusion"], "success")
        self.assertEqual(verdict_on["components"]["ci"]["mode"], "pin-fast-path")

        # Rollback (AF_ENABLE_PIN_FAST_PATH=false): same pin_only receipt MUST require full CI!
        snap_rb = make_pr_snapshot(
            fast_path_enabled=False,
            ci_run=None,
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": pin_receipt},
            pr_report=make_pr_report(exempt=True),
        )
        verdict_rb, _ = pgv.evaluate_gate_verdict(snap_rb)
        self.assertEqual(verdict_rb["status"], "in_progress")
        self.assertIsNone(verdict_rb["conclusion"])
        self.assertEqual(verdict_rb["components"]["ci"]["mode"], "full-ci")

        # Missing published-release reconciliation on a changed pin MUST hard-fail!
        unreconciled = make_pin_receipt(
            classification="pin_only",
            pin_changed=True,
            is_pin_only=True,
            skip_extra_build=True,
            published_reconciled=False,
        )
        snap_unrec = make_pr_snapshot(
            fast_path_enabled=True,
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": unreconciled},
        )
        verdict_unrec, _ = pgv.evaluate_gate_verdict(snap_unrec)
        self.assertEqual(verdict_unrec["conclusion"], "failure")

    def test_pr_mixed_pin_and_nobuild_negative_cases(self):
        # Mixed pin + code: even with fast_path_enabled=True, MUST require full CI!
        mixed = make_pin_receipt(
            classification="mixed_pin",
            pin_changed=True,
            is_pin_only=False,
            skip_extra_build=False,
            published_reconciled=True,
        )
        snap_mixed = make_pr_snapshot(
            fast_path_enabled=True,
            ci_run=None,
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": mixed},
        )
        v_mixed, _ = pgv.evaluate_gate_verdict(snap_mixed)
        self.assertEqual(v_mixed["status"], "in_progress")

        # Mixed pin where Pin Gate failed MUST hard-fail even if full CI passed!
        snap_mixed_fail = make_pr_snapshot(
            fast_path_enabled=True,
            pin_gate={
                "run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "failure",
                "receipt": make_pin_receipt(
                    classification="mixed_pin", pin_changed=True, verdict="fail",
                    reasons=["PR checksum evidence differs from published GitHub Release"],
                ),
            },
        )
        v_fail, _ = pgv.evaluate_gate_verdict(snap_mixed_fail)
        self.assertEqual(v_fail["conclusion"], "failure")

        # nobuild label on changed pin MUST hard-fail!
        snap_nobuild = make_pr_snapshot(
            labels=["nobuild"],
            pin_gate={
                "run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success",
                "receipt": make_pin_receipt(
                    classification="pin_only", pin_changed=True, is_pin_only=True,
                    skip_extra_build=False, published_reconciled=True,
                ),
            },
        )
        v_nb, _ = pgv.evaluate_gate_verdict(snap_nobuild)
        self.assertEqual(v_nb["conclusion"], "failure")
        self.assertTrue(any("nobuild" in r for r in v_nb["reasons"]))

    def test_pr_description_edit_invalidates_stale_pr_report(self):
        snap = make_pr_snapshot()
        # Simulate PR body edit after pr-report ran (body_sha256 changed, receipt still holds old digest).
        snap["pr"]["body_sha256"] = pgv.body_sha256("## What\nEdited body without report!\n")
        verdict, _ = pgv.evaluate_gate_verdict(snap)
        self.assertEqual(verdict["conclusion"], "failure")
        self.assertTrue(any("stale body digest" in r for r in verdict["reasons"]))

    def test_merge_group_verifies_ci_and_every_included_pr_report(self):
        pr1_body = "## What\nPR 1.\n\n## Why\nReason 1.\n"
        pr2_body = "## What\nPR 2.\n\n## Why\nReason 2.\n"
        mg_snap = {
            "repository": "fixture/repo",
            "event_kind": "merge_group",
            "base_sha": BASE_SHA,
            "head_sha": MG_SHA,
            "mode": "enforcing",
            "fast_path_enabled": False,
            "pin_gate": {
                "run_id": 400, "run_attempt": 1, "status": "completed", "conclusion": "success",
                "receipt": make_pin_receipt(head_sha=MG_SHA),
            },
            "ci_run": make_ci_run(head_sha=MG_SHA, event="merge_group"),
            "merge_group": {
                "base_sha": BASE_SHA,
                "head_sha": MG_SHA,
                "head_ref": "refs/heads/gh-readonly-queue/main/pr-42-3333",
                "unmapped_commits": [],
                "included_prs": [
                    {
                        "number": 42, "base_sha": BASE_SHA, "head_sha": HEAD_SHA,
                        "body_sha256": pgv.body_sha256(pr1_body), "state": "OPEN",
                        "pr_report": make_pr_report(pr_number=42, head_sha=HEAD_SHA, body=pr1_body),
                    },
                    {
                        "number": 43, "base_sha": BASE_SHA, "head_sha": PR2_HEAD_SHA,
                        "body_sha256": pgv.body_sha256(pr2_body), "state": "OPEN",
                        "pr_report": make_pr_report(
                            pr_number=43, head_sha=PR2_HEAD_SHA, body=pr2_body, afl_verdict="verified",
                        ),
                    },
                ],
            },
        }
        verdict, _ = pgv.evaluate_gate_verdict(mg_snap)
        self.assertEqual(verdict["status"], "completed")
        self.assertEqual(verdict["conclusion"], "success")
        self.assertEqual(verdict["components"]["pr_report"]["prs_checked"], [42, 43])

        # If PR #43's description was edited since its report ran -> merge_group fails closed!
        mg_edited = json.loads(json.dumps(mg_snap))
        mg_edited["merge_group"]["included_prs"][1]["body_sha256"] = pgv.body_sha256("edited!")
        v_edit, _ = pgv.evaluate_gate_verdict(mg_edited)
        self.assertEqual(v_edit["conclusion"], "failure")

        # Unmapped commit in merge_group -> fails closed!
        mg_unmapped = json.loads(json.dumps(mg_snap))
        mg_unmapped["merge_group"]["unmapped_commits"] = ["9" * 40]
        v_unmap, _ = pgv.evaluate_gate_verdict(mg_unmapped)
        self.assertEqual(v_unmap["conclusion"], "failure")

        # Empty included_prs -> fails closed!
        mg_empty = json.loads(json.dumps(mg_snap))
        mg_empty["merge_group"]["included_prs"] = []
        v_empty, _ = pgv.evaluate_gate_verdict(mg_empty)
        self.assertEqual(v_empty["conclusion"], "failure")

    def test_generation_fencing_invalidates_prior_success_and_rejects_late_older_generation(self):
        # Generation 1 passes.
        snap1 = make_pr_snapshot()
        v1, state1 = pgv.evaluate_gate_verdict(snap1)
        self.assertEqual(v1["conclusion"], "success")
        self.assertEqual(state1["generation"], 1)

        # Rerun starts (run_attempt increments 1 -> 2, workflow_job queued) -> advances to gen 2,
        # invalidates prior success immediately!
        snap2 = make_pr_snapshot(
            ci_run=make_ci_run(run_id=100, run_attempt=2, status="in_progress", conclusion=None),
        )
        v2, state2 = pgv.evaluate_gate_verdict(snap2, previous_state=state1, trigger_job_status="queued")
        self.assertEqual(state2["generation"], 2)
        self.assertTrue(v2["generation_advanced"])
        self.assertTrue(v2["invalidated_prior_success"])
        self.assertEqual(v2["status"], "in_progress")
        self.assertIsNone(v2["conclusion"])

        # Late completion from older generation 1 arrives while generation 2 is active -> REJECTED!
        v_stale, state_after = pgv.evaluate_gate_verdict(snap1, previous_state=state2, event_generation=1)
        self.assertTrue(v_stale["stale_generation_rejected"])
        self.assertFalse(v_stale["publish_allowed"])
        self.assertEqual(state_after["generation"], 2)

        # Same-SHA PR edit also advances generation (2 -> 3)!
        snap3 = make_pr_snapshot(
            ci_run=make_ci_run(run_id=100, run_attempt=2, status="completed", conclusion="success"),
        )
        snap3["pr"]["body_sha256"] = pgv.body_sha256("edited on same sha")
        v3, state3 = pgv.evaluate_gate_verdict(snap3, previous_state=state2)
        self.assertEqual(state3["generation"], 3)
        self.assertEqual(v3["conclusion"], "failure")

    def test_skipped_required_ci_job_and_cancellation_fail_closed(self):
        snap_skip = make_pr_snapshot(
            ci_run=make_ci_run(jobs=[
                {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "skipped"},
            ])
        )
        v_skip, _ = pgv.evaluate_gate_verdict(snap_skip)
        self.assertEqual(v_skip["conclusion"], "failure")

        snap_cancel = make_pr_snapshot(
            ci_run=make_ci_run(status="completed", conclusion="cancelled"),
        )
        v_cancel, _ = pgv.evaluate_gate_verdict(snap_cancel)
        self.assertEqual(v_cancel["conclusion"], "cancelled")

    def test_rollback_disabled_shadow_and_cli_dry_run(self):
        snap_disabled = make_pr_snapshot(mode="disabled")
        v_dis, _ = pgv.evaluate_gate_verdict(snap_disabled)
        self.assertFalse(v_dis["enabled"])
        pub_dis = pgv.publish_check_run("fixture/repo", v_dis, dry_run=True)
        self.assertFalse(pub_dis["published"])

        snap_shadow = make_pr_snapshot(mode="shadow")
        v_sh, _ = pgv.evaluate_gate_verdict(snap_shadow)
        self.assertTrue(v_sh["enabled"])
        self.assertIn("[shadow]", v_sh["summary"])
        pub_sh = pgv.publish_check_run("fixture/repo", v_sh, dry_run=True)
        self.assertEqual(pub_sh["payload"]["name"], "ci / gate-verdict")
        self.assertEqual(pub_sh["payload"]["conclusion"], "success")

        with tempfile.TemporaryDirectory() as tmp:
            snap_file = Path(tmp) / "snap.json"
            out_file = Path(tmp) / "verdict.json"
            state_file = Path(tmp) / "state.json"
            snap_file.write_text(json.dumps(snap_shadow))
            res = subprocess.run(
                [
                    sys.executable, "-I", str(SCRIPTS / "publish-gate-verdict.py"),
                    "publish", "--snapshot", str(snap_file), "--state-file", str(state_file),
                    "--output", str(out_file), "--dry-run",
                ],
                capture_output=True, text=True, check=True,
            )
            parsed = json.loads(out_file.read_text())
            self.assertEqual(parsed["conclusion"], "success")
            self.assertTrue(parsed["publish_result"]["dry_run"])

            # Also exercise pr-report-receipt CLI helper.
            body_file = Path(tmp) / "body.md"
            rec_file = Path(tmp) / "receipt.json"
            body_file.write_text("## What\nHello\n")
            subprocess.run(
                [
                    sys.executable, "-I", str(SCRIPTS / "publish-gate-verdict.py"),
                    "pr-report-receipt", "--repo", "fixture/repo", "--pr-number", "42",
                    "--base-sha", BASE_SHA, "--head-sha", HEAD_SHA,
                    "--body-file", str(body_file), "--exempt", "false",
                    "--afl-verdict", "not-required", "--run-id", "55", "--run-attempt", "1",
                    "--output", str(rec_file),
                ],
                capture_output=True, text=True, check=True,
            )
            rec = json.loads(rec_file.read_text())
            self.assertEqual(rec["schema"], "af.pr-report-receipt/1")
            self.assertEqual(rec["body_sha256"], pgv.body_sha256("## What\nHello\n"))

    def test_gate_verdict_and_ci_workflows_wire_merge_group_and_trusted_base(self):
        gv = (ROOT / ".github/workflows/gate-verdict.yml").read_text()
        self.assertIn("workflow_run:", gv)
        self.assertIn("workflow_job:", gv)
        self.assertIn("pull_request_target:", gv)
        self.assertIn("merge_group:", gv)
        self.assertIn("cancel-in-progress: false", gv)
        self.assertIn("AF_ENABLE_CANONICAL_VERDICT", gv)
        self.assertIn("AF_ENABLE_PIN_FAST_PATH", gv)
        self.assertIn("scripts/publish-gate-verdict.py", gv)

        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertIn("merge_group:", ci)

        val = (ROOT / ".github/workflows/validate.yml").read_text()
        self.assertIn('elif [ "$EVENT_NAME" = merge_group ]; then', val)
        self.assertIn("AF_PIN_PUBLISHED_REPO:", val)

        runbook = (ROOT / "docs/release-runbook.md").read_text()
        self.assertIn("AF_ENABLE_PIN_FAST_PATH", runbook)
        self.assertIn("AF_ENABLE_CANONICAL_VERDICT", runbook)
        self.assertIn("ci / gate-verdict", runbook)
        self.assertIn("AF_HARNESS_EXACT_RELEASE=true", runbook)


if __name__ == "__main__":
    unittest.main()
