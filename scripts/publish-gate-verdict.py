#!/usr/bin/env python3
"""Authoritative `ci / gate-verdict` evaluator and GitHub Check-Run publisher (B4 + B7).

Combines trusted Pin Gate classification/published-asset verification, `CI` (`validate.yml`),
and `PR report` (`pr-report.yml`) into one canonical `ci / gate-verdict` check-run for BOTH
`pull_request` and `merge_group` events, guarded by a single monotonic candidate generation.

Subcommands:
    evaluate            Evaluate a JSON snapshot (offline or live) into `af.gate-verdict/1`.
    publish             Evaluate, enforce generation fencing, and publish `ci / gate-verdict`.
    pr-report-receipt   Emit a validated `af.pr-report-receipt/1` bound to exact PR metadata.

Feature / Rollback switches:
    AF_ENABLE_CANONICAL_VERDICT   `false` (rollback/disabled), `shadow` (default), or `true` (enforcing)
    AF_ENABLE_PIN_FAST_PATH       `true` allows skipping extra workspace build ONLY for proven
                                  `pin_only` diffs after unconditional published-asset verification;
                                  `false` (rollback) requires full CI while still enforcing
                                  unconditional published-asset verification on every changed Pin.
"""
import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import zipfile

sys.dont_write_bytecode = True

CHECK_RUN_NAME = "ci / gate-verdict"
VERDICT_SCHEMA = "af.gate-verdict/1"
PR_REPORT_RECEIPT_SCHEMA = "af.pr-report-receipt/1"
PIN_GATE_RECEIPT_SCHEMA = "af.pin-gate-receipt/1"
GENERATION_STATE_SCHEMA = "af.gate-verdict-generation/1"

SHA_RE = re.compile(r"^[0-9a-f]{40}(?:[0-9a-f]{24})?$")
SHA256_DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
REPO_RE = re.compile(r"^[A-Za-z0-9-]+/[A-Za-z0-9_.-]+$")

FAILURE_CONCLUSIONS = frozenset({
    "failure",
    "timed_out",
    "action_required",
    "startup_failure",
    "stale",
})
IN_PROGRESS_STATUSES = frozenset({
    "queued",
    "in_progress",
    "requested",
    "waiting",
    "pending",
})
VALID_AFL_VERDICTS = frozenset({"verified", "not-required"})
REQUIRED_CI_JOB_SETS = (
    # Legacy / shadow validation job names (reusable validate.yml called as `validation`)
    frozenset({"validation / lint", "validation / check (ubuntu-latest)"}),
    # Direct validate.yml job names
    frozenset({"lint", "check (ubuntu-latest)"}),
)


def parse_verdict_mode(raw=None):
    val = os.environ.get("AF_ENABLE_CANONICAL_VERDICT", "shadow") if raw is None else raw
    lowered = str(val).strip().lower()
    if lowered in ("", "shadow"):
        return "shadow"
    if lowered in ("1", "true", "yes", "on", "enforcing"):
        return "enforcing"
    if lowered in ("0", "false", "no", "off", "disabled"):
        return "disabled"
    raise ValueError(f"invalid AF_ENABLE_CANONICAL_VERDICT value: {val!r}")


def parse_bool(raw, default=False):
    if raw is None or raw == "":
        return default
    if isinstance(raw, bool):
        return raw
    lowered = str(raw).strip().lower()
    if lowered in ("1", "true", "yes", "on"):
        return True
    if lowered in ("0", "false", "no", "off"):
        return False
    raise ValueError(f"invalid boolean value: {raw!r}")


def body_sha256(text):
    normalized = "" if text is None else str(text)
    return "sha256:" + hashlib.sha256(normalized.encode("utf-8")).hexdigest()


def build_pr_report_receipt(
    *,
    repository,
    pr_number,
    base_sha,
    head_sha,
    body_digest,
    exempt,
    afl_verdict,
    run_id,
    run_attempt,
    native_verdict="pass",
):
    if not isinstance(repository, str) or not REPO_RE.fullmatch(repository):
        raise ValueError("invalid repository in PR report receipt")
    if type(pr_number) is not int or pr_number < 1:
        raise ValueError("invalid pr_number in PR report receipt")
    if not isinstance(base_sha, str) or not SHA_RE.fullmatch(base_sha):
        raise ValueError("invalid base_sha in PR report receipt")
    if not isinstance(head_sha, str) or not SHA_RE.fullmatch(head_sha):
        raise ValueError("invalid head_sha in PR report receipt")
    if not isinstance(body_digest, str) or not SHA256_DIGEST_RE.fullmatch(body_digest):
        raise ValueError("invalid body_sha256 in PR report receipt")
    if not isinstance(exempt, bool):
        raise ValueError("invalid exempt flag in PR report receipt")
    if afl_verdict not in VALID_AFL_VERDICTS:
        raise ValueError(f"invalid afl_verdict in PR report receipt: {afl_verdict!r}")
    if type(run_id) is not int or run_id < 1:
        raise ValueError("invalid run_id in PR report receipt")
    if type(run_attempt) is not int or run_attempt < 1:
        raise ValueError("invalid run_attempt in PR report receipt")
    if native_verdict not in ("pass", "fail"):
        raise ValueError(f"invalid native_verdict in PR report receipt: {native_verdict!r}")
    return {
        "schema": PR_REPORT_RECEIPT_SCHEMA,
        "repository": repository,
        "pr_number": pr_number,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "body_sha256": body_digest,
        "exempt": exempt,
        "afl_verdict": afl_verdict,
        "native_verdict": native_verdict,
        "run_id": run_id,
        "run_attempt": run_attempt,
    }


