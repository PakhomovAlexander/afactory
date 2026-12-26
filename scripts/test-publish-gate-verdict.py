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
    run_id=300,
    run_attempt=1,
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
        "run_id": run_id,
        "run_attempt": run_attempt,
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
                "receipt": make_pin_receipt(head_sha=MG_SHA, run_id=400, run_attempt=1),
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
        self.assertIn("resolve-sha", gv)
        self.assertIn("needs.resolve-candidate.outputs.candidate_sha", gv)
        self.assertNotIn("workflow_run.display_title", gv)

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
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1)
        pin43 = make_pin_receipt(base_sha=BASE_SHA, head_sha=PR2_HEAD_SHA, run_id=302, run_attempt=1)
        pin43["pr_number"] = 43
        rep42 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr42_body, run_id=201, run_attempt=1)["receipt"]
        rep43 = make_pr_report(pr_number=43, base_sha=BASE_SHA, head_sha=PR2_HEAD_SHA, body=pr43_body, run_id=202, run_attempt=1)["receipt"]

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
                        "path": ".github/workflows/pin-gate.yml",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "failure",
                        "display_title": f"Pin Gate #pr:43:{PR2_HEAD_SHA}",
                    },
                    {
                        "id": 301, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pin-gate.yml",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                        "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                    },
                ],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [
                    {
                        "id": 202, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "failure",
                        "display_title": f"PR report #pr:43:{PR2_HEAD_SHA}",
                    },
                    {
                        "id": 201, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    },
                ],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (302, "pin-gate-receipt-pr-43-302-1"): pin43,
            (201, "pr-report-receipt-42-201-1"): rep42,
            (202, "pr-report-receipt-43-202-1"): rep43,
        }

        def fake_api(endpoint, *, method="GET", body=None):
            self.assertEqual(method, "GET")
            if endpoint not in api_responses:
                raise AssertionError(f"unexpected endpoint: {endpoint}")
            return api_responses[endpoint]

        def fake_art(repo, run_id, name, filename):
            return artifacts.get((run_id, name))

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "event.json"
            # Trigger via workflow_run from PR report (head_sha=BASE_SHA, empty pull_requests list!)
            ev_path.write_text(json.dumps({
                "workflow_run": {
                    "id": 201,
                    "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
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
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1)
        rep42 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=1)["receipt"]

        api_responses = {
            "repos/fixture/repo/actions/runs/100": {
                "id": 100, "run_attempt": 2, "event": "pull_request",
                "path": ".github/workflows/ci.yml",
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
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (201, "pr-report-receipt-42-201-1"): rep42,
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

    def test_pr_report_receipt_preserves_crlf_line_endings(self):
        crlf_body = "## What\r\nGitHub Web UI PR body.\r\n\r\n## Why\r\nPreserves CRLF.\r\n"
        with tempfile.TemporaryDirectory() as tmp:
            body_file = Path(tmp) / "live-body.md"
            rec_file = Path(tmp) / "receipt.json"
            body_file.write_text(crlf_body, encoding="utf-8", newline="")
            subprocess.run(
                [
                    sys.executable, "-I", str(SCRIPTS / "publish-gate-verdict.py"),
                    "pr-report-receipt", "--repo", "fixture/repo", "--pr-number", "42",
                    "--base-sha", BASE_SHA, "--head-sha", HEAD_SHA,
                    "--body-file", str(body_file), "--exempt", "false",
                    "--afl-verdict", "not-required", "--run-id", "200", "--run-attempt", "1",
                    "--output", str(rec_file),
                ],
                capture_output=True, text=True, check=True,
            )
            receipt = json.loads(rec_file.read_text(encoding="utf-8"))
            self.assertEqual(receipt["body_sha256"], pgv.body_sha256(crlf_body))
            self.assertNotEqual(receipt["body_sha256"], pgv.body_sha256(crlf_body.replace("\r\n", "\n")))

            snap = make_pr_snapshot()
            snap["pr"]["body_sha256"] = pgv.body_sha256(crlf_body)
            snap["pr_report"] = {
                "run_id": 200, "run_attempt": 1, "status": "completed", "conclusion": "success",
                "receipt": receipt,
            }
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["status"], "completed")
            self.assertEqual(verdict["conclusion"], "success")

    def test_untrusted_ci_display_title_cannot_spoof_victim_pr_or_merge_group(self):
        # Title parsing rejects untrusted paths, untrusted events, and unanchored titles.
        self.assertEqual(
            pgv.parse_trusted_run_title(
                f"Pin Gate #pr:42:{HEAD_SHA}",
                workflow_path=".github/workflows/ci.yml",
                event="pull_request",
            ),
            (None, None, None),
        )
        self.assertEqual(
            pgv.parse_trusted_run_title(
                f"fix: #pr:42:{HEAD_SHA}",
                workflow_path=".github/workflows/pin-gate.yml",
                event="pull_request_target",
            ),
            (None, None, None),
        )
        self.assertEqual(
            pgv.parse_trusted_run_title(
                f"PR report #mg:{MG_SHA}",
                workflow_path=".github/workflows/pr-report.yml",
                event="merge_group",
            ),
            (None, None, None),
        )
        self.assertEqual(
            pgv.parse_trusted_run_title(
                f"Pin Gate #pr:42:{HEAD_SHA}",
                workflow_path=".github/workflows/pin-gate.yml",
                event="pull_request_target",
            ),
            ("pr", 42, HEAD_SHA),
        )
        self.assertEqual(
            pgv.parse_trusted_run_title(
                f"Pin Gate #mg:{MG_SHA}",
                workflow_path=".github/workflows/pin-gate.yml",
                event="merge_group",
            ),
            ("mg", None, MG_SHA),
        )

        # Attacker PR #99 puts victim PR #42 or victim merge_group markers in CI display_title.
        attacker_sha = "a" * 40
        attacker_body = "## What\nAttacker PR.\n"
        for spoof_title in (
            f"fix: #pr:42:{HEAD_SHA}",
            f"Pin Gate #pr:42:{HEAD_SHA}",
            f"fix: #mg:{MG_SHA}",
            f"Pin Gate #mg:{MG_SHA}",
        ):
            with self.subTest(spoof_title=spoof_title):
                api_responses = {
                    "repos/fixture/repo/actions/runs/999": {
                        "id": 999, "run_attempt": 1, "event": "pull_request",
                        "path": ".github/workflows/ci.yml",
                        "head_sha": attacker_sha, "status": "in_progress", "conclusion": None,
                        "display_title": spoof_title,
                        "pull_requests": [{"number": 99, "head": {"sha": attacker_sha}}],
                    },
                    "repos/fixture/repo/pulls/99": {
                        "number": 99, "base": {"sha": BASE_SHA},
                        "head": {"sha": attacker_sha, "ref": "attacker/spoof"},
                        "body": attacker_body, "draft": False, "labels": [],
                    },
                    f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={attacker_sha}&per_page=50&event=pull_request": {
                        "workflow_runs": [{
                            "id": 999, "run_attempt": 1, "event": "pull_request",
                            "head_sha": attacker_sha, "status": "in_progress", "conclusion": None,
                        }],
                    },
                    "repos/fixture/repo/actions/runs/999/attempts/1/jobs?per_page=100": {"jobs": []},
                    "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                        "workflow_runs": [],
                    },
                    "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                        "workflow_runs": [],
                    },
                }

                def fake_api(endpoint, *, method="GET", body=None):
                    self.assertNotIn("/pulls/42", endpoint)
                    self.assertNotIn(MG_SHA, endpoint)
                    return api_responses[endpoint]

                with tempfile.TemporaryDirectory() as tmp:
                    ev_path = Path(tmp) / "ci-job.json"
                    ev_path.write_text(json.dumps({
                        "workflow_job": {
                            "run_id": 999, "run_attempt": 1, "status": "in_progress",
                            "workflow_name": "CI", "head_sha": attacker_sha,
                        }
                    }))
                    resolved_sha = pgv.resolve_candidate_sha(
                        "fixture/repo", ev_path, event_name="workflow_job", api_caller=fake_api,
                    )
                    self.assertEqual(resolved_sha, attacker_sha)
                    snap = pgv.collect_live_snapshot(
                        "fixture/repo", ev_path, event_name="workflow_job", mode="enforcing",
                        api_caller=fake_api, artifact_loader=lambda *a: None,
                    )
                    self.assertEqual(snap["event_kind"], "pull_request")
                    self.assertEqual(snap["pr"]["number"], 99)
                    self.assertEqual(snap["head_sha"], attacker_sha)

        # Merge group title head_sha mismatch on Pin Gate must fail closed.
        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "bad-mg.json"
            ev_path.write_text(json.dumps({
                "workflow_run": {
                    "id": 700, "run_attempt": 1, "event": "merge_group",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": MG_SHA,
                    "display_title": f"Pin Gate #mg:{HEAD_SHA}",
                }
            }))
            with self.assertRaisesRegex(ValueError, "does not match workflow_run head_sha"):
                pgv.resolve_candidate_sha("fixture/repo", ev_path, event_name="workflow_run")

    def test_rerun_attempt_scoped_artifact_matching_and_receipt_attempt_binding(self):
        pr_body = "## What\nRerun test.\n\n## Why\nReason.\n"
        # Both attempt-1 and attempt-2 receipts exist for Pin Gate (run 301) and PR report (run 201)!
        pin_att1 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1, verdict="fail")
        pin_att2 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=2, verdict="pass")
        rep_att1 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=1)["receipt"]
        rep_att2 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=2)["receipt"]

        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42, "base": {"sha": BASE_SHA},
                "head": {"sha": HEAD_SHA, "ref": "feat/rerun"},
                "body": pr_body, "draft": False, "labels": [],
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
            "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 301, "run_attempt": 2, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 2, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts_by_run = {
            301: {
                "pin-gate-receipt-pr-42-301-1": pin_att1,
                "pin-gate-receipt-pr-42-301-2": pin_att2,
            },
            201: {
                "pr-report-receipt-42-201-1": rep_att1,
                "pr-report-receipt-42-201-2": rep_att2,
            },
        }

        def exact_loader(repo, run_id, artifact_name, filename):
            return artifacts_by_run.get(run_id, {}).get(artifact_name)

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "pr.json"
            ev_path.write_text(json.dumps({"pull_request": {"number": 42}}))
            snap = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=exact_loader,
            )
            self.assertEqual(snap["pin_gate"]["run_attempt"], 2)
            self.assertEqual(snap["pin_gate"]["receipt"]["run_attempt"], 2)
            self.assertEqual(snap["pr_report"]["run_attempt"], 2)
            self.assertEqual(snap["pr_report"]["receipt"]["run_attempt"], 2)
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["conclusion"], "success")

            # Verify _download_json_artifact itself selects ONLY exact attempt-scoped artifact name
            # when both attempt-1 and attempt-2 exist in GitHub's artifact listing.
            listing_calls = []

            def listing_api(endpoint, *, method="GET", body=None):
                listing_calls.append(endpoint)
                return {
                    "total_count": 2,
                    "artifacts": [
                        {"id": 11, "name": "pin-gate-receipt-pr-42-301-1", "expired": False},
                        {"id": 12, "name": "pin-gate-receipt-pr-42-301-2", "expired": False},
                    ],
                }

            # Missing attempt-3 artifact MUST return None (never fall back to attempt-1 or attempt-2!).
            self.assertIsNone(
                pgv._download_json_artifact(
                    "fixture/repo", 301, "pin-gate-receipt-pr-42-301-3", "pin-gate-receipt.json",
                    api_caller=listing_api,
                )
            )

            # If attempt-2 receipt is missing while attempt-1 exists, verdict MUST fail closed.
            del artifacts_by_run[301]["pin-gate-receipt-pr-42-301-2"]
            snap_missing = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=exact_loader,
            )
            self.assertIsNone(snap_missing["pin_gate"]["receipt"])
            v_missing, _ = pgv.evaluate_gate_verdict(snap_missing)
            self.assertEqual(v_missing["conclusion"], "failure")

            # Receipt with mismatched run_attempt (attempt 1 stuffed into attempt 2) MUST fail closed!
            artifacts_by_run[301]["pin-gate-receipt-pr-42-301-2"] = dict(pin_att2, run_attempt=1)
            snap_mismatch = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=exact_loader,
            )
            v_mis, _ = pgv.evaluate_gate_verdict(snap_mismatch)
            self.assertEqual(v_mis["conclusion"], "failure")
            self.assertTrue(any("run_id/run_attempt" in r for r in v_mis["reasons"]))

            # PR report receipt with mismatched run_attempt MUST also fail closed!
            artifacts_by_run[301]["pin-gate-receipt-pr-42-301-2"] = pin_att2
            artifacts_by_run[201]["pr-report-receipt-42-201-2"] = dict(rep_att2, run_attempt=1)
            snap_rep_mis = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=exact_loader,
            )
            v_rep_mis, _ = pgv.evaluate_gate_verdict(snap_rep_mis)
            self.assertEqual(v_rep_mis["conclusion"], "failure")
            self.assertTrue(any("run_id/run_attempt" in r for r in v_rep_mis["reasons"]))

    def test_per_sha_resolve_pagination_patch_in_place_and_equal_gen_race(self):
        # 1. All trigger event types for PR #42 resolve to the exact same candidate SHA (HEAD_SHA),
        #    while PR #43 on the SAME base SHA resolves to PR2_HEAD_SHA (no base_sha collision!).
        api_map = {
            "repos/fixture/repo/pulls/42": {"number": 42, "base": {"sha": BASE_SHA}, "head": {"sha": HEAD_SHA}},
            "repos/fixture/repo/pulls/43": {"number": 43, "base": {"sha": BASE_SHA}, "head": {"sha": PR2_HEAD_SHA}},
            "repos/fixture/repo/actions/runs/100": {
                "id": 100, "event": "pull_request", "path": ".github/workflows/ci.yml",
                "head_sha": HEAD_SHA, "display_title": "feat: commit title",
                "pull_requests": [{"number": 42, "head": {"sha": HEAD_SHA}}],
            },
            "repos/fixture/repo/actions/runs/301": {
                "id": 301, "event": "pull_request_target", "path": ".github/workflows/pin-gate.yml",
                "head_sha": BASE_SHA, "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
            },
            "repos/fixture/repo/actions/runs/302": {
                "id": 302, "event": "pull_request_target", "path": ".github/workflows/pin-gate.yml",
                "head_sha": BASE_SHA, "display_title": f"Pin Gate #pr:43:{PR2_HEAD_SHA}",
            },
            "repos/fixture/repo/actions/runs/201": {
                "id": 201, "event": "pull_request_target", "path": ".github/workflows/pr-report.yml",
                "head_sha": BASE_SHA, "display_title": f"PR report #pr:42:{HEAD_SHA}",
            },
        }
        pr42_events = [
            ("pull_request_target", {"pull_request": {"number": 42, "head": {"sha": HEAD_SHA}}}),
            ("workflow_run", {"workflow_run": api_map["repos/fixture/repo/actions/runs/100"]}),
            ("workflow_job", {"workflow_job": {"run_id": 100, "head_sha": HEAD_SHA, "workflow_name": "CI"}}),
            ("workflow_run", {"workflow_run": api_map["repos/fixture/repo/actions/runs/301"]}),
            ("workflow_job", {"workflow_job": {"run_id": 301, "head_sha": BASE_SHA, "workflow_name": "Pin Gate"}}),
            ("workflow_run", {"workflow_run": api_map["repos/fixture/repo/actions/runs/201"]}),
            ("workflow_job", {"workflow_job": {"run_id": 201, "head_sha": BASE_SHA, "workflow_name": "PR report"}}),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            for idx, (ev_name, payload) in enumerate(pr42_events):
                p = Path(tmp) / f"ev-{idx}.json"
                p.write_text(json.dumps(payload))
                sha = pgv.resolve_candidate_sha(
                    "fixture/repo", p, event_name=ev_name, api_caller=lambda ep, **kw: api_map[ep],
                )
                self.assertEqual(sha, HEAD_SHA, f"mismatch on {ev_name} #{idx}")
            # PR #43 Pin Gate workflow_job on same BASE_SHA resolves to PR2_HEAD_SHA (distinct group!).
            p43 = Path(tmp) / "ev-43.json"
            p43.write_text(json.dumps({
                "workflow_job": {"run_id": 302, "head_sha": BASE_SHA, "workflow_name": "Pin Gate"}
            }))
            self.assertEqual(
                pgv.resolve_candidate_sha(
                    "fixture/repo", p43, event_name="workflow_job", api_caller=lambda ep, **kw: api_map[ep],
                ),
                PR2_HEAD_SHA,
            )

        # 2. Pagination: load_check_run_state reads beyond page 1 (>100 check-runs) to recover gen=105.
        def paged_api(endpoint, *, method="GET", body=None):
            if endpoint.endswith("&page=1"):
                return {
                    "total_count": 105,
                    "check_runs": [
                        {
                            "id": i, "name": pgv.CHECK_RUN_NAME, "status": "completed",
                            "output": {"text": pgv.encode_generation_state_marker({
                                "schema": pgv.GENERATION_STATE_SCHEMA, "head_sha": HEAD_SHA,
                                "generation": i, "last_published_status": "completed",
                                "last_published_conclusion": "success",
                            })},
                        }
                        for i in range(1, 101)
                    ],
                }
            if endpoint.endswith("&page=2"):
                return {
                    "total_count": 105,
                    "check_runs": [
                        {
                            "id": i, "name": pgv.CHECK_RUN_NAME, "status": "completed",
                            "output": {"text": pgv.encode_generation_state_marker({
                                "schema": pgv.GENERATION_STATE_SCHEMA, "head_sha": HEAD_SHA,
                                "generation": i, "last_published_status": "completed",
                                "last_published_conclusion": "failure",
                            })},
                        }
                        for i in range(101, 106)
                    ],
                }
            raise AssertionError(f"unexpected endpoint: {endpoint}")

        paged_state = pgv.load_check_run_state("fixture/repo", HEAD_SHA, api_caller=paged_api)
        self.assertEqual(paged_state["generation"], 105)
        self.assertEqual(paged_state["last_published_conclusion"], "failure")

        # 3. PATCH-in-place avoids orphaned in_progress check-runs; POST only for new or completed->in_progress.
        store = []
        calls = []

        def check_run_api(endpoint, *, method="GET", body=None):
            calls.append((method, endpoint))
            if method == "GET" and "/check-runs?" in endpoint:
                return {"total_count": len(store), "check_runs": list(store)}
            if method == "POST" and endpoint == "repos/fixture/repo/check-runs":
                cr = {"id": 500 + len(store) + 1, **body}
                store.append(cr)
                return cr
            if method == "PATCH" and endpoint.startswith("repos/fixture/repo/check-runs/"):
                cid = int(endpoint.rsplit("/", 1)[1])
                for cr in store:
                    if cr["id"] == cid:
                        cr.update(body)
                        return cr
                raise AssertionError(f"missing check-run {cid}")
            raise AssertionError(f"unexpected {method} {endpoint}")

        # Step A: initial in_progress -> POST #501
        snap_ip = make_pr_snapshot(ci_run=make_ci_run(status="in_progress", conclusion=None))
        v_ip, st_ip = pgv.evaluate_gate_verdict(snap_ip)
        r_a = pgv.publish_check_run(
            "fixture/repo", v_ip, gen_state=st_ip, previous_state=None,
            recheck_live_generation=True, api_caller=check_run_api,
        )
        self.assertTrue(r_a["published"])
        self.assertEqual(r_a["method"], "POST")
        self.assertEqual(len(store), 1)
        self.assertEqual(store[0]["status"], "in_progress")

        # Step B: same gen=1 transitions in_progress -> completed/success -> PATCH #501 (no orphan!)
        snap_ok = make_pr_snapshot()
        v_ok, st_ok = pgv.evaluate_gate_verdict(snap_ok, previous_state=st_ip)
        self.assertEqual(st_ok["generation"], 1)
        r_b = pgv.publish_check_run(
            "fixture/repo", v_ok, gen_state=st_ok, previous_state=st_ip,
            recheck_live_generation=True, api_caller=check_run_api,
        )
        self.assertTrue(r_b["published"])
        self.assertEqual(r_b["method"], "PATCH")
        self.assertEqual(r_b["check_run_id"], 501)
        self.assertEqual(len(store), 1)
        self.assertEqual(store[0]["status"], "completed")
        self.assertEqual(store[0]["conclusion"], "success")

        # Step C: rerun invalidates completed/success -> in_progress (gen=2) -> POST #502 (GitHub forbids PATCH completed->in_progress)
        snap_rerun = make_pr_snapshot(ci_run=make_ci_run(run_id=100, run_attempt=2, status="in_progress", conclusion=None))
        v_rr, st_rr = pgv.evaluate_gate_verdict(snap_rerun, previous_state=st_ok)
        self.assertEqual(st_rr["generation"], 2)
        r_c = pgv.publish_check_run(
            "fixture/repo", v_rr, gen_state=st_rr, previous_state=st_ok,
            recheck_live_generation=True, api_caller=check_run_api,
        )
        self.assertTrue(r_c["published"])
        self.assertEqual(r_c["method"], "POST")
        self.assertEqual(len(store), 2)

        # 4. Equal-generation race: two concurrent publishers both start from previous_state=None (gen=1).
        #    Publisher B writes gen=1 in_progress; racing Publisher A (gen=1 success) MUST be rejected!
        race_store = []

        def race_api(endpoint, *, method="GET", body=None):
            if method == "GET" and "/check-runs?" in endpoint:
                return {"total_count": len(race_store), "check_runs": list(race_store)}
            if method == "POST" and endpoint == "repos/fixture/repo/check-runs":
                cr = {"id": 800 + len(race_store) + 1, **body}
                race_store.append(cr)
                return cr
            if method == "PATCH":
                raise AssertionError("racing success must not PATCH concurrent in_progress/failure")
            raise AssertionError(f"unexpected {method} {endpoint}")

        v_race_b, st_race_b = pgv.evaluate_gate_verdict(snap_ip, previous_state=None)
        v_race_a, st_race_a = pgv.evaluate_gate_verdict(snap_ok, previous_state=None)
        self.assertEqual(st_race_b["generation"], 1)
        self.assertEqual(st_race_a["generation"], 1)

        pub_b = pgv.publish_check_run(
            "fixture/repo", v_race_b, gen_state=st_race_b, previous_state=None,
            recheck_live_generation=True, api_caller=race_api,
        )
        self.assertTrue(pub_b["published"])
        pub_a = pgv.publish_check_run(
            "fixture/repo", v_race_a, gen_state=st_race_a, previous_state=None,
            recheck_live_generation=True, api_caller=race_api,
        )
        self.assertFalse(pub_a["published"])
        self.assertTrue(pub_a["stale_generation_rejected"])
        self.assertEqual(pub_a["reason"], "equal_generation_race_on_recheck")
        self.assertEqual(len(race_store), 1)
        self.assertEqual(race_store[0]["status"], "in_progress")

        # Also reject equal-generation race when both started from st_race_b (gen=1 in_progress),
        # B wrote gen=1 failure, and A tries to write gen=1 success!
        snap_fail = make_pr_snapshot(ci_run=make_ci_run(status="completed", conclusion="failure"))
        v_fail, st_fail = pgv.evaluate_gate_verdict(snap_fail, previous_state=st_race_b)
        self.assertEqual(st_fail["generation"], 1)
        race_store[0]["status"] = "completed"
        race_store[0]["conclusion"] = "failure"
        race_store[0]["output"]["text"] = pgv.encode_generation_state_marker(st_fail)

        v_ok_race, st_ok_race = pgv.evaluate_gate_verdict(snap_ok, previous_state=st_race_b)
        pub_fail_race = pgv.publish_check_run(
            "fixture/repo", v_ok_race, gen_state=st_ok_race, previous_state=st_race_b,
            recheck_live_generation=True, api_caller=race_api,
        )
        self.assertFalse(pub_fail_race["published"])
        self.assertTrue(pub_fail_race["stale_generation_rejected"])

    def test_pin_fast_path_immune_to_active_ci_workflow_jobs_but_respects_required_jobs(self):
        pr_body = "## What\nPin release 0.3.0.\n"
        pin_receipt = make_pin_receipt(
            classification="pin_only",
            pin_changed=True,
            is_pin_only=True,
            skip_extra_build=True,
            published_reconciled=True,
            run_id=301,
            run_attempt=1,
        )
        rep_receipt = make_pr_report(
            pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body,
            exempt=True, run_id=201, run_attempt=1,
        )["receipt"]

        api_responses = {
            "repos/fixture/repo/actions/runs/100": {
                "id": 100, "run_attempt": 1, "event": "pull_request",
                "path": ".github/workflows/ci.yml",
                "head_sha": HEAD_SHA, "status": "in_progress", "conclusion": None,
                "pull_requests": [{"number": 42, "head": {"sha": HEAD_SHA}}],
            },
            "repos/fixture/repo/pulls/42": {
                "number": 42, "base": {"sha": BASE_SHA},
                "head": {"sha": HEAD_SHA, "ref": "release/pin-v0.3.0"},
                "body": pr_body, "draft": False, "labels": [],
            },
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={HEAD_SHA}&per_page=50&event=pull_request": {
                "workflow_runs": [{
                    "id": 100, "run_attempt": 1, "event": "pull_request",
                    "head_sha": HEAD_SHA, "status": "in_progress", "conclusion": None,
                }],
            },
            "repos/fixture/repo/actions/runs/100/attempts/1/jobs?per_page=100": {
                "jobs": [{"name": "validation / lint", "status": "in_progress", "conclusion": None}],
            },
            "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin_receipt,
            (201, "pr-report-receipt-42-201-1"): rep_receipt,
        }

        with tempfile.TemporaryDirectory() as tmp:
            # First, Pin Gate + PR report turn ci / gate-verdict green at gen=1.
            pr_ev = Path(tmp) / "pr.json"
            pr_ev.write_text(json.dumps({"pull_request": {"number": 42}}))
            snap1 = pgv.collect_live_snapshot(
                "fixture/repo", pr_ev, event_name="pull_request_target",
                fast_path_enabled=True, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v1, st1 = pgv.evaluate_gate_verdict(snap1)
            self.assertEqual(v1["status"], "completed")
            self.assertEqual(v1["conclusion"], "success")
            self.assertEqual(st1["generation"], 1)

            # Now CI fires queued/in_progress workflow_job webhooks while AF_ENABLE_PIN_FAST_PATH=true:
            # ci / gate-verdict MUST stay completed/success and NOT advance generation!
            for job_status in ("queued", "in_progress"):
                ci_job_ev = Path(tmp) / f"ci-{job_status}.json"
                ci_job_ev.write_text(json.dumps({
                    "workflow_job": {
                        "run_id": 100, "run_attempt": 1, "status": job_status,
                        "workflow_name": "CI", "head_sha": HEAD_SHA,
                    }
                }))
                snap_ci_job = pgv.collect_live_snapshot(
                    "fixture/repo", ci_job_ev, event_name="workflow_job",
                    fast_path_enabled=True, mode="enforcing",
                    api_caller=lambda ep, **kw: api_responses[ep],
                    artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
                )
                v_after, st_after = pgv.evaluate_gate_verdict(
                    snap_ci_job, previous_state=st1, trigger_job_status=job_status,
                )
                self.assertEqual(v_after["status"], "completed")
                self.assertEqual(v_after["conclusion"], "success")
                self.assertEqual(st_after["generation"], 1)
                self.assertFalse(v_after["invalidated_prior_success"])

            # Under rollback (AF_ENABLE_PIN_FAST_PATH=false), the same CI workflow_job MUST invalidate to in_progress!
            snap_rb = pgv.collect_live_snapshot(
                "fixture/repo", ci_job_ev, event_name="workflow_job",
                fast_path_enabled=False, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_rb, st_rb = pgv.evaluate_gate_verdict(snap_rb, previous_state=st1, trigger_job_status="in_progress")
            self.assertEqual(v_rb["status"], "in_progress")
            self.assertIsNone(v_rb["conclusion"])
            self.assertEqual(st_rb["generation"], 2)

            # A queued Pin Gate rerun job (required workflow!) MUST still invalidate even with fast_path_enabled=True!
            api_responses["repos/fixture/repo/actions/runs/301"] = {
                "id": 301, "run_attempt": 2, "event": "pull_request_target",
                "path": ".github/workflows/pin-gate.yml",
                "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
            }
            pg_job_ev = Path(tmp) / "pg-rerun.json"
            pg_job_ev.write_text(json.dumps({
                "workflow_job": {
                    "run_id": 301, "run_attempt": 2, "status": "queued",
                    "workflow_name": "Pin Gate", "head_sha": BASE_SHA,
                }
            }))
            snap_pg_job = pgv.collect_live_snapshot(
                "fixture/repo", pg_job_ev, event_name="workflow_job",
                fast_path_enabled=True, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_pg, st_pg = pgv.evaluate_gate_verdict(snap_pg_job, previous_state=st1, trigger_job_status="queued")
            self.assertEqual(v_pg["status"], "in_progress")
            self.assertIsNone(v_pg["conclusion"])
            self.assertEqual(st_pg["generation"], 2)
            self.assertTrue(v_pg["invalidated_prior_success"])

            # A stale workflow_job from a superseded CI run (run 99 < latest run 100) MUST NOT invalidate!
            snap_stale_ci = make_pr_snapshot(
                ci_run=make_ci_run(run_id=100, run_attempt=1, status="completed", conclusion="success"),
                trigger_job={
                    "workflow_path": ".github/workflows/ci.yml",
                    "workflow_name": "CI",
                    "run_id": 99,
                    "run_attempt": 1,
                    "status": "in_progress",
                    "event": "pull_request",
                    "head_sha": HEAD_SHA,
                },
            )
            v_full, st_full = pgv.evaluate_gate_verdict(make_pr_snapshot())
            v_stale_job, st_stale_job = pgv.evaluate_gate_verdict(
                snap_stale_ci, previous_state=st_full, trigger_job_status="in_progress",
            )
            self.assertEqual(v_stale_job["status"], "completed")
            self.assertEqual(v_stale_job["conclusion"], "success")
            self.assertEqual(st_stale_job["generation"], st_full["generation"])


if __name__ == "__main__":
    unittest.main()
