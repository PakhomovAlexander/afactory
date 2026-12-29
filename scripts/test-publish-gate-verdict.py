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
        self.assertNotIn("workflow_job:", gv)
        self.assertNotIn("github.event.workflow_job", gv)
        self.assertIn("pull_request_target:", gv)
        self.assertIn("merge_group:", gv)
        self.assertIn("cancel-in-progress: false", gv)
        self.assertIn("AF_ENABLE_CANONICAL_VERDICT", gv)
        self.assertIn("AF_ENABLE_PIN_FAST_PATH", gv)
        self.assertIn("scripts/publish-gate-verdict.py", gv)
        self.assertIn("resolve-sha", gv)
        self.assertIn("needs.resolve-candidate.outputs.candidate_sha", gv)
        self.assertIn("EXPECTED_HEAD_SHA: ${{ needs.resolve-candidate.outputs.candidate_sha }}", gv)
        self.assertIn('--expected-head-sha "$EXPECTED_HEAD_SHA"', gv)
        self.assertNotIn("workflow_run.display_title", gv)

        pr_rep = (ROOT / ".github/workflows/pr-report.yml").read_text()
        self.assertIn("run-name:", pr_rep)
        self.assertIn("report-receipt:", pr_rep)
        report_receipt_section = pr_rep.split("  report-receipt:\n", 1)[1]
        self.assertIn("ref: ${{ github.sha }}", report_receipt_section)
        self.assertIn("BASE_SHA: ${{ github.sha }}", report_receipt_section)
        self.assertNotIn("github.event.pull_request.base.sha", report_receipt_section)
        self.assertIn("afl_signed_sha256", pr_rep)
        self.assertNotIn("live['base']['sha'] != ev_pr['base']['sha']", pr_rep)
        self.assertIn("scripts/publish-gate-verdict.py pr-report-receipt", pr_rep)
        self.assertIn("pr-report-receipt-${{ github.event.pull_request.number }}-", pr_rep)

        pg = (ROOT / ".github/workflows/pin-gate.yml").read_text()
        self.assertIn("run-name:", pg)
        self.assertIn("pin-gate-receipt-", pg)
        self.assertIn("github.event.merge_group.base_sha || github.sha", pg)
        self.assertNotIn("github.event.pull_request.base.sha", pg)
        self.assertIn('--base "$BASE_SHA"', pg)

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

    def test_base_sha_advancement_does_not_strand_open_pr_or_deadlock_merge_group(self):
        new_base = "5" * 40
        pr_body = "## What\nChange.\n\n## Why\nReason.\n"
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1)
        rep42 = make_pr_report(
            pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=1
        )["receipt"]

        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42,
                "state": "open",
                "base": {"sha": new_base, "ref": "main"},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"},
                "body": pr_body,
                "draft": False,
                "labels": [],
            },
            f"repos/fixture/repo/compare/{BASE_SHA}...{new_base}": {
                "status": "ahead",
                "files": [{"filename": "README.md"}],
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
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (201, "pr-report-receipt-42-201-1"): rep42,
        }

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "pr.json"
            ev_path.write_text(json.dumps({"pull_request": {"number": 42}}))
            # 1. Open PR passes when main advances from BASE_SHA -> new_base (no stranding!).
            snap = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["status"], "completed")
            self.assertEqual(verdict["conclusion"], "success")

            # 2. Diverged/retargeted base MUST fail closed!
            api_responses[f"repos/fixture/repo/compare/{BASE_SHA}...{new_base}"] = {"status": "diverged"}
            snap_div = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_div, _ = pgv.evaluate_gate_verdict(snap_div)
            self.assertEqual(v_div["conclusion"], "failure")

            # 3. Changed-pin PR where base advancement modified .af/af.lock MUST fail closed until Pin Gate reruns!
            api_responses[f"repos/fixture/repo/compare/{BASE_SHA}...{new_base}"] = {
                "status": "ahead",
                "files": [{"filename": ".af/af.lock"}],
            }
            artifacts[(301, "pin-gate-receipt-pr-42-301-1")] = make_pin_receipt(
                classification="pin_only", pin_changed=True, is_pin_only=True,
                skip_extra_build=True, published_reconciled=True,
                base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1,
            )
            snap_pin_stale = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", fast_path_enabled=True,
                mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_pin_stale, _ = pgv.evaluate_gate_verdict(snap_pin_stale)
            self.assertEqual(v_pin_stale["conclusion"], "failure")
            self.assertTrue(any("pin or policy files" in r for r in v_pin_stale["reasons"]))

            # 4. Changed-pin PR where base advancement touched only unrelated README.md still passes!
            api_responses[f"repos/fixture/repo/compare/{BASE_SHA}...{new_base}"] = {
                "status": "ahead",
                "files": [{"filename": "README.md"}],
            }
            snap_pin_ok = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target", fast_path_enabled=True,
                mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_pin_ok, _ = pgv.evaluate_gate_verdict(snap_pin_ok)
            self.assertEqual(v_pin_ok["conclusion"], "success")

    def test_merge_group_provenance_filters_closed_stacked_accepts_merged_and_supports_squash_and_batch(self):
        mg_base = "5" * 40
        g1_sha = "6" * 40
        g2_sha = MG_SHA
        pr1_body = "## What\nPR 42.\n\n## Why\nReason 42.\n"
        pr2_body = "## What\nPR 43.\n\n## Why\nReason 43.\n"
        rep42 = make_pr_report(
            pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr1_body, run_id=201, run_attempt=1
        )["receipt"]
        rep43 = make_pr_report(
            pr_number=43, base_sha=BASE_SHA, head_sha=PR2_HEAD_SHA, body=pr2_body, run_id=202, run_attempt=1
        )["receipt"]
        pin_mg = make_pin_receipt(base_sha=mg_base, head_sha=g2_sha, run_id=401, run_attempt=1)
        pin_mg["event_name"] = "merge_group"
        pin_mg["pr_number"] = None

        stacked_head = "b" * 40
        api_responses = {
            f"repos/fixture/repo/compare/{mg_base}...{g2_sha}": {
                "total_commits": 4,
                "commits": [
                    {"sha": HEAD_SHA, "parents": [{"sha": BASE_SHA}]},
                    {"sha": g1_sha, "parents": [{"sha": mg_base}, {"sha": HEAD_SHA}]},
                    {"sha": PR2_HEAD_SHA, "parents": [{"sha": BASE_SHA}]},
                    {"sha": g2_sha, "parents": [{"sha": g1_sha}, {"sha": PR2_HEAD_SHA}]},
                ],
            },
            # Commit HEAD_SHA belongs to MERGED PR #42, plus closed-unmerged PR #999,
            # stacked open PR #44 (head not in compare), and other-branch PR #45!
            f"repos/fixture/repo/commits/{HEAD_SHA}/pulls": [
                {
                    "number": 999, "state": "closed", "merged_at": None,
                    "base": {"ref": "main"}, "head": {"sha": HEAD_SHA},
                },
                {
                    "number": 44, "state": "open", "merged_at": None,
                    "base": {"ref": "main"}, "head": {"sha": stacked_head},
                },
                {
                    "number": 45, "state": "open", "merged_at": None,
                    "base": {"ref": "release/other"}, "head": {"sha": HEAD_SHA},
                },
                {
                    "number": 42, "state": "closed", "merged_at": "2026-12-26T17:00:00Z",
                    "base": {"ref": "main"}, "head": {"sha": HEAD_SHA},
                },
            ],
            f"repos/fixture/repo/commits/{g1_sha}/pulls": [],
            f"repos/fixture/repo/commits/{PR2_HEAD_SHA}/pulls": [
                {
                    "number": 43, "state": "open", "merged_at": None,
                    "base": {"ref": "main"}, "head": {"sha": PR2_HEAD_SHA},
                },
            ],
            f"repos/fixture/repo/commits/{g2_sha}/pulls": [],
            "repos/fixture/repo/pulls/42": {
                "number": 42, "state": "closed", "merged": True, "merged_at": "2026-12-26T17:00:00Z",
                "base": {"sha": mg_base, "ref": "main"}, "head": {"sha": HEAD_SHA, "ref": "feat/42"},
                "body": pr1_body,
            },
            "repos/fixture/repo/pulls/43": {
                "number": 43, "state": "open", "merged": False, "merged_at": None,
                "base": {"sha": mg_base, "ref": "main"}, "head": {"sha": PR2_HEAD_SHA, "ref": "feat/43"},
                "body": pr2_body,
            },
            f"repos/fixture/repo/compare/{BASE_SHA}...{mg_base}": {"status": "ahead", "files": []},
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={g2_sha}&per_page=50&event=merge_group": {
                "workflow_runs": [{
                    "id": 500, "run_attempt": 1, "event": "merge_group",
                    "head_sha": g2_sha, "status": "completed", "conclusion": "success",
                }],
            },
            "repos/fixture/repo/actions/runs/500/attempts/1/jobs?per_page=100": {
                "jobs": [
                    {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                    {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
                ],
            },
            f"repos/fixture/repo/actions/workflows/pin-gate.yml/runs?head_sha={g2_sha}&per_page=50&event=merge_group": {
                "workflow_runs": [{
                    "id": 401, "run_attempt": 1, "event": "merge_group",
                    "head_sha": g2_sha, "status": "completed", "conclusion": "success",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [
                    {
                        "id": 202, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:43:{PR2_HEAD_SHA}",
                    },
                    {
                        "id": 201, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    },
                ],
            },
        }
        artifacts = {
            (401, "pin-gate-receipt-mg-401-1"): pin_mg,
            (201, "pr-report-receipt-42-201-1"): rep42,
            (202, "pr-report-receipt-43-202-1"): rep43,
        }

        with tempfile.TemporaryDirectory() as tmp:
            mg_ev = Path(tmp) / "mg.json"
            mg_ev.write_text(json.dumps({
                "merge_group": {
                    "base_sha": mg_base,
                    "base_ref": "refs/heads/main",
                    "head_sha": g2_sha,
                    "head_ref": f"refs/heads/gh-readonly-queue/main/pr-43-{mg_base}",
                }
            }))
            snap = pgv.collect_live_snapshot(
                "fixture/repo", mg_ev, event_name="merge_group", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            self.assertEqual([p["number"] for p in snap["merge_group"]["included_prs"]], [42, 43])
            self.assertEqual(snap["merge_group"]["included_prs"][0]["state"], "MERGED")
            self.assertEqual(snap["merge_group"]["unmapped_commits"], [])
            verdict, mg_state = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["conclusion"], "success")
            self.assertEqual(mg_state["base_sha"], mg_base)

            # 2. Unattributed merge commit (second parent not covered by any PR) MUST fail closed!
            rogue_sha = "c" * 40
            rogue_merge = "d" * 40
            api_rogue = dict(api_responses)
            api_rogue[f"repos/fixture/repo/compare/{mg_base}...{g2_sha}"] = {
                "total_commits": 5,
                "commits": [
                    *api_responses[f"repos/fixture/repo/compare/{mg_base}...{g2_sha}"]["commits"],
                    {"sha": rogue_merge, "parents": [{"sha": g2_sha}, {"sha": rogue_sha}]},
                ],
            }
            api_rogue[f"repos/fixture/repo/commits/{rogue_merge}/pulls"] = []
            snap_rogue = pgv.collect_live_snapshot(
                "fixture/repo", mg_ev, event_name="merge_group", mode="enforcing",
                api_caller=lambda ep, **kw: api_rogue[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            self.assertIn(rogue_merge, snap_rogue["merge_group"]["unmapped_commits"])
            v_rogue, _ = pgv.evaluate_gate_verdict(snap_rogue)
            self.assertEqual(v_rogue["conclusion"], "failure")

            # 3. Squash-and-merge merge_group resolves via GraphQL mergeQueue when REST pulls are empty!
            sq1 = "e" * 40
            sq2 = g2_sha
            api_squash = dict(api_responses)
            api_squash[f"repos/fixture/repo/compare/{mg_base}...{sq2}"] = {
                "total_commits": 2,
                "commits": [
                    {"sha": sq1, "parents": [{"sha": mg_base}]},
                    {"sha": sq2, "parents": [{"sha": sq1}]},
                ],
            }
            api_squash[f"repos/fixture/repo/commits/{sq1}/pulls"] = []
            api_squash[f"repos/fixture/repo/commits/{sq2}/pulls"] = []

            def squash_api(ep, *, method="GET", body=None):
                if ep == "graphql" and method == "POST":
                    return {
                        "data": {
                            "repository": {
                                "mergeQueue": {
                                    "entries": {
                                        "nodes": [
                                            {
                                                "position": 1,
                                                "headCommit": {"oid": sq1},
                                                "baseCommit": {"oid": mg_base},
                                                "pullRequest": {
                                                    "number": 42, "state": "OPEN", "mergedAt": None,
                                                    "headRefOid": HEAD_SHA, "baseRefName": "main",
                                                },
                                            },
                                            {
                                                "position": 2,
                                                "headCommit": {"oid": sq2},
                                                "baseCommit": {"oid": mg_base},
                                                "pullRequest": {
                                                    "number": 43, "state": "OPEN", "mergedAt": None,
                                                    "headRefOid": PR2_HEAD_SHA, "baseRefName": "main",
                                                },
                                            },
                                        ]
                                    }
                                }
                            }
                        }
                    }
                return api_squash[ep]

            snap_sq = pgv.collect_live_snapshot(
                "fixture/repo", mg_ev, event_name="merge_group", mode="enforcing",
                api_caller=squash_api,
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            self.assertEqual(snap_sq["merge_group"]["provenance_source"], "graphql")
            self.assertEqual([p["number"] for p in snap_sq["merge_group"]["included_prs"]], [42, 43])
            v_sq, _ = pgv.evaluate_gate_verdict(snap_sq)
            self.assertEqual(v_sq["conclusion"], "success")

            # 4. Multi-PR batch workflow_run BEFORE Pin Gate completes recovers persisted base_sha
            #    (never guesses parents[0] which would drop PR #42!), or stays in_progress if unknown.
            wf_mg_ev = Path(tmp) / "wf-mg.json"
            wf_mg_ev.write_text(json.dumps({
                "action": "completed",
                "workflow_run": {
                    "id": 500, "run_attempt": 1, "event": "merge_group",
                    "path": ".github/workflows/ci.yml",
                    "head_sha": g2_sha, "head_branch": "custom-queue-branch",
                    "status": "completed", "conclusion": "success",
                }
            }))
            api_pending = dict(api_responses)
            api_pending[f"repos/fixture/repo/actions/workflows/pin-gate.yml/runs?head_sha={g2_sha}&per_page=50&event=merge_group"] = {
                "workflow_runs": [{
                    "id": 401, "run_attempt": 1, "event": "merge_group",
                    "head_sha": g2_sha, "status": "in_progress", "conclusion": None,
                }],
            }
            encoded_name = pgv.CHECK_RUN_NAME.replace(" ", "%20").replace("/", "%2F")
            api_pending[f"repos/fixture/repo/commits/{g2_sha}/check-runs?check_name={encoded_name}&per_page=100&page=1"] = {
                "total_count": 0, "check_runs": [],
            }
            snap_pend = pgv.collect_live_snapshot(
                "fixture/repo", wf_mg_ev, event_name="workflow_run", mode="enforcing",
                api_caller=lambda ep, **kw: api_pending[ep],
                artifact_loader=lambda r, rid, name, fn: None,
            )
            self.assertTrue(snap_pend["merge_group"]["base_sha_pending"])
            v_pend, _ = pgv.evaluate_gate_verdict(snap_pend)
            self.assertEqual(v_pend["status"], "in_progress")
            self.assertIsNone(v_pend["conclusion"])

            # When persisted check-run holds mg_state (with base_sha=mg_base), recovers BOTH PRs [42, 43]!
            api_pending[f"repos/fixture/repo/commits/{g2_sha}/check-runs?check_name={encoded_name}&per_page=100&page=1"] = {
                "total_count": 1,
                "check_runs": [{
                    "id": 901, "name": pgv.CHECK_RUN_NAME, "status": "in_progress",
                    "app": {"slug": "github-actions"},
                    "output": {"text": pgv.encode_generation_state_marker(mg_state)},
                }],
            }
            snap_rec = pgv.collect_live_snapshot(
                "fixture/repo", wf_mg_ev, event_name="workflow_run", mode="enforcing",
                api_caller=lambda ep, **kw: api_pending[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)) if rid != 401 else None,
            )
            self.assertEqual([p["number"] for p in snap_rec["merge_group"]["included_prs"]], [42, 43])

    def test_workflow_run_rerun_invalidation_and_trust_boundary_hardening(self):
        pr_body = "## What\nChange.\n\n## Why\nReason.\n"
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1)
        rep42 = make_pr_report(
            pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=1
        )["receipt"]

        # 1. workflow_run (action=requested, run_attempt=2) invalidates prior success even if
        #    the workflow runs list endpoint lags behind at attempt=1 completed!
        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42, "state": "open", "base": {"sha": BASE_SHA, "ref": "main"},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"}, "body": pr_body, "draft": False, "labels": [],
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
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (201, "pr-report-receipt-42-201-1"): rep42,
        }
        v1, st1 = pgv.evaluate_gate_verdict(make_pr_snapshot())
        self.assertEqual(v1["conclusion"], "success")

        with tempfile.TemporaryDirectory() as tmp:
            rerun_ev = Path(tmp) / "ci-rerun.json"
            rerun_ev.write_text(json.dumps({
                "action": "requested",
                "workflow_run": {
                    "id": 100, "run_attempt": 2, "event": "pull_request",
                    "name": "CI", "path": ".github/workflows/ci.yml",
                    "head_sha": HEAD_SHA, "status": "queued", "conclusion": None,
                    "pull_requests": [{"number": 42, "head": {"sha": HEAD_SHA}}],
                },
            }))
            snap_rr = pgv.collect_live_snapshot(
                "fixture/repo", rerun_ev, event_name="workflow_run", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_rr, st_rr = pgv.evaluate_gate_verdict(snap_rr, previous_state=st1)
            self.assertEqual(v_rr["status"], "in_progress")
            self.assertIsNone(v_rr["conclusion"])
            self.assertTrue(v_rr["invalidated_prior_success"])
            self.assertEqual(st_rr["generation"], 2)

        # 2. Foreign GitHub App check-run cannot poison generation state.
        foreign_runs = [
            {
                "id": 999, "name": pgv.CHECK_RUN_NAME, "status": "completed",
                "app": {"slug": "evil-third-party-app"},
                "output": {"text": pgv.encode_generation_state_marker({
                    "schema": pgv.GENERATION_STATE_SCHEMA, "head_sha": HEAD_SHA,
                    "generation": 999, "last_published_status": "completed",
                    "last_published_conclusion": "success",
                })},
            },
            {
                "id": 100, "name": pgv.CHECK_RUN_NAME, "status": "completed",
                "app": {"slug": "github-actions"},
                "output": {"text": pgv.encode_generation_state_marker({
                    "schema": pgv.GENERATION_STATE_SCHEMA, "head_sha": HEAD_SHA,
                    "generation": 2, "last_published_status": "completed",
                    "last_published_conclusion": "failure",
                })},
            },
        ]
        loaded = pgv.load_check_run_state(
            "fixture/repo", HEAD_SHA,
            api_caller=lambda ep, **kw: {"total_count": 2, "check_runs": foreign_runs},
        )
        self.assertEqual(loaded["generation"], 2)
        self.assertEqual(loaded["last_published_conclusion"], "failure")

        # 3. Pin Gate receipt with empty repository or wrong pr_number fails closed.
        bad_repo = make_pin_receipt()
        bad_repo["repository"] = ""
        v_br, _ = pgv.evaluate_gate_verdict(make_pr_snapshot(
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": bad_repo},
        ))
        self.assertEqual(v_br["conclusion"], "failure")

        bad_pr = make_pin_receipt()
        bad_pr["pr_number"] = 99
        v_bp, _ = pgv.evaluate_gate_verdict(make_pr_snapshot(
            pin_gate={"run_id": 300, "run_attempt": 1, "status": "completed", "conclusion": "success", "receipt": bad_pr},
        ))
        self.assertEqual(v_bp["conclusion"], "failure")

        # 4. CI run with an active in_progress non-required job stays in_progress (not pass).
        snap_active_job = make_pr_snapshot(
            ci_run=make_ci_run(jobs=[
                {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
                {"name": "afl-native-reference / Qualify AFL native targets", "status": "in_progress", "conclusion": None},
            ])
        )
        v_aj, _ = pgv.evaluate_gate_verdict(snap_active_job)
        self.assertEqual(v_aj["status"], "in_progress")
        self.assertIsNone(v_aj["conclusion"])

    def test_pr_report_workflow_receipt_helper_allows_base_advance_and_blocks_afl_toctou(self):
        import hashlib
        import textwrap

        wf_text = (ROOT / ".github/workflows/pr-report.yml").read_text(encoding="utf-8")
        marker = '"$AFL_VERDICT" "$AFL_SIGNED_SHA256" "$BASE_SHA" <<\'PY\'\n'
        self.assertIn(marker, wf_text)
        helper_src = textwrap.dedent(wf_text.split(marker, 1)[1].split("\n          PY\n", 1)[0])

        def run_helper(tmp_dir, ev_payload, live_pr, afl_verdict, afl_signed_sha256, checked_base_sha=BASE_SHA):
            ev_p = Path(tmp_dir) / "event.json"
            live_p = Path(tmp_dir) / "live.json"
            out_ev = Path(tmp_dir) / "live-event.json"
            out_body = Path(tmp_dir) / "live-body.md"
            out_meta = Path(tmp_dir) / "meta.env"
            ev_p.write_text(json.dumps(ev_payload), encoding="utf-8")
            live_p.write_text(json.dumps(live_pr), encoding="utf-8")
            return subprocess.run(
                [
                    sys.executable, "-I", "-c", helper_src,
                    str(ev_p), str(live_p), str(out_ev), str(out_body), str(out_meta),
                    afl_verdict, afl_signed_sha256, checked_base_sha,
                ],
                cwd=ROOT, capture_output=True, text=True,
            ), out_ev, out_body

        new_base = "9" * 40
        github_sha = "8" * 40
        base_ev = {
            "repository": {"full_name": "fixture/repo"},
            "pull_request": {
                "number": 42,
                "user": {"login": "dev"},
                "base": {"sha": BASE_SHA, "ref": "main", "repo": {"full_name": "fixture/repo"}},
                "head": {"sha": HEAD_SHA, "ref": "feat/demo", "repo": {"full_name": "fixture/repo"}},
                "body": "## What\nInitial\n",
            },
        }
        with tempfile.TemporaryDirectory() as tmp:
            # 1. Main advances (live.base.sha != ev.base.sha) and github.sha is ahead of lagging
            #    ev.base.sha -> SUCCEEDS and pins live-event.json base.sha to checked-out github.sha.
            live_advanced = json.loads(json.dumps(base_ev["pull_request"]))
            live_advanced["base"]["sha"] = new_base
            live_advanced["body"] = "## What\r\nRefreshed\r\n"
            res, out_ev, out_body = run_helper(
                tmp, base_ev, live_advanced, "not-required", "", checked_base_sha=github_sha
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            written_ev = json.loads(out_ev.read_text(encoding="utf-8"))
            self.assertEqual(written_ev["pull_request"]["base"]["sha"], github_sha)
            self.assertEqual(out_body.read_bytes(), b"## What\r\nRefreshed\r\n")

            # 2. Retargeted base branch or changed head SHA MUST fail closed.
            live_retargeted = json.loads(json.dumps(live_advanced))
            live_retargeted["base"]["ref"] = "other-branch"
            res_rt, _, _ = run_helper(tmp, base_ev, live_retargeted, "not-required", "")
            self.assertNotEqual(res_rt.returncode, 0)

            # 3. Unverified AFL marker injected after afl-report (not-required) MUST fail closed.
            live_inject = json.loads(json.dumps(live_advanced))
            live_inject["body"] = "<!-- afl-run-report@1 forged -->\n"
            res_inj, _, _ = run_helper(tmp, base_ev, live_inject, "not-required", "")
            self.assertNotEqual(res_inj.returncode, 0)

            # 4. Verified AFL envelope: refreshing only af-pr-lines block passes, tampering envelope fails.
            signed_prefix = "<!-- afl-run-report@1 payload -->\n"
            signed_dig = "sha256:" + hashlib.sha256(signed_prefix.encode("utf-8")).hexdigest()
            live_afl_ok = json.loads(json.dumps(live_advanced))
            live_afl_ok["body"] = signed_prefix + "\n<!-- af-pr-lines:v1 -->\nrefreshed\n<!-- /af-pr-lines -->\n"
            res_afl_ok, _, _ = run_helper(tmp, base_ev, live_afl_ok, "verified", signed_dig)
            self.assertEqual(res_afl_ok.returncode, 0, res_afl_ok.stderr)

            live_afl_tamper = json.loads(json.dumps(live_advanced))
            live_afl_tamper["body"] = "<!-- afl-run-report@1 tampered -->\n"
            res_afl_bad, _, _ = run_helper(tmp, base_ev, live_afl_tamper, "verified", signed_dig)
            self.assertNotEqual(res_afl_bad.returncode, 0)

    def test_delayed_workflow_run_for_completed_same_attempt_does_not_wedge_verdict(self):
        pr_body = "## What\nChange.\n\n## Why\nReason.\n"
        pin42 = make_pin_receipt(base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=301, run_attempt=1)
        rep42 = make_pr_report(
            pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, body=pr_body, run_id=201, run_attempt=1
        )["receipt"]

        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42, "state": "open", "base": {"sha": BASE_SHA, "ref": "main"},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"}, "body": pr_body, "draft": False, "labels": [],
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
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (201, "pr-report-receipt-42-201-1"): rep42,
        }

        # Step 1: `completed` event finishes first and publishes completed/success at gen=1.
        check_runs = []

        def check_run_api(endpoint, *, method="GET", body=None):
            if method == "GET" and "/check-runs?" in endpoint:
                return {"total_count": len(check_runs), "check_runs": list(check_runs)}
            if method == "POST" and endpoint == "repos/fixture/repo/check-runs":
                cr = {"id": 900 + len(check_runs) + 1, "app": {"slug": "github-actions"}, **body}
                check_runs.append(cr)
                return cr
            if method == "PATCH" and endpoint.startswith("repos/fixture/repo/check-runs/"):
                cid = int(endpoint.rsplit("/", 1)[1])
                for cr in check_runs:
                    if cr["id"] == cid:
                        cr.update(body)
                        return cr
                raise AssertionError(f"missing check-run {cid}")
            raise AssertionError(f"unexpected {method} {endpoint}")

        with tempfile.TemporaryDirectory() as tmp:
            completed_ev = Path(tmp) / "pg-completed.json"
            completed_ev.write_text(json.dumps({
                "action": "completed",
                "workflow_run": {
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "name": "Pin Gate", "path": ".github/workflows/pin-gate.yml",
                    "head_sha": BASE_SHA, "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                },
            }))
            snap_done = pgv.collect_live_snapshot(
                "fixture/repo", completed_ev, event_name="workflow_run", mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v1, st1 = pgv.evaluate_gate_verdict(snap_done)
            self.assertEqual(v1["status"], "completed")
            self.assertEqual(v1["conclusion"], "success")
            self.assertEqual(st1["generation"], 1)
            pub1 = pgv.publish_check_run(
                "fixture/repo", v1, gen_state=st1, previous_state=None,
                recheck_live_generation=True, api_caller=check_run_api,
            )
            self.assertTrue(pub1["published"])
            self.assertEqual(len(check_runs), 1)

            # Step 2: Delayed `requested` and `in_progress` workflow_run webhooks for the EXACT SAME
            # completed (run_id, run_attempt) across CI, Pin Gate, and PR report MUST NOT bump
            # generation or POST a superseding in_progress check-run!
            delayed_cases = [
                ("Pin Gate", ".github/workflows/pin-gate.yml", "pull_request_target", 301, BASE_SHA, f"Pin Gate #pr:42:{HEAD_SHA}", None),
                ("PR report", ".github/workflows/pr-report.yml", "pull_request_target", 201, BASE_SHA, f"PR report #pr:42:{HEAD_SHA}", None),
                ("CI", ".github/workflows/ci.yml", "pull_request", 100, HEAD_SHA, "feat: change", [{"number": 42, "head": {"sha": HEAD_SHA}}]),
            ]
            for wf_name, wf_path, wf_ev, rid, sha, title, prs in delayed_cases:
                for action, status in (("requested", "queued"), ("in_progress", "in_progress")):
                    ev_file = Path(tmp) / f"delayed-{rid}-{action}.json"
                    wf_payload = {
                        "id": rid, "run_attempt": 1, "event": wf_ev,
                        "name": wf_name, "path": wf_path,
                        "head_sha": sha, "status": status, "conclusion": None,
                        "display_title": title,
                    }
                    if prs is not None:
                        wf_payload["pull_requests"] = prs
                    ev_file.write_text(json.dumps({"action": action, "workflow_run": wf_payload}))
                    snap_delayed = pgv.collect_live_snapshot(
                        "fixture/repo", ev_file, event_name="workflow_run", mode="enforcing",
                        api_caller=lambda ep, **kw: api_responses[ep],
                        artifact_loader=lambda r, run_id, name, fn: artifacts.get((run_id, name)),
                    )
                    v_del, st_del = pgv.evaluate_gate_verdict(snap_delayed, previous_state=st1)
                    self.assertEqual(v_del["status"], "completed", f"{wf_name}/{action} wedged verdict")
                    self.assertEqual(v_del["conclusion"], "success", f"{wf_name}/{action} altered conclusion")
                    self.assertEqual(st_del["generation"], 1, f"{wf_name}/{action} bumped generation")
                    self.assertFalse(v_del["invalidated_prior_success"])
                    pub_del = pgv.publish_check_run(
                        "fixture/repo", v_del, gen_state=st_del, previous_state=st1,
                        recheck_live_generation=True, api_caller=check_run_api,
                    )
                    self.assertTrue(pub_del["published"])
                    self.assertEqual(pub_del["method"], "PATCH")
                    self.assertEqual(len(check_runs), 1)
                    self.assertEqual(check_runs[0]["status"], "completed")
                    self.assertEqual(check_runs[0]["conclusion"], "success")

            # Step 3: True rerun (run_attempt=2 > live attempt=1) MUST still invalidate across all three workflows!
            for wf_name, wf_path, wf_ev, rid, sha, title, prs in delayed_cases:
                ev_file = Path(tmp) / f"rerun-{rid}.json"
                wf_payload = {
                    "id": rid, "run_attempt": 2, "event": wf_ev,
                    "name": wf_name, "path": wf_path,
                    "head_sha": sha, "status": "queued", "conclusion": None,
                    "display_title": title,
                }
                if prs is not None:
                    wf_payload["pull_requests"] = prs
                ev_file.write_text(json.dumps({"action": "requested", "workflow_run": wf_payload}))
                snap_rerun = pgv.collect_live_snapshot(
                    "fixture/repo", ev_file, event_name="workflow_run", mode="enforcing",
                    api_caller=lambda ep, **kw: api_responses[ep],
                    artifact_loader=lambda r, run_id, name, fn: artifacts.get((run_id, name)),
                )
                v_rr, st_rr = pgv.evaluate_gate_verdict(snap_rerun, previous_state=st1)
                self.assertEqual(v_rr["status"], "in_progress", f"{wf_name} rerun did not invalidate")
                self.assertIsNone(v_rr["conclusion"])
                self.assertEqual(st_rr["generation"], 2)
                self.assertTrue(v_rr["invalidated_prior_success"])

        # Step 4: merge_group delayed workflow_run for completed CI, Pin Gate, and included PR report
        # MUST NOT wedge the completed merge_group verdict.
        mg_head = "8" * 40
        mg_snap = {
            "repository": "fixture/repo",
            "event_kind": "merge_group",
            "base_sha": BASE_SHA,
            "head_sha": mg_head,
            "mode": "enforcing",
            "fast_path_enabled": False,
            "pin_gate": {
                "run_id": 401, "run_attempt": 1, "status": "completed", "conclusion": "success",
                "receipt": {
                    **make_pin_receipt(base_sha=BASE_SHA, head_sha=mg_head, run_id=401, run_attempt=1),
                    "event_name": "merge_group",
                    "pr_number": None,
                },
            },
            "ci_run": make_ci_run(event="merge_group", head_sha=mg_head, run_id=402, run_attempt=1),
            "merge_group": {
                "base_sha": BASE_SHA,
                "base_ref": "main",
                "head_sha": mg_head,
                "head_ref": f"gh-readonly-queue/main/pr-42-{BASE_SHA}",
                "included_prs": [{
                    "number": 42,
                    "base_sha": BASE_SHA,
                    "head_sha": HEAD_SHA,
                    "body_sha256": pgv.body_sha256(pr_body),
                    "state": "OPEN",
                    "pr_report": {
                        "run_id": 201, "run_attempt": 1, "status": "completed", "conclusion": "success",
                        "receipt": rep42,
                    },
                }],
                "unmapped_commits": [],
            },
        }
        v_mg1, st_mg1 = pgv.evaluate_gate_verdict(mg_snap)
        self.assertEqual(v_mg1["conclusion"], "success")
        mg_delayed_triggers = [
            {"workflow_path": ".github/workflows/ci.yml", "workflow_name": "CI", "run_id": 402, "run_attempt": 1, "status": "in_progress", "event": "merge_group", "head_sha": mg_head},
            {"workflow_path": ".github/workflows/pin-gate.yml", "workflow_name": "Pin Gate", "run_id": 401, "run_attempt": 1, "status": "queued", "event": "merge_group", "head_sha": mg_head},
            {"workflow_path": ".github/workflows/pr-report.yml", "workflow_name": "PR report", "run_id": 201, "run_attempt": 1, "status": "in_progress", "event": "pull_request_target", "pr_number": 42, "target_head_sha": HEAD_SHA},
        ]
        for tj in mg_delayed_triggers:
            snap_with_tj = dict(mg_snap, trigger_job=tj)
            v_mg_del, st_mg_del = pgv.evaluate_gate_verdict(snap_with_tj, previous_state=st_mg1)
            self.assertEqual(v_mg_del["status"], "completed")
            self.assertEqual(v_mg_del["conclusion"], "success")
            self.assertEqual(st_mg_del["generation"], st_mg1["generation"])

    def test_latest_pr_target_run_paginates_lazily_and_never_probes_legacy_runs(self):
        rep42 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=950, run_attempt=1)["receipt"]

        def make_legacy_run(rid, *, prs=None):
            run = {
                "id": rid, "run_attempt": 1, "event": "pull_request_target",
                "path": ".github/workflows/pr-report.yml",
                "head_sha": BASE_SHA, "head_branch": "main",
                "status": "completed", "conclusion": "success",
                "display_title": "PR report",
            }
            if prs is not None:
                run["pull_requests"] = prs
            return run

        # 1. Early return on page 1: when page 1 has the matching trusted run, NEVER fetch page 2+
        #    and call artifact_loader ONLY once (for the exact matched run).
        page_calls = []
        artifact_calls = []

        def api_page1_hit(endpoint, **kw):
            page_calls.append(endpoint)
            if endpoint == "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100":
                runs = [
                    {
                        "id": 950, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    },
                    *[make_legacy_run(949 - i) for i in range(99)],
                ]
                return {"total_count": 500, "workflow_runs": runs}
            raise AssertionError(f"should not fetch beyond page 1: {endpoint}")

        def loader_track(repo, rid, name, fn):
            artifact_calls.append((rid, name))
            return rep42 if rid == 950 else None

        hit = pgv._latest_pr_target_run(
            "fixture/repo",
            "pr-report.yml",
            pr_number=42,
            pr_head_sha=HEAD_SHA,
            pr_base_sha=BASE_SHA,
            pr_base_ref="main",
            artifact_prefix="pr-report-receipt-42-",
            artifact_file="pr-report-receipt.json",
            api_caller=api_page1_hit,
            artifact_loader=loader_track,
        )
        self.assertIsNotNone(hit)
        self.assertEqual(hit["run_id"], 950)
        self.assertEqual(hit["receipt"], rep42)
        self.assertEqual(len(page_calls), 1)
        self.assertEqual(artifact_calls, [(950, "pr-report-receipt-42-950-1")])

        # 2. Match on page 2: page 1 has 100 unrelated/pre-step-10 runs, page 2 has the match.
        #    Must fetch only pages 1 and 2 (not page 3+) and invoke artifact_loader ONLY for the match.
        page_calls.clear()
        artifact_calls.clear()
        rep_p2 = make_pr_report(pr_number=42, base_sha=BASE_SHA, head_sha=HEAD_SHA, run_id=820, run_attempt=1)["receipt"]

        def api_page2_hit(endpoint, **kw):
            page_calls.append(endpoint)
            if endpoint.endswith("&per_page=100"):
                return {"total_count": 500, "workflow_runs": [make_legacy_run(1000 - i) for i in range(100)]}
            if endpoint.endswith("&page=2"):
                runs = [
                    make_legacy_run(850),
                    {
                        "id": 820, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": BASE_SHA, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{HEAD_SHA}",
                    },
                    *[make_legacy_run(819 - i) for i in range(98)],
                ]
                return {"total_count": 500, "workflow_runs": runs}
            raise AssertionError(f"should not fetch beyond page 2: {endpoint}")

        hit2 = pgv._latest_pr_target_run(
            "fixture/repo",
            "pr-report.yml",
            pr_number=42,
            pr_head_sha=HEAD_SHA,
            pr_base_sha=BASE_SHA,
            pr_base_ref="main",
            artifact_prefix="pr-report-receipt-42-",
            artifact_file="pr-report-receipt.json",
            api_caller=api_page2_hit,
            artifact_loader=lambda r, rid, name, fn: (artifact_calls.append((rid, name)), rep_p2 if rid == 820 else None)[1],
        )
        self.assertIsNotNone(hit2)
        self.assertEqual(hit2["run_id"], 820)
        self.assertEqual(len(page_calls), 2)
        self.assertEqual(artifact_calls, [(820, "pr-report-receipt-42-820-1")])

        # 3. Rollout / newly opened PR with only historical pre-step-10 runs (including a stale-SHA
        #    legacy run referencing pull_requests=[{"number": 42}]):
        #    MUST make ZERO artifact calls, MUST NOT bind the stale-SHA legacy run, and MUST return None
        #    so gate-verdict stays in_progress instead of falsely failing!
        page_calls.clear()
        artifact_calls.clear()

        def api_only_legacy(endpoint, **kw):
            page_calls.append(endpoint)
            if endpoint.endswith("&per_page=100"):
                runs = [
                    make_legacy_run(700, prs=[{"number": 42}]),
                    *[make_legacy_run(699 - i) for i in range(99)],
                ]
                return {"total_count": 200, "workflow_runs": runs}
            if endpoint.endswith("&page=2"):
                return {"total_count": 200, "workflow_runs": [make_legacy_run(599 - i) for i in range(100)]}
            raise AssertionError(f"should stop at total_count=200: {endpoint}")

        miss = pgv._latest_pr_target_run(
            "fixture/repo",
            "pr-report.yml",
            pr_number=42,
            pr_head_sha=HEAD_SHA,
            pr_base_sha=BASE_SHA,
            pr_base_ref="main",
            artifact_prefix="pr-report-receipt-42-",
            artifact_file="pr-report-receipt.json",
            api_caller=api_only_legacy,
            artifact_loader=lambda r, rid, name, fn: (artifact_calls.append((rid, name)), None)[1],
        )
        self.assertIsNone(miss)
        self.assertEqual(len(page_calls), 2)
        self.assertEqual(artifact_calls, [])

        # Confirm gate-verdict reports in_progress (not failure!) when pr_report is None.
        v_wait, _ = pgv.evaluate_gate_verdict(make_pr_snapshot(pr_report=None))
        self.assertEqual(v_wait["status"], "in_progress")
        self.assertIsNone(v_wait["conclusion"])

        # 4. In-progress trusted run returns immediately without probing /artifacts.
        artifact_calls.clear()
        in_prog = pgv._latest_pr_target_run(
            "fixture/repo",
            "pr-report.yml",
            pr_number=42,
            pr_head_sha=HEAD_SHA,
            pr_base_sha=BASE_SHA,
            pr_base_ref="main",
            artifact_prefix="pr-report-receipt-42-",
            artifact_file="pr-report-receipt.json",
            api_caller=lambda ep, **kw: {
                "total_count": 1,
                "workflow_runs": [{
                    "id": 999, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": BASE_SHA, "head_branch": "main",
                    "status": "in_progress", "conclusion": None,
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
            artifact_loader=lambda r, rid, name, fn: (artifact_calls.append((rid, name)), None)[1],
        )
        self.assertIsNotNone(in_prog)
        self.assertEqual(in_prog["run_id"], 999)
        self.assertEqual(in_prog["status"], "in_progress")
        self.assertIsNone(in_prog["receipt"])
        self.assertEqual(artifact_calls, [])

    def test_pull_request_target_github_sha_ahead_of_lagging_pr_base(self):
        # B1 regression: pull_request_target runs on github.sha (M2) while live_pr.base.sha lags at M1.
        lagging_pr_base = BASE_SHA  # M1
        run_github_sha = "7" * 40   # M2 (> M1 on main)
        pr_body = "## What\nChange.\n\n## Why\nReason.\n"
        pin42 = make_pin_receipt(
            classification="pin_only",
            pin_changed=True,
            is_pin_only=True,
            skip_extra_build=True,
            published_reconciled=True,
            base_sha=run_github_sha,
            head_sha=HEAD_SHA,
            run_id=301,
            run_attempt=1,
        )
        rep42 = make_pr_report(
            pr_number=42,
            base_sha=run_github_sha,
            head_sha=HEAD_SHA,
            body=pr_body,
            run_id=201,
            run_attempt=1,
        )["receipt"]

        api_responses = {
            "repos/fixture/repo/pulls/42": {
                "number": 42,
                "state": "open",
                "base": {"sha": lagging_pr_base, "ref": "main"},
                "head": {"sha": HEAD_SHA, "ref": "feat/42"},
                "body": pr_body,
                "draft": False,
                "labels": [],
            },
            f"repos/fixture/repo/compare/{run_github_sha}...{lagging_pr_base}": {
                "status": "behind",
                "ahead_by": 0,
                "behind_by": 2,
            },
            f"repos/fixture/repo/compare/{run_github_sha}...main": {
                "status": "identical",
                "files": [],
            },
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={HEAD_SHA}&per_page=50&event=pull_request": {
                "workflow_runs": [],
            },
            "repos/fixture/repo/actions/workflows/pin-gate.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 301, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pin-gate.yml",
                    "head_sha": run_github_sha, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"Pin Gate #pr:42:{HEAD_SHA}",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [{
                    "id": 201, "run_attempt": 1, "event": "pull_request_target",
                    "path": ".github/workflows/pr-report.yml",
                    "head_sha": run_github_sha, "head_branch": "main",
                    "status": "completed", "conclusion": "success",
                    "display_title": f"PR report #pr:42:{HEAD_SHA}",
                }],
            },
        }
        artifacts = {
            (301, "pin-gate-receipt-pr-42-301-1"): pin42,
            (201, "pr-report-receipt-42-201-1"): rep42,
        }

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "pr.json"
            ev_path.write_text(json.dumps({"pull_request": {"number": 42}}))

            # 1. M2 == live main while live_pr.base.sha lags at M1 -> PASSES!
            snap = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target",
                fast_path_enabled=True, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["status"], "completed")
            self.assertEqual(verdict["conclusion"], "success")

            # 2. main advances further M2 -> M3 touching only README.md -> still PASSES!
            api_responses[f"repos/fixture/repo/compare/{run_github_sha}...main"] = {
                "status": "ahead",
                "files": [{"filename": "README.md"}],
            }
            snap_m3_ok = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target",
                fast_path_enabled=True, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_m3_ok, _ = pgv.evaluate_gate_verdict(snap_m3_ok)
            self.assertEqual(v_m3_ok["conclusion"], "success")

            # 3. main advances M2 -> M3 touching .af/af.lock -> changed-pin PR FAILS CLOSED!
            api_responses[f"repos/fixture/repo/compare/{run_github_sha}...main"] = {
                "status": "ahead",
                "files": [{"filename": ".af/af.lock"}],
            }
            snap_m3_pin = pgv.collect_live_snapshot(
                "fixture/repo", ev_path, event_name="pull_request_target",
                fast_path_enabled=True, mode="enforcing",
                api_caller=lambda ep, **kw: api_responses[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            v_m3_pin, _ = pgv.evaluate_gate_verdict(snap_m3_pin)
            self.assertEqual(v_m3_pin["conclusion"], "failure")
            self.assertTrue(any("pin or policy files" in r for r in v_m3_pin["reasons"]))

            # 4. Unverified commit not on live main (diverged/behind) MUST fail closed!
            for bad_status in ("diverged", "behind"):
                api_responses[f"repos/fixture/repo/compare/{run_github_sha}...main"] = {"status": bad_status}
                snap_bad = pgv.collect_live_snapshot(
                    "fixture/repo", ev_path, event_name="pull_request_target",
                    fast_path_enabled=True, mode="enforcing",
                    api_caller=lambda ep, **kw: api_responses[ep],
                    artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
                )
                v_bad, _ = pgv.evaluate_gate_verdict(snap_bad)
                self.assertEqual(v_bad["conclusion"], "failure", f"expected failure for ref status={bad_status}")

        # 5. Missing base_ref when compare(run...target) is behind MUST fail closed.
        anc_no_ref = pgv._check_base_ancestry(
            "fixture/repo",
            run_github_sha,
            lagging_pr_base,
            base_ref="",
            api_caller=lambda ep, **kw: {"status": "behind", "ahead_by": 0, "behind_by": 1},
        )
        self.assertFalse(anc_no_ref["valid"])

        # 6. Branch ref containing a slash is URL-encoded when querying compare.
        seen_endpoints = []

        def slash_api(ep, **kw):
            seen_endpoints.append(ep)
            if ep == f"repos/fixture/repo/compare/{run_github_sha}...{lagging_pr_base}":
                return {"status": "behind", "ahead_by": 0, "behind_by": 1}
            if ep == f"repos/fixture/repo/compare/{run_github_sha}...release%2F1.0":
                return {"status": "identical", "files": []}
            raise AssertionError(f"unexpected endpoint: {ep}")

        anc_slash = pgv._check_base_ancestry(
            "fixture/repo",
            run_github_sha,
            lagging_pr_base,
            base_ref="refs/heads/release/1.0",
            api_caller=slash_api,
            check_pin_surface=True,
        )
        self.assertTrue(anc_slash["valid"])
        self.assertFalse(anc_slash["pin_surface_changed"])
        self.assertIn(f"repos/fixture/repo/compare/{run_github_sha}...release%2F1.0", seen_endpoints)

    def test_expected_head_sha_drift_noops_and_duplicate_active_check_runs_reconciled(self):
        # B2 regression part 1: queued gate-verdict-SHA_1 job observes PR moved to SHA_2 -> clean no-op!
        sha1 = HEAD_SHA
        sha2 = PR2_HEAD_SHA
        api_calls = []

        def drift_api(endpoint, *, method="GET", body=None):
            api_calls.append((method, endpoint))
            if endpoint == "repos/fixture/repo/pulls/42":
                return {
                    "number": 42,
                    "base": {"sha": BASE_SHA, "ref": "main"},
                    "head": {"sha": sha2, "ref": "feat/42"},
                    "body": "## What\nPushed SHA_2.\n",
                }
            raise AssertionError(f"drifted job must not query or mutate further endpoints: {method} {endpoint}")

        with tempfile.TemporaryDirectory() as tmp:
            ev_path = Path(tmp) / "pr.json"
            ev_path.write_text(json.dumps({"pull_request": {"number": 42, "head": {"sha": sha1}}}))
            snap = pgv.collect_live_snapshot(
                "fixture/repo",
                ev_path,
                event_name="pull_request_target",
                mode="enforcing",
                expected_head_sha=sha1,
                api_caller=drift_api,
                artifact_loader=lambda *a: (_ for _ in ()).throw(AssertionError("no artifact fetch on drift")),
            )
            self.assertTrue(snap["head_sha_drifted"])
            self.assertEqual(snap["head_sha"], sha2)
            self.assertEqual(snap["expected_head_sha"], sha1)
            self.assertEqual(api_calls, [("GET", "repos/fixture/repo/pulls/42")])

            prev_state = {"schema": pgv.GENERATION_STATE_SCHEMA, "head_sha": sha1, "generation": 1}
            verdict, next_state = pgv.evaluate_gate_verdict(
                snap, previous_state=prev_state, expected_head_sha=sha1
            )
            self.assertTrue(verdict["head_sha_drifted"])
            self.assertFalse(verdict["publish_allowed"])
            self.assertEqual(verdict["status"], "skipped")
            self.assertIsNone(verdict["conclusion"])
            self.assertEqual(next_state, prev_state)

            pub = pgv.publish_check_run(
                "fixture/repo",
                verdict,
                gen_state=next_state,
                previous_state=prev_state,
                recheck_live_generation=True,
                api_caller=drift_api,
            )
            self.assertFalse(pub["published"])
            self.assertEqual(pub["reason"], "head_sha_drifted")
            # Zero check-run API calls made on SHA_2!
            self.assertEqual(len(api_calls), 1)

            # CLI publish with --expected-head-sha mismatch exits 0 and preserves state file.
            snap_file = Path(tmp) / "snap.json"
            state_file = Path(tmp) / "state.json"
            out_file = Path(tmp) / "out.json"
            snap_file.write_text(json.dumps(make_pr_snapshot(head_sha=sha2)))
            state_file.write_text(json.dumps(prev_state))
            cli = subprocess.run(
                [
                    sys.executable, "-I", str(SCRIPTS / "publish-gate-verdict.py"),
                    "publish", "--snapshot", str(snap_file), "--state-file", str(state_file),
                    "--expected-head-sha", sha1, "--output", str(out_file),
                ],
                capture_output=True, text=True, check=True,
            )
            out = json.loads(out_file.read_text())
            self.assertTrue(out["head_sha_drifted"])
            self.assertFalse(out["publish_result"]["published"])
            self.assertEqual(out["publish_result"]["reason"], "head_sha_drifted")
            self.assertEqual(json.loads(state_file.read_text()), prev_state)

        # B2 regression part 2: duplicate active managed check-runs are reconciled so none remain orphaned!
        def run_dup_scenario(verdict_snap, expected_primary_status, expected_primary_conclusion, expected_extra_conclusion):
            v, st = pgv.evaluate_gate_verdict(verdict_snap)
            dup_store = [
                {
                    "id": 501, "name": pgv.CHECK_RUN_NAME, "status": "in_progress",
                    "external_id": "af-gate-verdict:gen:1",
                    "app": {"slug": "github-actions"},
                    "output": {"title": "in_progress", "summary": "dup 1", "text": ""},
                },
                {
                    "id": 502, "name": pgv.CHECK_RUN_NAME, "status": "in_progress",
                    "external_id": "af-gate-verdict:gen:1",
                    "app": {"slug": "github-actions"},
                    "output": {"title": "in_progress", "summary": "dup 2", "text": ""},
                },
                # Unmanaged active check-run (no external_id / state marker) must remain untouched.
                {
                    "id": 503, "name": pgv.CHECK_RUN_NAME, "status": "in_progress",
                    "external_id": "third-party-unrelated",
                    "app": {"slug": "github-actions"},
                    "output": {"title": "other", "summary": "other", "text": ""},
                },
            ]
            patched_ids = []

            def dup_api(endpoint, *, method="GET", body=None):
                if method == "GET" and "/check-runs?" in endpoint:
                    return {"total_count": len(dup_store), "check_runs": list(dup_store)}
                if method == "PATCH" and endpoint.startswith("repos/fixture/repo/check-runs/"):
                    cid = int(endpoint.rsplit("/", 1)[1])
                    patched_ids.append(cid)
                    for cr in dup_store:
                        if cr["id"] == cid:
                            cr.update(body)
                            return cr
                    raise AssertionError(f"unknown check-run {cid}")
                raise AssertionError(f"unexpected {method} {endpoint}")

            res = pgv.publish_check_run("fixture/repo", v, gen_state=st, api_caller=dup_api)
            self.assertTrue(res["published"])
            self.assertEqual(res["method"], "PATCH")
            self.assertEqual(res["check_run_id"], 502)
            self.assertEqual(res["reconciled_check_run_ids"], [501])
            self.assertEqual(patched_ids, [502, 501])
            by_id = {cr["id"]: cr for cr in dup_store}
            self.assertEqual(by_id[502]["status"], expected_primary_status)
            self.assertEqual(by_id[502].get("conclusion"), expected_primary_conclusion)
            self.assertEqual(by_id[501]["status"], "completed")
            self.assertEqual(by_id[501]["conclusion"], expected_extra_conclusion)
            self.assertEqual(by_id[503]["status"], "in_progress")

        run_dup_scenario(make_pr_snapshot(), "completed", "success", "success")
        run_dup_scenario(
            make_pr_snapshot(ci_run=make_ci_run(status="completed", conclusion="failure")),
            "completed", "failure", "failure",
        )
        run_dup_scenario(
            make_pr_snapshot(ci_run=make_ci_run(status="in_progress", conclusion=None)),
            "in_progress", None, "neutral",
        )

    def test_merge_group_ancestor_commit_dfs_covers_unindexed_pr_commits(self):
        # B3 regression: PR #42 has ancestor commits (including a merged sub-branch) NOT returned by
        # /commits/{sha}/pulls, while its head commit IS in direct_commits. Ancestor DFS MUST walk
        # parents before marking direct_commits covered so REST provenance succeeds with 0 unmapped.
        mg_base = "5" * 40
        pr1_c1 = "a" * 40
        pr1_sub = "b" * 40
        pr1_merge = "c" * 40
        pr1_head = HEAD_SHA
        g1_sha = "6" * 40
        pr2_c1 = "d" * 40
        pr2_head = PR2_HEAD_SHA
        g2_sha = MG_SHA
        pr1_body = "## What\nPR 42 multi-commit.\n\n## Why\nReason 42.\n"
        pr2_body = "## What\nPR 43 multi-commit.\n\n## Why\nReason 43.\n"
        rep42 = make_pr_report(
            pr_number=42, base_sha=mg_base, head_sha=pr1_head, body=pr1_body, run_id=201, run_attempt=1
        )["receipt"]
        rep43 = make_pr_report(
            pr_number=43, base_sha=mg_base, head_sha=pr2_head, body=pr2_body, run_id=202, run_attempt=1
        )["receipt"]
        pin_mg = make_pin_receipt(base_sha=mg_base, head_sha=g2_sha, run_id=401, run_attempt=1)
        pin_mg["event_name"] = "merge_group"
        pin_mg["pr_number"] = None

        compare_commits = [
            {"sha": pr1_c1, "parents": [{"sha": BASE_SHA}]},
            {"sha": pr1_sub, "parents": [{"sha": BASE_SHA}]},
            {"sha": pr1_merge, "parents": [{"sha": pr1_c1}, {"sha": pr1_sub}]},
            {"sha": pr1_head, "parents": [{"sha": pr1_merge}]},
            {"sha": g1_sha, "parents": [{"sha": mg_base}, {"sha": pr1_head}]},
            {"sha": pr2_c1, "parents": [{"sha": BASE_SHA}]},
            {"sha": pr2_head, "parents": [{"sha": pr2_c1}]},
            {"sha": g2_sha, "parents": [{"sha": g1_sha}, {"sha": pr2_head}]},
        ]
        api_responses = {
            f"repos/fixture/repo/compare/{mg_base}...{g2_sha}": {
                "total_commits": len(compare_commits),
                "commits": compare_commits,
            },
            # Only head commits are indexed by /commits/{sha}/pulls; all ancestor commits return []!
            f"repos/fixture/repo/commits/{pr1_c1}/pulls": [],
            f"repos/fixture/repo/commits/{pr1_sub}/pulls": [],
            f"repos/fixture/repo/commits/{pr1_merge}/pulls": [],
            f"repos/fixture/repo/commits/{pr1_head}/pulls": [{
                "number": 42, "state": "open", "merged_at": None,
                "base": {"ref": "main"}, "head": {"sha": pr1_head},
            }],
            f"repos/fixture/repo/commits/{g1_sha}/pulls": [],
            f"repos/fixture/repo/commits/{pr2_c1}/pulls": [],
            f"repos/fixture/repo/commits/{pr2_head}/pulls": [{
                "number": 43, "state": "open", "merged_at": None,
                "base": {"ref": "main"}, "head": {"sha": pr2_head},
            }],
            f"repos/fixture/repo/commits/{g2_sha}/pulls": [],
            "repos/fixture/repo/pulls/42": {
                "number": 42, "state": "open", "merged": False, "merged_at": None,
                "base": {"sha": mg_base, "ref": "main"}, "head": {"sha": pr1_head, "ref": "feat/42"},
                "body": pr1_body,
            },
            "repos/fixture/repo/pulls/43": {
                "number": 43, "state": "open", "merged": False, "merged_at": None,
                "base": {"sha": mg_base, "ref": "main"}, "head": {"sha": pr2_head, "ref": "feat/43"},
                "body": pr2_body,
            },
            f"repos/fixture/repo/actions/workflows/ci.yml/runs?head_sha={g2_sha}&per_page=50&event=merge_group": {
                "workflow_runs": [{
                    "id": 500, "run_attempt": 1, "event": "merge_group",
                    "head_sha": g2_sha, "status": "completed", "conclusion": "success",
                }],
            },
            "repos/fixture/repo/actions/runs/500/attempts/1/jobs?per_page=100": {
                "jobs": [
                    {"name": "validation / lint", "status": "completed", "conclusion": "success"},
                    {"name": "validation / check (ubuntu-latest)", "status": "completed", "conclusion": "success"},
                ],
            },
            f"repos/fixture/repo/actions/workflows/pin-gate.yml/runs?head_sha={g2_sha}&per_page=50&event=merge_group": {
                "workflow_runs": [{
                    "id": 401, "run_attempt": 1, "event": "merge_group",
                    "head_sha": g2_sha, "status": "completed", "conclusion": "success",
                }],
            },
            "repos/fixture/repo/actions/workflows/pr-report.yml/runs?event=pull_request_target&per_page=100": {
                "workflow_runs": [
                    {
                        "id": 202, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": mg_base, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:43:{pr2_head}",
                    },
                    {
                        "id": 201, "run_attempt": 1, "event": "pull_request_target",
                        "path": ".github/workflows/pr-report.yml",
                        "head_sha": mg_base, "head_branch": "main",
                        "status": "completed", "conclusion": "success",
                        "display_title": f"PR report #pr:42:{pr1_head}",
                    },
                ],
            },
        }
        artifacts = {
            (401, "pin-gate-receipt-mg-401-1"): pin_mg,
            (201, "pr-report-receipt-42-201-1"): rep42,
            (202, "pr-report-receipt-43-202-1"): rep43,
        }

        def no_graphql_api(ep, *, method="GET", body=None):
            if ep == "graphql":
                raise AssertionError("REST ancestor DFS should cover all PR commits without GraphQL fallback")
            return api_responses[ep]

        with tempfile.TemporaryDirectory() as tmp:
            mg_ev = Path(tmp) / "mg.json"
            mg_ev.write_text(json.dumps({
                "merge_group": {
                    "base_sha": mg_base,
                    "base_ref": "refs/heads/main",
                    "head_sha": g2_sha,
                    "head_ref": f"refs/heads/gh-readonly-queue/main/pr-43-{mg_base}",
                }
            }))
            snap = pgv.collect_live_snapshot(
                "fixture/repo", mg_ev, event_name="merge_group", mode="enforcing",
                api_caller=no_graphql_api,
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            self.assertEqual(snap["merge_group"]["provenance_source"], "rest")
            self.assertEqual(snap["merge_group"]["unmapped_commits"], [])
            self.assertEqual([p["number"] for p in snap["merge_group"]["included_prs"]], [42, 43])
            verdict, _ = pgv.evaluate_gate_verdict(snap)
            self.assertEqual(verdict["status"], "completed")
            self.assertEqual(verdict["conclusion"], "success")

            # Negative: an unattributed rogue commit NOT reachable from any qualified PR MUST still fail closed!
            rogue_commit = "e" * 40
            rogue_merge = "f" * 40
            api_rogue = dict(api_responses)
            api_rogue[f"repos/fixture/repo/compare/{mg_base}...{g2_sha}"] = {
                "total_commits": len(compare_commits) + 2,
                "commits": [
                    *compare_commits,
                    {"sha": rogue_commit, "parents": [{"sha": BASE_SHA}]},
                    {"sha": rogue_merge, "parents": [{"sha": g2_sha}, {"sha": rogue_commit}]},
                ],
            }
            api_rogue[f"repos/fixture/repo/commits/{rogue_commit}/pulls"] = []
            api_rogue[f"repos/fixture/repo/commits/{rogue_merge}/pulls"] = []
            snap_rogue = pgv.collect_live_snapshot(
                "fixture/repo", mg_ev, event_name="merge_group", mode="enforcing",
                api_caller=lambda ep, **kw: None if ep == "graphql" else api_rogue[ep],
                artifact_loader=lambda r, rid, name, fn: artifacts.get((rid, name)),
            )
            self.assertEqual(snap_rogue["merge_group"]["unmapped_commits"], [rogue_commit, rogue_merge])
            v_rogue, _ = pgv.evaluate_gate_verdict(snap_rogue)
            self.assertEqual(v_rogue["conclusion"], "failure")


if __name__ == "__main__":
    unittest.main()