def _extract_watermarks(snapshot):
    watermarks = {}
    for key, label in (("ci_run", "CI"), ("pin_gate", "Pin Gate"), ("pr_report", "PR report")):
        entry = snapshot.get(key)
        if isinstance(entry, dict) and entry.get("run_id") is not None:
            watermarks[label] = {
                "run_id": int(entry["run_id"]),
                "run_attempt": int(entry.get("run_attempt", 1)),
                "status": entry.get("status"),
                "conclusion": entry.get("conclusion"),
            }
    if snapshot.get("event_kind") == "merge_group":
        mg = snapshot.get("merge_group") or {}
        for pr in mg.get("included_prs") or []:
            rep = (pr or {}).get("pr_report")
            if isinstance(rep, dict) and rep.get("run_id") is not None:
                watermarks[f"PR report #{pr.get('number')}"] = {
                    "run_id": int(rep["run_id"]),
                    "run_attempt": int(rep.get("run_attempt", 1)),
                    "status": rep.get("status"),
                    "conclusion": rep.get("conclusion"),
                }
    return watermarks


def _extract_body_digests(snapshot):
    digests = {}
    if snapshot.get("event_kind") == "merge_group":
        mg = snapshot.get("merge_group") or {}
        for pr in mg.get("included_prs") or []:
            if isinstance(pr, dict) and pr.get("number") is not None:
                digests[str(pr["number"])] = pr.get("body_sha256") or ""
    else:
        pr = snapshot.get("pr") or {}
        if isinstance(pr, dict) and pr.get("number") is not None:
            digests[str(pr["number"])] = pr.get("body_sha256") or ""
    return digests


def advance_generation(previous_state, snapshot, *, trigger_job_status=None):
    """Maintain a single monotonic candidate generation covering all required runs & PR edits.

    Advances generation whenever:
    - a new run_id or higher run_attempt appears for any required workflow (including reruns),
    - a workflow_job enters queued/in_progress after a prior completed state,
    - a PR description body_sha256 changes on the same SHA, or
    - the set of included PRs in a merge_group changes.

    Returns (new_state, generation_changed, invalidated_prior_success).
    """
    repo = snapshot.get("repository", "")
    head_sha = snapshot.get("head_sha", "")
    event_kind = snapshot.get("event_kind", "pull_request")
    observed_wm = _extract_watermarks(snapshot)
    observed_bodies = _extract_body_digests(snapshot)

    if not previous_state or previous_state.get("head_sha") != head_sha or previous_state.get("repository") != repo:
        state = {
            "schema": GENERATION_STATE_SCHEMA,
            "repository": repo,
            "head_sha": head_sha,
            "event_kind": event_kind,
            "generation": 1,
            "pr_body_digests": observed_bodies,
            "workflow_watermarks": observed_wm,
            "last_published_status": None,
            "last_published_conclusion": None,
        }
        return state, True, False

    prev_gen = int(previous_state.get("generation", 1))
    prev_wm = previous_state.get("workflow_watermarks") or {}
    prev_bodies = previous_state.get("pr_body_digests") or {}
    advanced = False

    # 1. PR body edits or merge_group membership changes advance generation immediately.
    if observed_bodies != prev_bodies:
        advanced = True

    # 2. Any newer run_id or higher run_attempt advances generation.
    merged_wm = dict(prev_wm)
    for wf, obs in observed_wm.items():
        prev = prev_wm.get(wf)
        if prev is None:
            merged_wm[wf] = obs
            advanced = True
            continue
        obs_key = (int(obs["run_id"]), int(obs["run_attempt"]))
        prev_key = (int(prev["run_id"]), int(prev["run_attempt"]))
        if obs_key > prev_key:
            merged_wm[wf] = obs
            advanced = True
        elif obs_key == prev_key:
            # Transitioning from completed back to in_progress/queued (rerun race) advances generation.
            if prev.get("status") == "completed" and obs.get("status") in IN_PROGRESS_STATUSES:
                advanced = True
            merged_wm[wf] = obs

    # 3. Direct workflow_job queued/in_progress webhook invalidates prior completed state.
    if trigger_job_status in IN_PROGRESS_STATUSES and previous_state.get("last_published_status") == "completed":
        advanced = True

    new_gen = prev_gen + 1 if advanced else prev_gen
    invalidated_prior_success = bool(
        advanced and previous_state.get("last_published_conclusion") == "success"
    )
    new_state = {
        "schema": GENERATION_STATE_SCHEMA,
        "repository": repo,
        "head_sha": head_sha,
        "event_kind": event_kind,
        "generation": new_gen,
        "pr_body_digests": observed_bodies,
        "workflow_watermarks": merged_wm,
        "last_published_status": previous_state.get("last_published_status"),
        "last_published_conclusion": previous_state.get("last_published_conclusion"),
    }
    return new_state, advanced, invalidated_prior_success


