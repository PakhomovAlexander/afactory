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
        self.assertIn("github.event.workflow_job.workflow_name", gv)
        self.assertIn("AF_ENABLE_CANONICAL_VERDICT", gv)
        self.assertIn("AF_ENABLE_PIN_FAST_PATH", gv)
        self.assertIn("scripts/publish-gate-verdict.py", gv)

        pr_rep = (ROOT / ".github/workflows/pr-report.yml").read_text()
        self.assertIn("run-name:", pr_rep)
        self.assertIn("report-receipt:", pr_rep)
        self.assertIn("scripts/publish-gate-verdict.py pr-report-receipt", pr_rep)
        self.assertIn("pr-report-receipt-${{ github.event.pull_request.number }}-", pr_rep)

        pg = (ROOT / ".github/workflows/pin-gate.yml").read_text()
        self.assertIn("run-name:", pg)
        self.assertIn("pin-gate-receipt-", pg)

        ci = (ROOT / ".github/workflows/ci.yml").read_text()
        self.assertIn("merge_group:", ci)

        val = (ROOT / ".github/workflows/validate.yml").read_text()
        self.assertIn('elif [ "$EVENT_NAME" = merge_group ]; then', val)
        self.assertIn("AF_PIN_PUBLISHED_REPO:", val)
        self.assertIn('if [ "$EVENT_NAME" = merge_group ]', val)

        runbook = (ROOT / "docs/release-runbook.md").read_text()
        self.assertIn("AF_ENABLE_PIN_FAST_PATH", runbook)
        self.assertIn("AF_ENABLE_CANONICAL_VERDICT", runbook)
        self.assertIn("ci / gate-verdict", runbook)
        self.assertIn("AF_HARNESS_EXACT_RELEASE=true", runbook)

    def test_live_collection_isolates_concurrent_prs_on_same_base_sha(self):
        pr42_body = "## What\nPR 42.\n\n## Why\nReason 42.\n"
        pr43_body = "## What\nPR 43.\n\n## Why\nReason 43.\n"
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA)
        pin43 = make_pin_receipt(base_sha=BASE_SHA, head_sha=PR2_HEAD_SHA)
        pin43["pr_number"] = 43
        rep42 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr42_body)["receipt"]
        rep43 = make_pr_report(pr_number=43, base_sha=BASE_SHA, head_sha=PR2_HEAD_SHA, body=pr43_body)["receipt"]

        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42,
                "base": {"sha": BASE_SHA},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"},
                "body": pr42_body,
                "draft": False,
                "labels": [],
            },
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={HEAD_SHA}&per_page=50&event=pull_request": {
                "workflow_runs": [{
                    "id": 100, "run_attempt": 1, "event": "pull_request",
                    "head_sha": HEAD_SHA, "status": "completed", "conclusion": "success",
                }],
            },
            "repos/fixture/repo/actions/runs/100/attempts/1/jobs?per_page=100": {
                "jobs": [
                    {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                    {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
                ],
            },
            # PR #43 ran MORE RECENTLY (higher run ID) on the SAME base_sha!
            "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [
                    {
                        "id": 302, "run_attempt": 1, "event": "pull_request_target",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "failure",
                        "display_title": f"Pin Gate #pr:43:{PR2_HEAD_SHA}",
                    },
                    {
                        "id": 301, "run_attempt": 1, "event": "pull_request_target",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                        "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                    },
                ],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [
                    {
                        "id": 202, "run_attempt": 1, "event": "pull_request_target",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "failure",
                        "display_title": f"PR report #pr:43:{PR2_HEAD_SHA}",
                    },
                    {
                        "id": 201, "run_attempt": 1, "event": "pull_request_target",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    },
                ],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-"): pin42,
            (302, "pin-gate-receipt-pr-43-"): pin43,
            (201, "pr-report-receipt-42-"): rep42,
            (202, "pr-report-receipt-43-"): rep43,
        }

        def fake_api(endpoint, *, method="GET", body=None):
            self.assertEqual(method, "GET")
            if endpoint not in api_responses:
                raise AssertionError(f"unexpected endpoint: {endpoint}")
            return api_responses[endpoint]

        def fake_art(repo, run_id, prefix, filename):
            return artifacts.get((run_id, prefix))

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "event.json"
            # Trigger via workflow_run from PR report (head_sha=BASE_SHA, empty pull_requests list!)
            ev_path.write_text(json.dumps({
                "workflow_run": {
                    "id": 201,
                    "event": "pull_request_target",
                    "head_sha": BASE_SHA,
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    "pull_requests": [],
                }
            }))
            snap = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="workflow_run", mode="enforcing",
                api_caller=fake_api, artifact_loader=fake_art,
            )
            self.assertEqual(snap["pr"]["number"], 42)
            self.assertEqual(snap["pin_gate"]["run_id"], 301)
            self.assertEqual(snap["pr_report"]["run_id"], 201)
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["conclusion"], "success")

    def test_live_workflow_job_trigger_and_cross_attempt_ci_jobs(self):
        pr_body = "## What\nChange.\n\n## Why\nReason.\n"
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA)
        rep42 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body)["receipt"]

        api_responses = {
            "repos/fixture/repo/actions/runs/100": {
                "id": 100, "run_attempt": 2, "event": "pull_request",
                "head_sha": HEAD_SHA, "status": "completed", "conclusion": "success",
                "pull_requests": [{"number": 42}],
            },
            "repos/fixture/repo/pulls/42": {
                "number": 42, "base": {"sha": BASE_SHA},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"},
                "body": pr_body, "draft": False, "labels": [],
            },
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={HEAD_SHA}&per_page=50&event=pull_request": {
                "workflow_runs": [{
                    "id": 100, "run_attempt": 2, "event": "pull_request",
                    "head_sha": HEAD_SHA, "status": "completed", "conclusion": "success",
                }],
            },
            # Attempt 1: lint passed, check failed. Attempt 2: only check reran and passed.
            "repos/fixture/repo/actions/runs/100/attempts/1/jobs?per_page=100": {
                "jobs": [
                    {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                    {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "failure"},
                ],
            },
            "repos/fixture/repo/actions/runs/100/attempts/2/jobs?per_page=100": {
                "jobs": [
                    {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
                ],
            },
            "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-"): pin42,
            (201, "pr-report-receipt-42-"): rep42,
        }

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "job-event.json"
            ev_path.write_text(json.dumps({
                "workflow_job": {"run_id": 100, "status": "completed", "workflow_name": "CI"}
            }))
            snap = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="workflow_job", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, pref, fn: artifacts.get((rid, pref)),
            )
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["conclusion"], "success")

            # Now simulate attempt 2 failure invalidating attempt 1 pass!
            api_responses["repos/fixture/repo/actions/runs/100/attempts/1/jobs?per_page=100"]["jobs"][1]["conclusion"] = "success"
            api_responses["repos/fixture/repo/actions/runs/100/attempts/2/jobs?per_page=100"]["jobs"][0]["conclusion"] = "failure"
            snap_bad = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="workflow_job", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, pref, fn: artifacts.get((rid, pref)),
            )
            verdict_bad, _ = pgv.evaluate_gate_verdict(snap_bad)
            self.assertEqual(verdict_bad["conclusion"], "failure")

    def test_check_run_generation_state_roundtrip_and_pre_publish_recheck(self):
        snap = make_pr_snapshot()
        verdict, state = pgv.evaluate_gate_verdict(snap)
        published_runs = []

        def fake_api(endpoint, *, method="GET", body=None):
            if method == "POST" and endpoint == "repos/fixture/repo/check-runs":
                published_runs.append(body)
                return {"id": 900 + len(published_runs)}
            if method == "GET" and "/check-runs?" in endpoint:
                return {"check_runs": published_runs}
            raise AssertionError(f"unexpected call: {method} {endpoint}")

        res1 = pgv.publish_check_run(
            "fixture/repo", verdict, gen_state=state, recheck_live_generation=True, api_caller=fake_api
        )
        self.assertTrue(res1["published"])
        self.assertEqual(res1["payload"]["external_id"], "af-gate-verdict:gen:1")

        loaded = pgv.load_check_run_state("fixture/repo", HEAD_SHA, api_caller=fake_api)
        self.assertEqual(loaded["generation"], 1)
        self.assertEqual(loaded["last_published_conclusion"], "success")

        # Simulate concurrent newer generation (gen=2) written to check-runs before gen=1 finishes publishing!
        state2 = dict(state, generation=2, last_published_status="in_progress", last_published_conclusion=None)
        published_runs.append({
            "name": pgv.CHECK_RUN_NAME,
            "head_sha": HEAD_SHA,
            "status": "in_progress",
            "output": {"title": "gen 2", "summary": "gen 2", "text": pgv.encode_generation_state_marker(state2)},
        })
        res_stale = pgv.publish_check_run(
            "fixture/repo", verdict, gen_state=state, recheck_live_generation=True, api_caller=fake_api
        )
        self.assertFalse(res_stale["published"])
        self.assertTrue(res_stale["stale_generation_rejected"])
        self.assertEqual(res_stale["live_generation"], 2)


if __name__ == "__main__":
    unittest.main()