def check_generation_fence(event_generation, current_state):
    """Reject late completions from an older generation so they never overwrite newer state."""
    if current_state is None:
        return True, None
    current_gen = int(current_state.get("generation", 1))
    if event_generation is not None and int(event_generation) < current_gen:
        return False, (
            f"stale generation {event_generation} rejected: current candidate generation is {current_gen}"
        )
    return True, None


def _evaluate_pin_gate(snapshot):
    """Verify the trusted Pin Gate workflow and its af.pin-gate-receipt/1 artifact."""
    head_sha = snapshot.get("head_sha", "")
    base_sha = snapshot.get("base_sha", "")
    repo = snapshot.get("repository", "")
    fast_path_enabled = bool(snapshot.get("fast_path_enabled", False))
    labels = set(snapshot.get("labels") or ())
    pin_gate = snapshot.get("pin_gate")

    if not isinstance(pin_gate, dict):
        return {
            "state": "in_progress",
            "pin_changed": False,
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate run not yet observed"],
        }

    status = pin_gate.get("status")
    conclusion = pin_gate.get("conclusion")
    receipt = pin_gate.get("receipt")

    if status in IN_PROGRESS_STATUSES:
        return {
            "state": "in_progress",
            "pin_changed": bool((receipt or {}).get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": [f"trusted Pin Gate is {status}"],
        }
    if conclusion == "cancelled":
        return {
            "state": "cancelled",
            "pin_changed": bool((receipt or {}).get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate was cancelled"],
        }
    if conclusion in FAILURE_CONCLUSIONS or (status == "completed" and conclusion != "success"):
        reasons = [f"trusted Pin Gate ended with conclusion={conclusion!r}"]
        if isinstance(receipt, dict) and receipt.get("reasons"):
            reasons.extend(receipt["reasons"])
        return {
            "state": "failure",
            "pin_changed": bool((receipt or {}).get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": reasons,
        }
    if not isinstance(receipt, dict) or receipt.get("schema") != PIN_GATE_RECEIPT_SCHEMA:
        return {
            "state": "failure",
            "pin_changed": False,
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate succeeded without a valid af.pin-gate-receipt/1 artifact"],
        }
    if receipt.get("head_sha") != head_sha or receipt.get("base_sha") != base_sha:
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate receipt base/head SHA does not match candidate"],
        }
    if receipt.get("trusted_base_sha") != base_sha:
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate did not execute from the exact base commit"],
        }
    if repo and receipt.get("repository") and receipt.get("repository") != repo:
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate receipt repository mismatch"],
        }
    if receipt.get("verdict") != "pass":
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": receipt.get("reasons") or ["trusted Pin Gate verdict failed"],
        }

    pin_changed = bool(receipt.get("pin_changed"))
    if pin_changed:
        if "nobuild" in labels or receipt.get("nobuild_disallowed"):
            return {
                "state": "failure",
                "pin_changed": True,
                "pin_fast_path_satisfied": False,
                "reasons": ["nobuild exemption is unconditionally refused when the release pin changed"],
            }
        if not receipt.get("published_reconciliation_performed"):
            return {
                "state": "failure",
                "pin_changed": True,
                "pin_fast_path_satisfied": False,
                "reasons": ["changed release pin is missing unconditional published-release asset reconciliation"],
            }

    # AF_ENABLE_PIN_FAST_PATH controls ONLY whether extra build validation may be skipped
    # for proven pin_only diffs after unconditional published-release verification succeeded.
    pin_fast_path_satisfied = bool(
        fast_path_enabled
        and pin_changed
        and receipt.get("classification") == "pin_only"
        and receipt.get("is_pin_only") is True
        and receipt.get("skip_extra_build") is True
        and receipt.get("published_reconciliation_performed") is True
        and not receipt.get("classifier_or_policy_modified")
        and not receipt.get("nobuild_disallowed")
    )
    return {
        "state": "pass",
        "pin_changed": pin_changed,
        "classification": receipt.get("classification"),
        "pin_fast_path_satisfied": pin_fast_path_satisfied,
        "reasons": [],
    }


def _evaluate_ci_run(snapshot, *, pin_fast_path_satisfied):
    if pin_fast_path_satisfied:
        return {
            "state": "pass",
            "mode": "pin-fast-path",
            "reasons": ["proven pin-only diff verified against published release; extra workspace build skipped"],
        }

    head_sha = snapshot.get("head_sha", "")
    expected_event = snapshot.get("event_kind", "pull_request")
    ci_run = snapshot.get("ci_run")
    if not isinstance(ci_run, dict):
        return {
            "state": "in_progress",
            "mode": "full-ci",
            "reasons": ["CI validation run not yet observed"],
        }
    if ci_run.get("head_sha") and ci_run.get("head_sha") != head_sha:
        return {
            "state": "in_progress",
            "mode": "full-ci",
            "reasons": ["observed CI run does not match current candidate head_sha"],
        }
    if ci_run.get("event") and ci_run.get("event") != expected_event:
        return {
            "state": "failure",
            "mode": "full-ci",
            "reasons": [f"CI run event {ci_run.get('event')!r} does not match expected {expected_event!r}"],
        }
    status = ci_run.get("status")
    conclusion = ci_run.get("conclusion")
    if status in IN_PROGRESS_STATUSES:
        return {
            "state": "in_progress",
            "mode": "full-ci",
            "reasons": [f"CI validation run is {status}"],
        }
    if conclusion == "cancelled":
        return {
            "state": "cancelled",
            "mode": "full-ci",
            "reasons": ["CI validation run was cancelled"],
        }
    if conclusion != "success":
        return {
            "state": "failure",
            "mode": "full-ci",
            "reasons": [f"CI validation run ended with conclusion={conclusion!r}"],
        }

    jobs = ci_run.get("jobs")
    if jobs is not None:
        if not isinstance(jobs, list) or not jobs:
            return {
                "state": "failure",
                "mode": "full-ci",
                "reasons": ["CI validation run reported no jobs"],
            }
        by_name = {}
        for job in jobs:
            if not isinstance(job, dict) or not isinstance(job.get("name"), str):
                return {
                    "state": "failure",
                    "mode": "full-ci",
                    "reasons": ["malformed CI job entry"],
                }
            name = job["name"]
            if name in by_name:
                return {
                    "state": "failure",
                    "mode": "full-ci",
                    "reasons": [f"duplicate CI job name in attempt ledger: {name}"],
                }
            by_name[name] = job
        matched_required = None
        for candidate_set in REQUIRED_CI_JOB_SETS:
            if candidate_set <= set(by_name):
                matched_required = candidate_set
                break
        if matched_required is None:
            return {
                "state": "failure",
                "mode": "full-ci",
                "reasons": ["CI validation run is missing required lint/check summary jobs"],
            }
        for req_name in sorted(matched_required):
            job = by_name[req_name]
            if job.get("status") != "completed" or job.get("conclusion") != "success":
                return {
                    "state": "failure",
                    "mode": "full-ci",
                    "reasons": [
                        f"required CI job {req_name!r} ended with status={job.get('status')!r}, "
                        f"conclusion={job.get('conclusion')!r}"
                    ],
                }
        for name, job in sorted(by_name.items()):
            if job.get("conclusion") in FAILURE_CONCLUSIONS:
                return {
                    "state": "failure",
                    "mode": "full-ci",
                    "reasons": [f"CI job {name!r} failed ({job.get('conclusion')})"],
                }
            if job.get("conclusion") == "cancelled":
                return {
                    "state": "cancelled",
                    "mode": "full-ci",
                    "reasons": [f"CI job {name!r} was cancelled"],
                }
    return {
        "state": "pass",
        "mode": "full-ci",
        "reasons": [],
    }


def _evaluate_single_pr_report(repo, pr_meta, pr_report):
    pr_num = pr_meta.get("number")
    pr_head = pr_meta.get("head_sha")
    pr_base = pr_meta.get("base_sha")
    pr_body_digest = pr_meta.get("body_sha256")

    if not isinstance(pr_report, dict):
        return "in_progress", [f"PR #{pr_num}: PR report run not yet observed"]
    status = pr_report.get("status")
    conclusion = pr_report.get("conclusion")
    if status in IN_PROGRESS_STATUSES:
        return "in_progress", [f"PR #{pr_num}: PR report run is {status}"]
    if conclusion == "cancelled":
        return "cancelled", [f"PR #{pr_num}: PR report run was cancelled"]
    if conclusion != "success":
        return "failure", [f"PR #{pr_num}: PR report run ended with conclusion={conclusion!r}"]

    receipt = pr_report.get("receipt")
    if not isinstance(receipt, dict) or receipt.get("schema") != PR_REPORT_RECEIPT_SCHEMA:
        return "failure", [f"PR #{pr_num}: missing valid {PR_REPORT_RECEIPT_SCHEMA} binding"]
    if repo and receipt.get("repository") != repo:
        return "failure", [f"PR #{pr_num}: PR report receipt repository mismatch"]
    if receipt.get("pr_number") != pr_num:
        return "failure", [f"PR #{pr_num}: PR report receipt pr_number mismatch"]
    if receipt.get("head_sha") != pr_head:
        return "failure", [f"PR #{pr_num}: PR report receipt head_sha differs from current PR head"]
    if pr_base and receipt.get("base_sha") != pr_base:
        return "failure", [f"PR #{pr_num}: PR report receipt base_sha differs from PR base"]
    if receipt.get("body_sha256") != pr_body_digest:
        return "failure", [
            f"PR #{pr_num}: PR description changed since PR report ran (stale body digest)"
        ]
    if receipt.get("afl_verdict") not in VALID_AFL_VERDICTS:
        return "failure", [
            f"PR #{pr_num}: invalid AFL report verdict {receipt.get('afl_verdict')!r}"
        ]
    if receipt.get("native_verdict") != "pass":
        return "failure", [f"PR #{pr_num}: native af task report verdict did not pass"]
    return "pass", []


def _evaluate_pr_reports(snapshot):
    repo = snapshot.get("repository", "")
    event_kind = snapshot.get("event_kind", "pull_request")
    if event_kind == "pull_request":
        pr = snapshot.get("pr")
        if not isinstance(pr, dict) or pr.get("number") is None:
            return {"state": "failure", "reasons": ["missing pull_request metadata for PR report check"]}
        state, reasons = _evaluate_single_pr_report(repo, pr, snapshot.get("pr_report"))
        return {"state": state, "prs_checked": [pr["number"]], "reasons": reasons}

    if event_kind == "merge_group":
        mg = snapshot.get("merge_group")
        if not isinstance(mg, dict):
            return {"state": "failure", "reasons": ["missing merge_group metadata"]}
        unmapped = mg.get("unmapped_commits") or []
        if unmapped:
            return {
                "state": "failure",
                "reasons": [f"merge_group has unmapped commits without PR provenance: {unmapped}"],
            }
        included = mg.get("included_prs")
        if not isinstance(included, list) or not included:
            return {
                "state": "failure",
                "reasons": ["merge_group has no independently identified pull requests"],
            }
        worst = "pass"
        all_reasons = []
        checked_numbers = []
        priority = {"pass": 0, "in_progress": 1, "cancelled": 2, "failure": 3}
        for pr in included:
            if not isinstance(pr, dict) or pr.get("number") is None:
                return {"state": "failure", "reasons": ["malformed included PR entry in merge_group"]}
            pr_state = str(pr.get("state", "OPEN")).upper()
            if pr_state == "CLOSED":
                return {
                    "state": "failure",
                    "reasons": [f"PR #{pr['number']}: closed unmerged PR cannot satisfy merge_group"],
                }
            checked_numbers.append(pr["number"])
            st, reasons = _evaluate_single_pr_report(repo, pr, pr.get("pr_report"))
            all_reasons.extend(reasons)
            if priority[st] > priority[worst]:
                worst = st
        return {"state": worst, "prs_checked": checked_numbers, "reasons": all_reasons}

    return {"state": "failure", "reasons": [f"unsupported event_kind: {event_kind!r}"]}


def evaluate_gate_verdict(snapshot, *, previous_state=None, event_generation=None, trigger_job_status=None):
    """Deterministically evaluate `ci / gate-verdict` for PR or merge_group with generation fencing."""
    mode = parse_verdict_mode(snapshot.get("mode"))
    repo = snapshot.get("repository", "")
    head_sha = snapshot.get("head_sha", "")
    base_sha = snapshot.get("base_sha", "")
    event_kind = snapshot.get("event_kind", "pull_request")
    if not SHA_RE.fullmatch(head_sha or ""):
        raise ValueError("gate verdict requires a full commit head_sha")
    if event_kind not in ("pull_request", "merge_group"):
        raise ValueError(f"unsupported event_kind: {event_kind!r}")

    if mode == "disabled":
        return {
            "schema": VERDICT_SCHEMA,
            "check_name": CHECK_RUN_NAME,
            "enabled": False,
            "mode": "disabled",
            "repository": repo,
            "event_kind": event_kind,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "status": "skipped",
            "conclusion": None,
            "stale_generation_rejected": False,
            "reasons": ["AF_ENABLE_CANONICAL_VERDICT=false (rollback mode; legacy checks active)"],
        }, previous_state

    # Check fence BEFORE advancing if an explicit older generation arrived late.
    fence_ok, fence_reason = check_generation_fence(event_generation, previous_state)
    if not fence_ok:
        return {
            "schema": VERDICT_SCHEMA,
            "check_name": CHECK_RUN_NAME,
            "enabled": True,
            "mode": mode,
            "repository": repo,
            "event_kind": event_kind,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "generation": int(previous_state["generation"]),
            "event_generation": int(event_generation),
            "status": previous_state.get("last_published_status") or "in_progress",
            "conclusion": previous_state.get("last_published_conclusion"),
            "publish_allowed": False,
            "stale_generation_rejected": True,
            "reasons": [fence_reason],
        }, previous_state

    gen_state, gen_advanced, invalidated_prior = advance_generation(
        previous_state, snapshot, trigger_job_status=trigger_job_status
    )

    pin_res = _evaluate_pin_gate(snapshot)
    ci_res = _evaluate_ci_run(snapshot, pin_fast_path_satisfied=pin_res["pin_fast_path_satisfied"])
    report_res = _evaluate_pr_reports(snapshot)

    component_states = (pin_res["state"], ci_res["state"], report_res["state"])
    reasons = [*pin_res["reasons"], *ci_res["reasons"], *report_res["reasons"]]

    # If a trigger_job_status is actively queued/in_progress, force in_progress unless already failed/cancelled.
    if "failure" in component_states:
        status, conclusion = "completed", "failure"
    elif "cancelled" in component_states:
        status, conclusion = "completed", "cancelled"
    elif "in_progress" in component_states or trigger_job_status in IN_PROGRESS_STATUSES:
        status, conclusion = "in_progress", None
        if trigger_job_status in IN_PROGRESS_STATUSES:
            reasons.append(f"active workflow_job ({trigger_job_status}) invalidated terminal verdict")
    else:
        status, conclusion = "completed", "success"

    gen_state["last_published_status"] = status
    gen_state["last_published_conclusion"] = conclusion

    summary_prefix = "[shadow] " if mode == "shadow" else ""
    summary = (
        f"{summary_prefix}ci / gate-verdict ({event_kind}, gen={gen_state['generation']}): "
        f"{conclusion or status}; pin={pin_res['state']} "
        f"(fast_path={pin_res['pin_fast_path_satisfied']}), "
        f"ci={ci_res['state']} ({ci_res['mode']}), "
        f"pr_report={report_res['state']}"
    )
    verdict = {
        "schema": VERDICT_SCHEMA,
        "check_name": CHECK_RUN_NAME,
        "enabled": True,
        "mode": mode,
        "repository": repo,
        "event_kind": event_kind,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "generation": gen_state["generation"],
        "generation_advanced": gen_advanced,
        "invalidated_prior_success": invalidated_prior,
        "publish_allowed": True,
        "stale_generation_rejected": False,
        "status": status,
        "conclusion": conclusion,
        "components": {
            "pin_gate": pin_res,
            "ci": ci_res,
            "pr_report": report_res,
        },
        "summary": summary,
        "reasons": reasons,
    }
    return verdict, gen_state


def _gh_api_json(endpoint, *, method="GET", body=None):
    argv = ["gh", "api", endpoint]
    if method != "GET":
        argv.extend(["--method", method])
    stdin_bytes = None
    if body is not None:
        argv.extend(["--input", "-"])
        stdin_bytes = json.dumps(body).encode("utf-8")
    result = subprocess.run(
        argv,
        input=stdin_bytes,
        capture_output=True,
        timeout=60,
        env={**os.environ, "GH_HOST": "github.com"},
    )
    if result.returncode != 0:
        raise ValueError(f"gh api {method} {endpoint} failed: {result.stderr.decode('utf-8', 'replace').strip()}")
    return json.loads(result.stdout.decode("utf-8")) if result.stdout.strip() else {}


def _download_json_artifact(repo, run_id, prefix, filename):
    listing = _gh_api_json(f"repos/{repo}/actions/runs/{run_id}/artifacts?per_page=100")
    matches = [
        art for art in listing.get("artifacts", [])
        if isinstance(art.get("name"), str) and art["name"].startswith(prefix) and not art.get("expired")
    ]
    if len(matches) != 1:
        return None
    artifact_id = matches[0]["id"]
    result = subprocess.run(
        ["gh", "api", f"repos/{repo}/actions/artifacts/{artifact_id}/zip"],
        capture_output=True,
        timeout=60,
        env={**os.environ, "GH_HOST": "github.com"},
    )
    if result.returncode != 0 or len(result.stdout) > 1024 * 1024:
        return None
    with zipfile.ZipFile(io.BytesIO(result.stdout)) as bundle:
        if filename not in bundle.namelist():
            return None
        return json.loads(bundle.read(filename).decode("utf-8"))


def _latest_workflow_run(repo, workflow_file, head_sha, event=None):
    query = f"head_sha={head_sha}&per_page=50"
    if event:
        query += f"&event={event}"
    data = _gh_api_json(f"repos/{repo}/actions/workflows/{workflow_file}/runs?{query}")
    runs = [r for r in data.get("workflow_runs", []) if r.get("head_sha") == head_sha]
    if not runs:
        return None
    return max(runs, key=lambda r: (int(r["id"]), int(r.get("run_attempt", 1))))


def collect_live_snapshot(repo, event_path, *, event_name="", fast_path_enabled=False, mode="shadow"):
    payload = json.loads(Path(event_path).read_bytes().decode("utf-8"))
    if "merge_group" in payload and (event_name == "merge_group" or "pull_request" not in payload):
        mg = payload["merge_group"]
        base_sha = mg["base_sha"]
        head_sha = mg["head_sha"]
        compare = _gh_api_json(f"repos/{repo}/compare/{base_sha}...{head_sha}")
        pr_map = {}
        unmapped = []
        for commit in compare.get("commits", []):
            sha = commit["sha"]
            parents = commit.get("parents") or []
            pulls = _gh_api_json(f"repos/{repo}/commits/{sha}/pulls")
            if not pulls:
                if len(parents) <= 1:
                    unmapped.append(sha)
                continue
            for item in pulls:
                pr_map[item["number"]] = item
        included_prs = []
        for pr_num in sorted(pr_map):
            live_pr = _gh_api_json(f"repos/{repo}/pulls/{pr_num}")
            pr_head = live_pr["head"]["sha"]
            pr_base = live_pr["base"]["sha"]
            pr_body_dig = body_sha256(live_pr.get("body") or "")
            pr_rep_run = _latest_workflow_run(repo, "pr-report.yml", pr_base, event="pull_request_target")
            pr_report_info = None
            if pr_rep_run is not None:
                receipt = _download_json_artifact(
                    repo, pr_rep_run["id"], f"pr-report-receipt-{pr_num}-", "pr-report-receipt.json"
                )
                pr_report_info = {
                    "run_id": pr_rep_run["id"],
                    "run_attempt": pr_rep_run.get("run_attempt", 1),
                    "status": pr_rep_run.get("status"),
                    "conclusion": pr_rep_run.get("conclusion"),
                    "receipt": receipt,
                }
            included_prs.append({
                "number": pr_num,
                "base_sha": pr_base,
                "head_sha": pr_head,
                "body_sha256": pr_body_dig,
                "state": live_pr.get("state", "open"),
                "pr_report": pr_report_info,
            })
        ci_run_raw = _latest_workflow_run(repo, "ci.yml", head_sha, event="merge_group")
        pin_run_raw = _latest_workflow_run(repo, "pin-gate.yml", head_sha, event="merge_group")
        ci_run = None
        if ci_run_raw is not None:
            att = ci_run_raw.get("run_attempt", 1)
            jobs = _gh_api_json(f"repos/{repo}/actions/runs/{ci_run_raw['id']}/attempts/{att}/jobs?per_page=100").get("jobs", [])
            ci_run = {
                "run_id": ci_run_raw["id"],
                "run_attempt": att,
                "event": ci_run_raw.get("event"),
                "head_sha": ci_run_raw.get("head_sha"),
                "status": ci_run_raw.get("status"),
                "conclusion": ci_run_raw.get("conclusion"),
                "jobs": jobs,
            }
        pin_gate = None
        if pin_run_raw is not None:
            pin_gate = {
                "run_id": pin_run_raw["id"],
                "run_attempt": pin_run_raw.get("run_attempt", 1),
                "status": pin_run_raw.get("status"),
                "conclusion": pin_run_raw.get("conclusion"),
                "receipt": _download_json_artifact(repo, pin_run_raw["id"], "pin-gate-receipt-", "pin-gate-receipt.json"),
            }
        return {
            "repository": repo,
            "event_kind": "merge_group",
            "base_sha": base_sha,
            "head_sha": head_sha,
            "mode": mode,
            "fast_path_enabled": fast_path_enabled,
            "pin_gate": pin_gate,
            "ci_run": ci_run,
            "merge_group": {
                "base_sha": base_sha,
                "head_sha": head_sha,
                "head_ref": mg.get("head_ref", ""),
                "included_prs": included_prs,
                "unmapped_commits": unmapped,
            },
        }

    pr_payload = payload.get("pull_request")
    if pr_payload is None and isinstance(payload.get("workflow_run"), dict):
        prs = payload["workflow_run"].get("pull_requests") or []
        if prs:
            pr_payload = _gh_api_json(f"repos/{repo}/pulls/{prs[0]['number']}")
    if not isinstance(pr_payload, dict):
        raise ValueError("cannot determine pull_request or merge_group from event payload")
    live_pr = _gh_api_json(f"repos/{repo}/pulls/{pr_payload['number']}")
    base_sha = live_pr["base"]["sha"]
    head_sha = live_pr["head"]["sha"]
    labels = [item["name"] for item in (live_pr.get("labels") or []) if isinstance(item, dict)]
    ci_run_raw = _latest_workflow_run(repo, "ci.yml", head_sha, event="pull_request")
    pin_run_raw = _latest_workflow_run(repo, "pin-gate.yml", base_sha, event="pull_request_target")
    pr_rep_raw = _latest_workflow_run(repo, "pr-report.yml", base_sha, event="pull_request_target")
    ci_run = None
    if ci_run_raw is not None:
        att = ci_run_raw.get("run_attempt", 1)
        jobs = _gh_api_json(f"repos/{repo}/actions/runs/{ci_run_raw['id']}/attempts/{att}/jobs?per_page=100").get("jobs", [])
        ci_run = {
            "run_id": ci_run_raw["id"],
            "run_attempt": att,
            "event": ci_run_raw.get("event"),
            "head_sha": ci_run_raw.get("head_sha"),
            "status": ci_run_raw.get("status"),
            "conclusion": ci_run_raw.get("conclusion"),
            "jobs": jobs,
        }
    pin_gate = None
    if pin_run_raw is not None:
        pin_gate = {
            "run_id": pin_run_raw["id"],
            "run_attempt": pin_run_raw.get("run_attempt", 1),
            "status": pin_run_raw.get("status"),
            "conclusion": pin_run_raw.get("conclusion"),
            "receipt": _download_json_artifact(repo, pin_run_raw["id"], "pin-gate-receipt-", "pin-gate-receipt.json"),
        }
    pr_report = None
    if pr_rep_raw is not None:
        pr_report = {
            "run_id": pr_rep_raw["id"],
            "run_attempt": pr_rep_raw.get("run_attempt", 1),
            "status": pr_rep_raw.get("status"),
            "conclusion": pr_rep_raw.get("conclusion"),
            "receipt": _download_json_artifact(
                repo, pr_rep_raw["id"], f"pr-report-receipt-{live_pr['number']}-", "pr-report-receipt.json"
            ),
        }
    return {
        "repository": repo,
        "event_kind": "pull_request",
        "base_sha": base_sha,
        "head_sha": head_sha,
        "mode": mode,
        "fast_path_enabled": fast_path_enabled,
        "labels": labels,
        "pin_gate": pin_gate,
        "ci_run": ci_run,
        "pr": {
            "number": live_pr["number"],
            "base_sha": base_sha,
            "head_sha": head_sha,
            "body_sha256": body_sha256(live_pr.get("body") or ""),
            "draft": bool(live_pr.get("draft", False)),
            "head_ref": live_pr["head"].get("ref", ""),
            "labels": labels,
        },
        "pr_report": pr_report,
    }


def publish_check_run(repo, verdict, *, dry_run=False, api_caller=None):
    """Publish `ci / gate-verdict` via GitHub Checks API (no-op if disabled or stale)."""
    if not verdict.get("enabled") or not verdict.get("publish_allowed"):
        return {"published": False, "reason": "disabled_or_fenced"}
    payload = {
        "name": CHECK_RUN_NAME,
        "head_sha": verdict["head_sha"],
        "status": verdict["status"],
        "output": {
            "title": verdict["summary"][:255],
            "summary": verdict["summary"] + ("\n\n- " + "\n- ".join(verdict["reasons"]) if verdict["reasons"] else ""),
        },
    }
    if verdict["status"] == "completed" and verdict.get("conclusion") is not None:
        payload["conclusion"] = verdict["conclusion"]
    if dry_run:
        return {"published": False, "dry_run": True, "payload": payload}
    caller = api_caller or _gh_api_json
    response = caller(f"repos/{repo}/check-runs", method="POST", body=payload)
    return {"published": True, "check_run_id": response.get("id"), "payload": payload}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    for cmd in ("evaluate", "publish"):
        p = sub.add_parser(cmd)
        p.add_argument("--snapshot", help="path to JSON snapshot for deterministic evaluation")
        p.add_argument("--event", help="path to GitHub event payload JSON for live collection")
        p.add_argument("--event-name", default="", help="GitHub event name")
        p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""), help="GitHub OWNER/REPO")
        p.add_argument("--state-file", help="optional path to generation state JSON file")
        p.add_argument("--event-generation", type=int, default=None, help="explicit event generation for fencing")
        p.add_argument("--trigger-job-status", default=None, help="optional workflow_job status")
        p.add_argument("--mode", default=None, help="override AF_ENABLE_CANONICAL_VERDICT (disabled|shadow|enforcing)")
        p.add_argument("--fast-path-enabled", default=None, help="override AF_ENABLE_PIN_FAST_PATH")
        p.add_argument("--output", help="write af.gate-verdict/1 JSON to path")
        if cmd == "publish":
            p.add_argument("--dry-run", action="store_true", help="do not call GitHub Checks API")

    rec = sub.add_parser("pr-report-receipt")
    rec.add_argument("--repo", required=True)
    rec.add_argument("--pr-number", type=int, required=True)
    rec.add_argument("--base-sha", required=True)
    rec.add_argument("--head-sha", required=True)
    rec.add_argument("--body-file", default=None)
    rec.add_argument("--body-sha256", default=None)
    rec.add_argument("--exempt", default="false")
    rec.add_argument("--afl-verdict", required=True)
    rec.add_argument("--native-verdict", default="pass")
    rec.add_argument("--run-id", type=int, required=True)
    rec.add_argument("--run-attempt", type=int, default=1)
    rec.add_argument("--output", required=True)

    args = parser.parse_args(argv)

    if args.command == "pr-report-receipt":
        digest = args.body_sha256
        if digest is None:
            if args.body_file is None:
                raise ValueError("pr-report-receipt requires --body-file or --body-sha256")
            digest = body_sha256(Path(args.body_file).read_text(encoding="utf-8"))
        receipt = build_pr_report_receipt(
            repository=args.repo,
            pr_number=args.pr_number,
            base_sha=args.base_sha,
            head_sha=args.head_sha,
            body_digest=digest,
            exempt=parse_bool(args.exempt),
            afl_verdict=args.afl_verdict,
            native_verdict=args.native_verdict,
            run_id=args.run_id,
            run_attempt=args.run_attempt,
        )
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(receipt, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        return 0

    mode = parse_verdict_mode(args.mode)
    fast_path = (
        parse_bool(args.fast_path_enabled)
        if args.fast_path_enabled is not None
        else parse_bool(os.environ.get("AF_ENABLE_PIN_FAST_PATH"), default=False)
    )
    if args.snapshot:
        snapshot = json.loads(Path(args.snapshot).read_text(encoding="utf-8"))
        if args.mode is not None:
            snapshot["mode"] = mode
        if args.fast_path_enabled is not None:
            snapshot["fast_path_enabled"] = fast_path
    elif args.event:
        if not args.repo:
            raise ValueError("live collection requires --repo or GITHUB_REPOSITORY")
        snapshot = collect_live_snapshot(
            args.repo, args.event, event_name=args.event_name, fast_path_enabled=fast_path, mode=mode
        )
    else:
        raise ValueError("specify either --snapshot or --event")

    previous_state = None
    state_path = Path(args.state_file) if args.state_file else None
    if state_path and state_path.exists():
        previous_state = json.loads(state_path.read_text(encoding="utf-8"))

    verdict, new_state = evaluate_gate_verdict(
        snapshot,
        previous_state=previous_state,
        event_generation=args.event_generation,
        trigger_job_status=args.trigger_job_status,
    )
    if state_path and new_state is not None:
        state_path.parent.mkdir(parents=True, exist_ok=True)
        state_path.write_text(json.dumps(new_state, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    publish_result = None
    if args.command == "publish":
        target_repo = args.repo or snapshot.get("repository", "")
        publish_result = publish_check_run(target_repo, verdict, dry_run=args.dry_run)
        verdict["publish_result"] = publish_result

    rendered = json.dumps(verdict, indent=2, sort_keys=True) + "\n"
    if args.output:
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered, encoding="utf-8")
    sys.stdout.write(rendered)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"publish-gate-verdict: {error}", file=sys.stderr)
        sys.exit(1)
