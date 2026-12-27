#!/usr/bin/env python3
"""Authoritative `ci / gate-verdict` evaluator and GitHub Check-Run publisher (B4 + B7).

Combines trusted Pin Gate classification/published-asset verification, `CI` (`validate.yml`),
and `PR report` (`pr-report.yml`) into one canonical `ci / gate-verdict` check-run for BOTH
`pull_request` and `merge_group` events, guarded by a single monotonic candidate generation.

Subcommands:
    evaluate            Evaluate a JSON snapshot (offline or live) into `af.gate-verdict/1`.
    publish             Evaluate, enforce generation fencing, and publish `ci / gate-verdict`.
    pr-report-receipt   Emit a validated `af.pr-report-receipt/1` bound to exact PR metadata.
    resolve-sha         Resolve canonical candidate head SHA from a GitHub event payload.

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
import urllib.parse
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
MERGE_QUEUE_REF_RE = re.compile(
    r"^(?:refs/heads/)?gh-readonly-queue/(.+)/pr-([1-9][0-9]*)-([0-9a-f]{40}(?:[0-9a-f]{24})?)$"
)
PIN_SURFACE_PATHS = (
    ".af/af.lock",
    "CHANGELOG.md",
    ".af/release-checksums",
    "crates/af/keys/release.pub",
    "scripts/af-pin.py",
    "scripts/pin-classify.py",
    "scripts/publish-gate-verdict.py",
    "scripts/release_policy.py",
    "scripts/devrec_records.py",
    "scripts/performance/perflab/__init__.py",
    "scripts/performance/perflab/_vendor",
    "scripts/vendor/devrec",
    ".github/workflows/ci.yml",
    ".github/workflows/validate.yml",
    ".github/workflows/pin-gate.yml",
    ".github/workflows/gate-verdict.yml",
    ".github/workflows/pr-report.yml",
)
TRUSTED_RUN_TITLE_WORKFLOWS = {
    ".github/workflows/pin-gate.yml": {
        "events": frozenset({"pull_request_target", "merge_group"}),
        "pr_re": re.compile(r"^Pin Gate #pr:([1-9][0-9]*):([0-9a-f]{40}(?:[0-9a-f]{24})?)$"),
        "mg_re": re.compile(r"^Pin Gate #mg:([0-9a-f]{40}(?:[0-9a-f]{24})?)$"),
    },
    ".github/workflows/pr-report.yml": {
        "events": frozenset({"pull_request_target"}),
        "pr_re": re.compile(r"^PR report #pr:([1-9][0-9]*):([0-9a-f]{40}(?:[0-9a-f]{24})?)$"),
        "mg_re": None,
    },
}
MERGE_GROUP_WORKFLOW_PATHS = frozenset({
    ".github/workflows/ci.yml",
    ".github/workflows/pin-gate.yml",
})
WORKFLOW_PATH_TO_LABEL = {
    ".github/workflows/ci.yml": "CI",
    ".github/workflows/pin-gate.yml": "Pin Gate",
    ".github/workflows/pr-report.yml": "PR report",
}
WORKFLOW_NAME_TO_LABEL = {
    "CI": "CI",
    "Pin Gate": "Pin Gate",
    "PR report": "PR report",
}
STATE_MARKER_PREFIX = "<!-- af-gate-verdict-state:v1 "
STATE_MARKER_SUFFIX = " -->"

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


def _extract_watermarks(snapshot, *, include_ci=True):
    watermarks = {}
    entries = [("pin_gate", "Pin Gate"), ("pr_report", "PR report")]
    if include_ci:
        entries.insert(0, ("ci_run", "CI"))
    for key, label in entries:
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


def _trigger_job_superseded_by_live_run(tj_key, live_run):
    """Return True if `live_run` supersedes or has already completed `tj_key`.

    A GitHub Actions `(run_id, run_attempt)` lifecycle is strictly monotonic: once the live API
    reports that `(run_id, run_attempt)` has `status == "completed"`, any delayed `requested`,
    `queued`, or `in_progress` webhook for the exact same `(run_id, run_attempt)` is stale and
    must not invalidate the completed verdict. Reruns always increment `run_attempt`, producing
    `tj_key > latest_key` and still invalidating prior success.
    """
    if not isinstance(live_run, dict) or live_run.get("run_id") is None or tj_key is None:
        return False
    latest_key = (int(live_run["run_id"]), int(live_run.get("run_attempt", 1)))
    if tj_key < latest_key:
        return True
    if tj_key == latest_key and live_run.get("status") == "completed":
        return True
    return False


def _evaluate_trigger_job(snapshot, trigger_job_status, *, pin_fast_path_satisfied):
    """Determine whether an active workflow_job/workflow_run webhook invalidates a terminal verdict.

    Returns (active, reason). Ignores non-in-progress statuses, CI jobs when
    `pin_fast_path_satisfied` renders CI non-required, jobs from non-required workflows,
    and jobs from a stale commit SHA, superseded (older run_id/run_attempt) run, or an
    exact `(run_id, run_attempt)` whose live run has already reached `status == "completed"`.
    """
    tj = snapshot.get("trigger_job") if isinstance(snapshot.get("trigger_job"), dict) else None
    effective_status = trigger_job_status if trigger_job_status is not None else (tj.get("status") if tj else None)
    if effective_status not in IN_PROGRESS_STATUSES:
        return False, None
    if tj is None:
        if pin_fast_path_satisfied:
            return False, None
        return True, f"active workflow_job ({effective_status}) invalidated terminal verdict"

    wf_path = tj.get("workflow_path") or ""
    wf_name = tj.get("workflow_name") or ""
    wf_label = WORKFLOW_PATH_TO_LABEL.get(wf_path) if wf_path else WORKFLOW_NAME_TO_LABEL.get(wf_name)
    if wf_label is None:
        return False, None

    if wf_label == "CI" and pin_fast_path_satisfied:
        return False, None

    tj_run_id = tj.get("run_id")
    tj_attempt = int(tj.get("run_attempt") or 1)
    tj_key = (int(tj_run_id), tj_attempt) if tj_run_id is not None else None
    event_kind = snapshot.get("event_kind", "pull_request")
    head_sha = snapshot.get("head_sha", "")
    base_sha = snapshot.get("base_sha", "")

    if wf_label == "CI":
        if tj.get("event") and tj["event"] != event_kind:
            return False, None
        if tj.get("head_sha") and tj["head_sha"] != head_sha:
            return False, None
        if _trigger_job_superseded_by_live_run(tj_key, snapshot.get("ci_run")):
            return False, None
        return True, f"active CI workflow_job ({effective_status}) invalidated terminal verdict"

    if wf_label == "Pin Gate":
        if event_kind == "pull_request":
            pr_num = (snapshot.get("pr") or {}).get("number")
            if tj.get("event") and tj["event"] != "pull_request_target":
                return False, None
            if tj.get("pr_number") is not None and pr_num is not None and int(tj["pr_number"]) != int(pr_num):
                return False, None
            if tj.get("target_head_sha") and tj["target_head_sha"] != head_sha:
                return False, None
        elif event_kind == "merge_group":
            if tj.get("event") and tj["event"] != "merge_group":
                return False, None
            if tj.get("head_sha") and tj["head_sha"] != head_sha:
                return False, None
        if _trigger_job_superseded_by_live_run(tj_key, snapshot.get("pin_gate")):
            return False, None
        return True, f"active Pin Gate workflow_job ({effective_status}) invalidated terminal verdict"

    if wf_label == "PR report":
        if tj.get("event") and tj["event"] != "pull_request_target":
            return False, None
        if event_kind == "pull_request":
            pr_num = (snapshot.get("pr") or {}).get("number")
            if tj.get("pr_number") is not None and pr_num is not None and int(tj["pr_number"]) != int(pr_num):
                return False, None
            if tj.get("target_head_sha") and tj["target_head_sha"] != head_sha:
                return False, None
            if _trigger_job_superseded_by_live_run(tj_key, snapshot.get("pr_report")):
                return False, None
            return True, f"active PR report workflow_job ({effective_status}) invalidated terminal verdict"
        if event_kind == "merge_group":
            mg = snapshot.get("merge_group") or {}
            tj_pr = tj.get("pr_number")
            if tj_pr is None:
                return False, None
            for inc in mg.get("included_prs") or []:
                if isinstance(inc, dict) and inc.get("number") == int(tj_pr):
                    if tj.get("target_head_sha") and tj["target_head_sha"] != inc.get("head_sha"):
                        return False, None
                    if _trigger_job_superseded_by_live_run(tj_key, inc.get("pr_report")):
                        return False, None
                    return True, f"active PR report workflow_job ({effective_status}) invalidated terminal verdict"
            return False, None

    return False, None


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


def advance_generation(
    previous_state,
    snapshot,
    *,
    trigger_job_status=None,
    trigger_job_active=None,
    include_ci=True,
):
    """Maintain a single monotonic candidate generation covering all required runs & PR edits.

    Advances generation whenever:
    - a new run_id or higher run_attempt appears for any required workflow (including reruns),
    - an active workflow_job for a required workflow enters queued/in_progress after a prior completed state,
    - a PR description body_sha256 changes on the same SHA, or
    - the set of included PRs in a merge_group changes.

    Returns (new_state, generation_changed, invalidated_prior_success).
    """
    repo = snapshot.get("repository", "")
    head_sha = snapshot.get("head_sha", "")
    event_kind = snapshot.get("event_kind", "pull_request")
    observed_wm = _extract_watermarks(snapshot, include_ci=include_ci)
    observed_bodies = _extract_body_digests(snapshot)
    job_active = (
        bool(trigger_job_active)
        if trigger_job_active is not None
        else (trigger_job_status in IN_PROGRESS_STATUSES)
    )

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
        if event_kind == "merge_group" and SHA_RE.fullmatch(snapshot.get("base_sha") or ""):
            state["base_sha"] = snapshot["base_sha"]
            mg_meta = snapshot.get("merge_group") or {}
            if mg_meta.get("head_ref"):
                state["head_ref"] = mg_meta["head_ref"]
            if mg_meta.get("base_ref"):
                state["base_ref"] = mg_meta["base_ref"]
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

    # 3. Direct workflow_job queued/in_progress webhook for a required workflow invalidates prior completed state.
    if job_active and previous_state.get("last_published_status") == "completed":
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
    if event_kind == "merge_group":
        persisted_base = snapshot.get("base_sha") or previous_state.get("base_sha") or ""
        if SHA_RE.fullmatch(persisted_base):
            new_state["base_sha"] = persisted_base
        mg_meta = snapshot.get("merge_group") or {}
        persisted_head_ref = mg_meta.get("head_ref") or previous_state.get("head_ref") or ""
        if persisted_head_ref:
            new_state["head_ref"] = persisted_head_ref
        persisted_base_ref = mg_meta.get("base_ref") or previous_state.get("base_ref") or ""
        if persisted_base_ref:
            new_state["base_ref"] = persisted_base_ref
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
    event_kind = snapshot.get("event_kind", "pull_request")
    if receipt.get("head_sha") != head_sha:
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate receipt head SHA does not match candidate"],
        }
    if receipt.get("trusted_base_sha") != receipt.get("base_sha"):
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate did not execute from the exact receipt base commit"],
        }
    if event_kind == "merge_group":
        if receipt.get("base_sha") != base_sha or receipt.get("trusted_base_sha") != base_sha:
            return {
                "state": "failure",
                "pin_changed": bool(receipt.get("pin_changed", False)),
                "pin_fast_path_satisfied": False,
                "reasons": ["trusted Pin Gate receipt base SHA does not match merge_group base"],
            }
    else:
        if receipt.get("event_name") == "merge_group":
            return {
                "state": "failure",
                "pin_changed": bool(receipt.get("pin_changed", False)),
                "pin_fast_path_satisfied": False,
                "reasons": ["merge_group Pin Gate receipt cannot satisfy a pull_request"],
            }
        pr_num = (snapshot.get("pr") or {}).get("number")
        if pr_num is not None and receipt.get("pr_number") is not None and receipt.get("pr_number") != pr_num:
            return {
                "state": "failure",
                "pin_changed": bool(receipt.get("pin_changed", False)),
                "pin_fast_path_satisfied": False,
                "reasons": ["trusted Pin Gate receipt pr_number does not match pull_request"],
            }
        run_head_sha = pin_gate.get("run_head_sha")
        if run_head_sha and receipt.get("base_sha") != run_head_sha:
            return {
                "state": "failure",
                "pin_changed": bool(receipt.get("pin_changed", False)),
                "pin_fast_path_satisfied": False,
                "reasons": ["trusted Pin Gate receipt base SHA differs from workflow run base commit"],
            }
        if base_sha and receipt.get("base_sha") != base_sha:
            if pin_gate.get("base_ancestry_valid") is not True:
                return {
                    "state": "failure",
                    "pin_changed": bool(receipt.get("pin_changed", False)),
                    "pin_fast_path_satisfied": False,
                    "reasons": ["trusted Pin Gate receipt base SHA is not a verified ancestor of current PR base"],
                }
            if receipt.get("pin_changed") and pin_gate.get("base_advance_touched_pin_surface"):
                return {
                    "state": "failure",
                    "pin_changed": True,
                    "pin_fast_path_satisfied": False,
                    "reasons": [
                        "base branch modified pin or policy files since Pin Gate ran; rerun Pin Gate on current base"
                    ],
                }
    if repo and receipt.get("repository") != repo:
        return {
            "state": "failure",
            "pin_changed": bool(receipt.get("pin_changed", False)),
            "pin_fast_path_satisfied": False,
            "reasons": ["trusted Pin Gate receipt repository mismatch"],
        }
    expected_run_id = pin_gate.get("run_id")
    expected_attempt = int(pin_gate.get("run_attempt", 1))
    if expected_run_id is not None:
        if receipt.get("run_id") != int(expected_run_id) or receipt.get("run_attempt") != expected_attempt:
            return {
                "state": "failure",
                "pin_changed": bool(receipt.get("pin_changed", False)),
                "pin_fast_path_satisfied": False,
                "reasons": ["trusted Pin Gate receipt run_id/run_attempt does not match current run attempt"],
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
            if job.get("status") in IN_PROGRESS_STATUSES:
                return {
                    "state": "in_progress",
                    "mode": "full-ci",
                    "reasons": [f"CI job {name!r} is {job.get('status')}"],
                }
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
    run_head_sha = pr_report.get("run_head_sha")
    if run_head_sha and receipt.get("base_sha") != run_head_sha:
        return "failure", [
            f"PR #{pr_num}: PR report receipt base_sha differs from workflow run base commit"
        ]
    if pr_base and receipt.get("base_sha") != pr_base:
        if pr_report.get("base_ancestry_valid") is not True:
            return "failure", [
                f"PR #{pr_num}: PR report receipt base_sha differs from PR base and is not a verified ancestor"
            ]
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
    expected_run_id = pr_report.get("run_id")
    expected_attempt = int(pr_report.get("run_attempt", 1))
    if expected_run_id is not None:
        if receipt.get("run_id") != int(expected_run_id) or receipt.get("run_attempt") != expected_attempt:
            return "failure", [
                f"PR #{pr_num}: PR report receipt run_id/run_attempt does not match current run attempt"
            ]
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
        if mg.get("base_sha_pending"):
            return {
                "state": "in_progress",
                "prs_checked": [],
                "reasons": ["merge_group base_sha pending Pin Gate or merge_group event"],
            }
        if mg.get("compare_truncated"):
            return {
                "state": "failure",
                "reasons": ["merge_group commit comparison was truncated; cannot prove complete PR provenance"],
            }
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
            if pr.get("head_sha_mismatch"):
                return {
                    "state": "failure",
                    "reasons": [f"PR #{pr['number']}: live PR head_sha differs from commit included in merge_group"],
                }
            checked_numbers.append(pr["number"])
            st, reasons = _evaluate_single_pr_report(repo, pr, pr.get("pr_report"))
            all_reasons.extend(reasons)
            if priority[st] > priority[worst]:
                worst = st
        return {"state": worst, "prs_checked": checked_numbers, "reasons": all_reasons}

    return {"state": "failure", "reasons": [f"unsupported event_kind: {event_kind!r}"]}


def evaluate_gate_verdict(
    snapshot,
    *,
    previous_state=None,
    event_generation=None,
    trigger_job_status=None,
    expected_head_sha=None,
):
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
    eff_expected = expected_head_sha or snapshot.get("expected_head_sha") or ""
    if eff_expected and not SHA_RE.fullmatch(eff_expected):
        raise ValueError(f"invalid expected_head_sha: {eff_expected!r}")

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

    if snapshot.get("head_sha_drifted") or (eff_expected and head_sha != eff_expected):
        return {
            "schema": VERDICT_SCHEMA,
            "check_name": CHECK_RUN_NAME,
            "enabled": True,
            "mode": mode,
            "repository": repo,
            "event_kind": event_kind,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "expected_head_sha": eff_expected or None,
            "head_sha_drifted": True,
            "status": "skipped",
            "conclusion": None,
            "publish_allowed": False,
            "stale_generation_rejected": False,
            "reasons": [
                f"live candidate head_sha ({head_sha}) drifted from expected concurrency SHA "
                f"({eff_expected or 'unknown'}); skipping publish"
            ],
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

    pin_res = _evaluate_pin_gate(snapshot)
    pin_fast_path_satisfied = pin_res["pin_fast_path_satisfied"]
    active_trigger_job, active_trigger_reason = _evaluate_trigger_job(
        snapshot,
        trigger_job_status,
        pin_fast_path_satisfied=pin_fast_path_satisfied,
    )

    gen_state, gen_advanced, invalidated_prior = advance_generation(
        previous_state,
        snapshot,
        trigger_job_status=trigger_job_status,
        trigger_job_active=active_trigger_job,
        include_ci=not pin_fast_path_satisfied,
    )

    ci_res = _evaluate_ci_run(snapshot, pin_fast_path_satisfied=pin_fast_path_satisfied)
    report_res = _evaluate_pr_reports(snapshot)

    component_states = (pin_res["state"], ci_res["state"], report_res["state"])
    reasons = [*pin_res["reasons"], *ci_res["reasons"], *report_res["reasons"]]

    # If a required workflow's active trigger_job is queued/in_progress, force in_progress unless already failed/cancelled.
    if "failure" in component_states:
        status, conclusion = "completed", "failure"
    elif "cancelled" in component_states:
        status, conclusion = "completed", "cancelled"
    elif "in_progress" in component_states or active_trigger_job:
        status, conclusion = "in_progress", None
        if active_trigger_job and active_trigger_reason:
            reasons.append(active_trigger_reason)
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


def parse_trusted_run_title(title, *, workflow_path=None, event=None):
    """Parse anchored run-name identity strictly for trusted Pin Gate / PR report workflows."""
    if not isinstance(title, str) or not isinstance(workflow_path, str):
        return None, None, None
    spec = TRUSTED_RUN_TITLE_WORKFLOWS.get(workflow_path)
    if spec is None or event not in spec["events"]:
        return None, None, None
    if event == "pull_request_target" and spec["pr_re"] is not None:
        m_pr = spec["pr_re"].fullmatch(title)
        if m_pr:
            return "pr", int(m_pr.group(1)), m_pr.group(2)
    if event == "merge_group" and spec["mg_re"] is not None:
        m_mg = spec["mg_re"].fullmatch(title)
        if m_mg:
            return "mg", None, m_mg.group(1)
    return None, None, None


def encode_generation_state_marker(gen_state):
    raw = json.dumps(gen_state, sort_keys=True, separators=(",", ":"))
    return f"{STATE_MARKER_PREFIX}{raw}{STATE_MARKER_SUFFIX}"


def decode_generation_state_marker(text):
    if not isinstance(text, str):
        return None
    start = text.find(STATE_MARKER_PREFIX)
    if start == -1:
        return None
    body_start = start + len(STATE_MARKER_PREFIX)
    end = text.find(STATE_MARKER_SUFFIX, body_start)
    if end == -1:
        return None
    try:
        parsed = json.loads(text[body_start:end])
    except json.JSONDecodeError:
        return None
    if not isinstance(parsed, dict) or parsed.get("schema") != GENERATION_STATE_SCHEMA:
        return None
    if type(parsed.get("generation")) is not int or parsed["generation"] < 1:
        return None
    return parsed


def _list_gate_verdict_check_runs(repo, head_sha, *, api_caller=None):
    """Read all `ci / gate-verdict` check-runs for head_sha across all pages."""
    caller = api_caller or _gh_api_json
    encoded_name = CHECK_RUN_NAME.replace(" ", "%20").replace("/", "%2F")
    per_page = 100
    page = 1
    runs = []
    while True:
        data = caller(
            f"repos/{repo}/commits/{head_sha}/check-runs"
            f"?check_name={encoded_name}&per_page={per_page}&page={page}"
        )
        batch = data.get("check_runs") or []
        for cr in batch:
            if not isinstance(cr, dict) or cr.get("name") != CHECK_RUN_NAME:
                continue
            app = cr.get("app")
            if isinstance(app, dict) and app.get("slug") and app.get("slug") != "github-actions":
                continue
            runs.append(cr)
        total_count = data.get("total_count")
        if len(batch) < per_page:
            break
        if isinstance(total_count, int) and page * per_page >= total_count:
            break
        if page >= 100:
            break
        page += 1
    return runs


def _extract_best_check_run_state(check_runs, head_sha):
    best_state = None
    best_key = None
    for cr in check_runs:
        state = decode_generation_state_marker((cr.get("output") or {}).get("text"))
        if state is None or state.get("head_sha") != head_sha:
            continue
        non_success_rank = 0 if state.get("last_published_conclusion") == "success" else 1
        key = (int(state["generation"]), non_success_rank, int(cr.get("id") or 0))
        if best_key is None or key > best_key:
            best_key = key
            best_state = state
    return best_state


def load_check_run_state(repo, head_sha, *, api_caller=None):
    """Read the highest persisted generation state from existing `ci / gate-verdict` check-runs."""
    runs = _list_gate_verdict_check_runs(repo, head_sha, api_caller=api_caller)
    return _extract_best_check_run_state(runs, head_sha)


def _download_json_artifact(repo, run_id, artifact_name, filename, *, api_caller=None):
    caller = api_caller or _gh_api_json
    matches = []
    per_page = 100
    page = 1
    while True:
        listing = caller(f"repos/{repo}/actions/runs/{run_id}/artifacts?per_page={per_page}&page={page}")
        batch = listing.get("artifacts") or []
        for art in batch:
            if (
                isinstance(art, dict)
                and art.get("name") == artifact_name
                and not art.get("expired")
            ):
                matches.append(art)
        total_count = listing.get("total_count")
        if len(batch) < per_page:
            break
        if isinstance(total_count, int) and page * per_page >= total_count:
            break
        if page >= 20:
            break
        page += 1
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


def _latest_workflow_run(repo, workflow_file, head_sha, event=None, *, api_caller=None):
    caller = api_caller or _gh_api_json
    query = f"head_sha={head_sha}&per_page=50"
    if event:
        query += f"&event={event}"
    data = caller(f"repos/{repo}/actions/workflows/{workflow_file}/runs?{query}")
    runs = [r for r in data.get("workflow_runs", []) if r.get("head_sha") == head_sha]
    if not runs:
        return None
    return max(runs, key=lambda r: (int(r["id"]), int(r.get("run_attempt", 1))))


def _collect_ci_attempt_jobs(repo, run_id, current_attempt, *, api_caller=None):
    """Collect authoritative CI jobs across attempts 1..=current_attempt (B4 attempt ledger).

    Preserves untouched passing attempt-1 jobs on partial reruns while ensuring that any
    later attempt (failed, cancelled, in-progress) strictly supersedes earlier attempts.
    Duplicates within the same attempt are preserved so `_evaluate_ci_run` fails closed.
    """
    caller = api_caller or _gh_api_json
    latest_by_name = {}
    duplicates = []
    for attempt in range(1, int(current_attempt) + 1):
        resp = caller(f"repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
        seen_in_attempt = set()
        for job in resp.get("jobs", []):
            if not isinstance(job, dict) or not isinstance(job.get("name"), str):
                duplicates.append(job)
                continue
            name = job["name"]
            entry = dict(job)
            entry.setdefault("run_attempt", attempt)
            if name in seen_in_attempt:
                duplicates.append(entry)
                continue
            seen_in_attempt.add(name)
            latest_by_name[name] = entry
    return list(latest_by_name.values()) + duplicates


def _is_pin_surface_path(path):
    if not isinstance(path, str) or not path:
        return False
    for prefix in PIN_SURFACE_PATHS:
        if path == prefix or path.startswith(prefix + "/"):
            return True
    return False


def _compare_touched_pin_surface(compare):
    files = compare.get("files")
    if isinstance(files, list):
        if len(files) >= 300:
            return True
        for entry in files:
            if not isinstance(entry, dict):
                return True
            if _is_pin_surface_path(entry.get("filename")) or _is_pin_surface_path(
                entry.get("previous_filename")
            ):
                return True
        return False
    return bool(compare.get("pin_surface_changed"))


def _check_base_ancestry(
    repo,
    run_base_sha,
    target_base_sha,
    *,
    base_ref="",
    api_caller=None,
    check_pin_surface=False,
):
    """Verify whether `run_base_sha` has valid base-branch ancestry with `target_base_sha`.

    Handles both normal base-branch advancement directions on `pull_request_target`:
    1. `run_base_sha` (`M1`) is an ancestor of `target_base_sha` (`M2`): `compare/M1...M2`
       returns `status in ("ahead", "identical")`. When `check_pin_surface=True`, detects
       whether `M1..M2` modified pin, changelog, release key, or trusted policy paths.
    2. `run_base_sha` (`github.sha`, `M2`) is ahead of a lagging cached `live_pr["base"]["sha"]`
       (`M1`): `compare/M2...M1` returns `status == "behind"` (`M1` is an ancestor of `M2`).
       We additionally verify `compare/M2...{base_ref}` returns `status in ("ahead", "identical")`
       proving `M2` lies on the live base branch, and check `M2..base_ref` for pin-surface edits.
    Diverged/retargeted/unverified bases fail closed.
    """
    if not target_base_sha or run_base_sha == target_base_sha:
        return {"valid": True, "pin_surface_changed": False}
    if not SHA_RE.fullmatch(run_base_sha or "") or not SHA_RE.fullmatch(target_base_sha or ""):
        return {"valid": False, "pin_surface_changed": True}
    caller = api_caller or _gh_api_json
    try:
        compare = caller(f"repos/{repo}/compare/{run_base_sha}...{target_base_sha}")
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        return {"valid": False, "pin_surface_changed": True}
    if not isinstance(compare, dict):
        return {"valid": False, "pin_surface_changed": True}
    status = compare.get("status")
    if status in ("ahead", "identical"):
        pin_surface_changed = _compare_touched_pin_surface(compare) if check_pin_surface else False
        return {"valid": True, "pin_surface_changed": pin_surface_changed}
    if status == "behind" and compare.get("ahead_by") in (None, 0):
        normalized_ref = (base_ref or "").removeprefix("refs/heads/").strip()
        if not normalized_ref:
            return {"valid": False, "pin_surface_changed": True}
        encoded_ref = urllib.parse.quote(normalized_ref, safe="")
        try:
            ref_compare = caller(f"repos/{repo}/compare/{run_base_sha}...{encoded_ref}")
        except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
            return {"valid": False, "pin_surface_changed": True}
        if not isinstance(ref_compare, dict) or ref_compare.get("status") not in ("ahead", "identical"):
            return {"valid": False, "pin_surface_changed": True}
        pin_surface_changed = (
            _compare_touched_pin_surface(ref_compare)
            if (check_pin_surface and ref_compare.get("status") == "ahead")
            else False
        )
        return {"valid": True, "pin_surface_changed": pin_surface_changed}
    return {"valid": False, "pin_surface_changed": True}


def _normalize_pr_state(live_pr):
    raw_state = str((live_pr or {}).get("state", "open")).strip().lower()
    if raw_state == "open":
        return "OPEN"
    if raw_state == "merged" or live_pr.get("merged") is True or live_pr.get("merged_at"):
        return "MERGED"
    return "CLOSED"


def _parse_merge_queue_ref(head_ref):
    if not isinstance(head_ref, str):
        return None, None, None
    m = MERGE_QUEUE_REF_RE.fullmatch(head_ref.strip())
    if not m:
        return None, None, None
    return m.group(1), int(m.group(2)), m.group(3)


def _latest_pr_target_run(
    repo,
    workflow_file,
    *,
    pr_number,
    pr_head_sha,
    pr_base_sha,
    pr_base_ref="",
    artifact_prefix,
    artifact_file,
    check_pin_surface=False,
    api_caller=None,
    artifact_loader=None,
):
    """Find the newest `pull_request_target` run belonging specifically to `(pr_number, pr_head_sha)`.

    Under `pull_request_target`, every PR targeting the same `main` commit shares `head_sha == base_sha`,
    and `main` may advance to a newer commit while the PR remains open or enters `merge_group`.
    We therefore match strictly by trusted `display_title` (`#pr:<num>:<head_sha>`), base branch ref,
    and verified base-commit ancestry — never attributing PR B's run to PR A and never deadlocking
    when `main` fast-forwards.
    """
    caller = api_caller or _gh_api_json
    loader = artifact_loader or (lambda r, rid, name, fn: _download_json_artifact(r, rid, name, fn, api_caller=caller))
    wf_path = f".github/workflows/{workflow_file}"
    per_page = 100
    for page in range(1, 11):
        suffix = "" if page == 1 else f"&page={page}"
        data = caller(
            f"repos/{repo}/actions/workflows/{workflow_file}/runs?event=pull_request_target&per_page={per_page}{suffix}"
        )
        batch = data.get("workflow_runs") or []
        candidates = sorted(
            batch,
            key=lambda r: (int(r["id"]), int(r.get("run_attempt", 1))),
            reverse=True,
        )
        for run in candidates:
            if run.get("event") not in (None, "pull_request_target"):
                continue
            if run.get("path") and run.get("path") != wf_path:
                continue
            if pr_base_ref and run.get("head_branch") and run.get("head_branch") != pr_base_ref:
                continue
            kind, title_pr, title_head = parse_trusted_run_title(
                run.get("display_title", ""),
                workflow_path=run.get("path") or wf_path,
                event=run.get("event") or "pull_request_target",
            )
            if kind != "pr" or title_pr != pr_number or title_head != pr_head_sha:
                continue
            run_attempt = int(run.get("run_attempt", 1))
            artifact_name = f"{artifact_prefix}{run['id']}-{run_attempt}"
            anc = _check_base_ancestry(
                repo,
                run.get("head_sha") or "",
                pr_base_sha or "",
                base_ref=pr_base_ref,
                api_caller=caller,
                check_pin_surface=check_pin_surface,
            )
            receipt = (
                None
                if run.get("status") in IN_PROGRESS_STATUSES
                else loader(repo, run["id"], artifact_name, artifact_file)
            )
            return {
                "run_id": run["id"],
                "run_attempt": run_attempt,
                "status": run.get("status"),
                "conclusion": run.get("conclusion"),
                "run_head_sha": run.get("head_sha"),
                "run_head_branch": run.get("head_branch"),
                "base_ancestry_valid": anc["valid"],
                "base_advance_touched_pin_surface": anc["pin_surface_changed"],
                "receipt": receipt,
            }
        total_count = data.get("total_count")
        if len(batch) < per_page:
            break
        if isinstance(total_count, int) and page * per_page >= total_count:
            break
    return None


def _list_compare_commits(repo, base_sha, head_sha, *, api_caller=None):
    """Fetch all commits in `base_sha...head_sha`, detecting truncation fail-closed."""
    caller = api_caller or _gh_api_json
    compare = caller(f"repos/{repo}/compare/{base_sha}...{head_sha}")
    if not isinstance(compare, dict):
        return [], True
    commits = list(compare.get("commits") or [])
    total = compare.get("total_commits")
    if isinstance(total, int) and total > len(commits):
        seen = {c.get("sha") for c in commits if isinstance(c, dict)}
        for page in range(2, 11):
            extra = caller(f"repos/{repo}/compare/{base_sha}...{head_sha}?per_page=100&page={page}")
            batch = (extra.get("commits") or []) if isinstance(extra, dict) else []
            added = 0
            for item in batch:
                if isinstance(item, dict) and item.get("sha") not in seen:
                    commits.append(item)
                    seen.add(item["sha"])
                    added += 1
            if not batch or added == 0 or len(commits) >= total:
                break
        if len(commits) < total:
            return commits, True
    return commits, False


def _list_commit_pulls(repo, sha, *, api_caller=None):
    caller = api_caller or _gh_api_json
    pulls = caller(f"repos/{repo}/commits/{sha}/pulls")
    if not isinstance(pulls, list):
        return []
    result = list(pulls)
    if len(pulls) >= 100:
        seen = {item.get("number") for item in result if isinstance(item, dict)}
        for page in range(2, 11):
            batch = caller(f"repos/{repo}/commits/{sha}/pulls?per_page=100&page={page}")
            if not isinstance(batch, list) or not batch:
                break
            for item in batch:
                if isinstance(item, dict) and item.get("number") not in seen:
                    result.append(item)
                    seen.add(item.get("number"))
            if len(batch) < 100:
                break
    return result


def _resolve_merge_group_prs_graphql(repo, base_ref, base_sha, head_sha, compare_shas, *, api_caller=None):
    """Authoritative GraphQL mergeQueue fallback for squash/rebase merge queues."""
    if not base_ref or "/" not in repo:
        return None
    caller = api_caller or _gh_api_json
    owner, name = repo.split("/", 1)
    query = (
        "query($owner:String!,$name:String!,$branch:String!){"
        "repository(owner:$owner,name:$name){"
        "mergeQueue(branch:$branch){"
        "entries(first:100){nodes{position headCommit{oid} baseCommit{oid} "
        "pullRequest{number state mergedAt headRefOid baseRefName}}}"
        "}}}"
    )
    try:
        resp = caller(
            "graphql",
            method="POST",
            body={"query": query, "variables": {"owner": owner, "name": name, "branch": base_ref}},
        )
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
        return None
    if not isinstance(resp, dict) or resp.get("errors"):
        return None
    nodes = (
        (((resp.get("data") or {}).get("repository") or {}).get("mergeQueue") or {})
        .get("entries", {})
        .get("nodes")
    )
    if not isinstance(nodes, list) or not nodes:
        return None
    target_entry = None
    for node in nodes:
        if not isinstance(node, dict):
            continue
        hc = (node.get("headCommit") or {}).get("oid")
        bc = (node.get("baseCommit") or {}).get("oid")
        if hc == head_sha and bc == base_sha:
            target_entry = node
            break
    if target_entry is None or type(target_entry.get("position")) is not int:
        return None
    target_pos = target_entry["position"]
    selected = []
    for node in nodes:
        if not isinstance(node, dict):
            continue
        pos = node.get("position")
        bc = (node.get("baseCommit") or {}).get("oid")
        if type(pos) is int and pos <= target_pos and bc == base_sha:
            selected.append(node)
    selected.sort(key=lambda n: n["position"])
    if not selected or [n["position"] for n in selected] != list(range(1, target_pos + 1)):
        return None
    resolved = {}
    for node in selected:
        hc = (node.get("headCommit") or {}).get("oid")
        if hc and hc not in compare_shas:
            return None
        pr = node.get("pullRequest")
        if not isinstance(pr, dict) or type(pr.get("number")) is not int:
            return None
        pr_base_ref = pr.get("baseRefName")
        if pr_base_ref and pr_base_ref != base_ref:
            return None
        pr_state = str(pr.get("state") or "").upper()
        if pr_state == "CLOSED" and not pr.get("mergedAt"):
            return None
        pr_head_oid = pr.get("headRefOid")
        if not SHA_RE.fullmatch(pr_head_oid or ""):
            return None
        resolved[pr["number"]] = pr_head_oid
    return resolved or None


def _collect_merge_group_snapshot(
    repo,
    base_sha,
    head_sha,
    head_ref,
    *,
    base_ref="",
    fast_path_enabled=False,
    mode="shadow",
    api_caller=None,
    artifact_loader=None,
):
    caller = api_caller or _gh_api_json
    loader = artifact_loader or (lambda r, rid, pref, fn: _download_json_artifact(r, rid, pref, fn, api_caller=caller))
    target_base_ref = (base_ref or "").removeprefix("refs/heads/")
    if not target_base_ref:
        parsed_ref, _, _ = _parse_merge_queue_ref(head_ref)
        if parsed_ref:
            target_base_ref = parsed_ref

    all_commits, compare_truncated = _list_compare_commits(repo, base_sha, head_sha, api_caller=caller)
    commits_by_sha = {
        c["sha"]: c for c in all_commits if isinstance(c, dict) and isinstance(c.get("sha"), str)
    }
    compare_shas = set(commits_by_sha)

    # Strict REST provenance: keep only open/merged PRs on the target base branch whose head commit
    # is actually present in this merge_group diff, then verify every commit (including merge commits)
    # is covered by those qualified PRs.
    qualified_prs = {}  # pr_num -> {"head_sha": Optional[str], "direct_commits": set[str]}
    for commit in all_commits:
        sha = commit["sha"]
        pulls = _list_commit_pulls(repo, sha, api_caller=caller)
        for item in pulls:
            if not isinstance(item, dict) or type(item.get("number")) is not int:
                continue
            item_state = _normalize_pr_state(item)
            if item_state == "CLOSED":
                continue
            item_base_ref = (item.get("base") or {}).get("ref") or ""
            if target_base_ref and item_base_ref and item_base_ref != target_base_ref:
                continue
            item_head_sha = (item.get("head") or {}).get("sha") or ""
            if item_head_sha and item_head_sha not in compare_shas:
                continue
            entry = qualified_prs.setdefault(
                item["number"], {"head_sha": item_head_sha or None, "direct_commits": set()}
            )
            if item_head_sha and not entry["head_sha"]:
                entry["head_sha"] = item_head_sha
            entry["direct_commits"].add(sha)

    covered_shas = set()
    stack = []
    for info in qualified_prs.values():
        for sha in info["direct_commits"]:
            if sha in commits_by_sha:
                stack.append(sha)
            else:
                covered_shas.add(sha)
        head = info["head_sha"]
        if head in commits_by_sha:
            stack.append(head)
    while stack:
        cur = stack.pop()
        if cur in covered_shas:
            continue
        covered_shas.add(cur)
        for parent in commits_by_sha[cur].get("parents") or []:
            psha = parent.get("sha") if isinstance(parent, dict) else None
            if psha in commits_by_sha and psha not in covered_shas:
                stack.append(psha)

    # Spine merge commits are covered ONLY when every non-first parent is covered (and first parent
    # is base_sha or covered). Unattributed merge commits remain unmapped and fail closed.
    progress = True
    while progress:
        progress = False
        for sha, commit in commits_by_sha.items():
            if sha in covered_shas:
                continue
            parents = [
                p.get("sha") for p in (commit.get("parents") or []) if isinstance(p, dict) and p.get("sha")
            ]
            if len(parents) < 2:
                continue
            first_ok = parents[0] == base_sha or parents[0] in covered_shas
            rest_ok = all(p in covered_shas for p in parents[1:])
            if first_ok and rest_ok:
                covered_shas.add(sha)
                progress = True

    unmapped = [c["sha"] for c in all_commits if c["sha"] not in covered_shas]
    provenance_source = "rest"
    resolved_pr_heads = {num: info["head_sha"] for num, info in qualified_prs.items()}

    if unmapped and not compare_truncated and target_base_ref:
        gql_prs = _resolve_merge_group_prs_graphql(
            repo, target_base_ref, base_sha, head_sha, compare_shas, api_caller=caller
        )
        if gql_prs:
            resolved_pr_heads = gql_prs
            unmapped = []
            provenance_source = "graphql"

    included_prs = []
    for pr_num in sorted(resolved_pr_heads):
        live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
        live_head = live_pr["head"]["sha"]
        live_base_ref = (live_pr.get("base") or {}).get("ref") or target_base_ref
        expected_head = resolved_pr_heads[pr_num]
        if provenance_source == "rest" and not expected_head:
            # Minimal commits/{sha}/pulls payload lacked head.sha; require live head to be in compare.
            if live_head not in compare_shas:
                expected_head = ""
        head_sha_mismatch = bool(
            (expected_head and live_head != expected_head)
            or (provenance_source == "rest" and live_head not in compare_shas)
        )
        pr_head = expected_head or live_head
        pr_body_dig = body_sha256(live_pr.get("body") or "")
        pr_report_info = _latest_pr_target_run(
            repo,
            "pr-report.yml",
            pr_number=pr_num,
            pr_head_sha=pr_head,
            pr_base_sha=base_sha,
            pr_base_ref=live_base_ref,
            artifact_prefix=f"pr-report-receipt-{pr_num}-",
            artifact_file="pr-report-receipt.json",
            api_caller=caller,
            artifact_loader=loader,
        )
        included_prs.append({
            "number": pr_num,
            "base_sha": base_sha,
            "base_ref": live_base_ref,
            "head_sha": pr_head,
            "body_sha256": pr_body_dig,
            "state": _normalize_pr_state(live_pr),
            "head_sha_mismatch": head_sha_mismatch,
            "pr_report": pr_report_info,
        })
    ci_run_raw = _latest_workflow_run(repo, "ci.yml", head_sha, event="merge_group", api_caller=caller)
    pin_run_raw = _latest_workflow_run(repo, "pin-gate.yml", head_sha, event="merge_group", api_caller=caller)
    ci_run = None
    if ci_run_raw is not None:
        att = int(ci_run_raw.get("run_attempt", 1))
        jobs = _collect_ci_attempt_jobs(repo, ci_run_raw["id"], att, api_caller=caller)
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
        pin_att = int(pin_run_raw.get("run_attempt", 1))
        receipt = loader(
            repo,
            pin_run_raw["id"],
            f"pin-gate-receipt-mg-{pin_run_raw['id']}-{pin_att}",
            "pin-gate-receipt.json",
        )
        pin_gate = {
            "run_id": pin_run_raw["id"],
            "run_attempt": pin_att,
            "status": pin_run_raw.get("status"),
            "conclusion": pin_run_raw.get("conclusion"),
            "receipt": receipt,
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
            "base_ref": target_base_ref,
            "head_sha": head_sha,
            "head_ref": head_ref,
            "compare_truncated": compare_truncated,
            "provenance_source": provenance_source,
            "included_prs": included_prs,
            "unmapped_commits": unmapped,
        },
    }


def _collect_pull_request_snapshot(
    repo,
    pr_number,
    *,
    live_pr=None,
    fast_path_enabled=False,
    mode="shadow",
    api_caller=None,
    artifact_loader=None,
    trigger_job=None,
):
    caller = api_caller or _gh_api_json
    loader = artifact_loader or (lambda r, rid, name, fn: _download_json_artifact(r, rid, name, fn, api_caller=caller))
    if live_pr is None:
        live_pr = caller(f"repos/{repo}/pulls/{pr_number}")
    base_sha = live_pr["base"]["sha"]
    base_ref = (live_pr.get("base") or {}).get("ref") or ""
    head_sha = live_pr["head"]["sha"]
    labels = [item["name"] for item in (live_pr.get("labels") or []) if isinstance(item, dict)]
    ci_run_raw = _latest_workflow_run(repo, "ci.yml", head_sha, event="pull_request", api_caller=caller)
    ci_run = None
    if ci_run_raw is not None:
        att = int(ci_run_raw.get("run_attempt", 1))
        jobs = _collect_ci_attempt_jobs(repo, ci_run_raw["id"], att, api_caller=caller)
        ci_run = {
            "run_id": ci_run_raw["id"],
            "run_attempt": att,
            "event": ci_run_raw.get("event"),
            "head_sha": ci_run_raw.get("head_sha"),
            "status": ci_run_raw.get("status"),
            "conclusion": ci_run_raw.get("conclusion"),
            "jobs": jobs,
        }
    pin_gate = _latest_pr_target_run(
        repo,
        "pin-gate.yml",
        pr_number=live_pr["number"],
        pr_head_sha=head_sha,
        pr_base_sha=base_sha,
        pr_base_ref=base_ref,
        artifact_prefix=f"pin-gate-receipt-pr-{live_pr['number']}-",
        artifact_file="pin-gate-receipt.json",
        check_pin_surface=True,
        api_caller=caller,
        artifact_loader=loader,
    )
    pr_report = _latest_pr_target_run(
        repo,
        "pr-report.yml",
        pr_number=live_pr["number"],
        pr_head_sha=head_sha,
        pr_base_sha=base_sha,
        pr_base_ref=base_ref,
        artifact_prefix=f"pr-report-receipt-{live_pr['number']}-",
        artifact_file="pr-report-receipt.json",
        api_caller=caller,
        artifact_loader=loader,
    )
    snap = {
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
            "base_ref": base_ref,
            "head_sha": head_sha,
            "body_sha256": body_sha256(live_pr.get("body") or ""),
            "draft": bool(live_pr.get("draft", False)),
            "head_ref": live_pr["head"].get("ref", ""),
            "labels": labels,
        },
        "pr_report": pr_report,
    }
    if trigger_job is not None:
        snap["trigger_job"] = trigger_job
    return snap


def _resolve_event_target(repo, payload, *, event_name="", api_caller=None):
    """Resolve the authoritative candidate PR or merge_group target from a GitHub event payload.

    Never parses untrusted `display_title` values (such as CI commit messages / PR titles).
    Title parsing is restricted strictly to trusted `pull_request_target` / `merge_group`
    workflows (`.github/workflows/pin-gate.yml`, `.github/workflows/pr-report.yml`) with
    anchored prefixes and base/head SHA checks.
    """
    caller = api_caller or _gh_api_json

    if "merge_group" in payload and (event_name == "merge_group" or "pull_request" not in payload):
        mg = payload["merge_group"]
        head_sha = mg["head_sha"]
        base_sha = mg["base_sha"]
        if not SHA_RE.fullmatch(head_sha or "") or not SHA_RE.fullmatch(base_sha or ""):
            raise ValueError("merge_group event missing valid base_sha/head_sha")
        return {
            "kind": "merge_group",
            "base_sha": base_sha,
            "base_ref": mg.get("base_ref", ""),
            "head_sha": head_sha,
            "head_ref": mg.get("head_ref", ""),
            "trigger_job": None,
        }

    wf_job = payload.get("workflow_job") if isinstance(payload.get("workflow_job"), dict) else None
    wf_run = payload.get("workflow_run") if isinstance(payload.get("workflow_run"), dict) else None
    if wf_run is None and wf_job is not None:
        run_id = wf_job.get("run_id")
        if run_id is not None:
            wf_run = caller(f"repos/{repo}/actions/runs/{run_id}")

    if isinstance(wf_run, dict):
        run_event = wf_run.get("event", "")
        wf_path = wf_run.get("path", "")
        wf_head_sha = wf_run.get("head_sha") or ""
        trigger_job = None
        if wf_job is not None:
            trigger_job = {
                "workflow_path": wf_path,
                "workflow_name": wf_job.get("workflow_name") or wf_run.get("name") or "",
                "run_id": int(wf_run["id"]) if wf_run.get("id") is not None else int(wf_job["run_id"]),
                "run_attempt": int(wf_job.get("run_attempt") or wf_run.get("run_attempt") or 1),
                "status": wf_job.get("status"),
                "event": run_event,
                "head_sha": wf_head_sha,
            }
        else:
            run_status = wf_run.get("status")
            action = payload.get("action")
            effective_run_status = (
                run_status
                if run_status in IN_PROGRESS_STATUSES
                else (action if action in IN_PROGRESS_STATUSES else None)
            )
            if effective_run_status in IN_PROGRESS_STATUSES and wf_run.get("id") is not None:
                trigger_job = {
                    "workflow_path": wf_path,
                    "workflow_name": wf_run.get("name") or "",
                    "run_id": int(wf_run["id"]),
                    "run_attempt": int(wf_run.get("run_attempt") or 1),
                    "status": effective_run_status,
                    "event": run_event,
                    "head_sha": wf_head_sha,
                }

        if run_event == "merge_group":
            if wf_path and wf_path not in MERGE_GROUP_WORKFLOW_PATHS:
                raise ValueError(f"untrusted merge_group workflow path: {wf_path!r}")
            if not SHA_RE.fullmatch(wf_head_sha):
                raise ValueError("merge_group workflow_run missing valid head_sha")
            if wf_path == ".github/workflows/pin-gate.yml":
                kind, _, title_head = parse_trusted_run_title(
                    wf_run.get("display_title", ""),
                    workflow_path=wf_path,
                    event=run_event,
                )
                if kind == "mg" and title_head != wf_head_sha:
                    raise ValueError("Pin Gate merge_group title head_sha does not match workflow_run head_sha")
            return {
                "kind": "merge_group",
                "base_sha": None,
                "base_ref": "",
                "head_sha": wf_head_sha,
                "head_ref": wf_run.get("head_branch", ""),
                "trigger_job": trigger_job,
            }

        if run_event == "pull_request_target":
            if wf_path not in TRUSTED_RUN_TITLE_WORKFLOWS:
                raise ValueError(f"untrusted pull_request_target workflow path: {wf_path!r}")
            if not SHA_RE.fullmatch(wf_head_sha):
                raise ValueError("pull_request_target workflow_run missing valid base head_sha")
            kind, title_pr, title_head = parse_trusted_run_title(
                wf_run.get("display_title", ""),
                workflow_path=wf_path,
                event=run_event,
            )
            if kind == "pr" and title_pr is not None:
                if trigger_job is not None:
                    trigger_job["pr_number"] = title_pr
                    trigger_job["target_head_sha"] = title_head
                    trigger_job["target_base_sha"] = wf_head_sha
                live_pr = caller(f"repos/{repo}/pulls/{title_pr}")
                return {
                    "kind": "pull_request",
                    "pr_number": title_pr,
                    "live_pr": live_pr,
                    "head_sha": live_pr["head"]["sha"],
                    "trigger_job": trigger_job,
                }
            prs = wf_run.get("pull_requests") or []
            for item in prs:
                if not isinstance(item, dict) or item.get("number") is None:
                    continue
                item_base = (item.get("base") or {}).get("sha")
                if item_base and item_base != wf_head_sha:
                    continue
                pr_num = int(item["number"])
                if trigger_job is not None:
                    trigger_job["pr_number"] = pr_num
                    trigger_job["target_base_sha"] = wf_head_sha
                    if (item.get("head") or {}).get("sha"):
                        trigger_job["target_head_sha"] = item["head"]["sha"]
                live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
                return {
                    "kind": "pull_request",
                    "pr_number": pr_num,
                    "live_pr": live_pr,
                    "head_sha": live_pr["head"]["sha"],
                    "trigger_job": trigger_job,
                }
            raise ValueError("cannot determine pull_request from trusted pull_request_target workflow_run")

        if run_event == "pull_request":
            if not SHA_RE.fullmatch(wf_head_sha):
                raise ValueError("pull_request workflow_run missing valid head_sha")
            prs = [p for p in (wf_run.get("pull_requests") or []) if isinstance(p, dict) and p.get("number") is not None]
            matched_pr = None
            for item in prs:
                item_head = (item.get("head") or {}).get("sha")
                if item_head == wf_head_sha:
                    matched_pr = item
                    break
            if matched_pr is None and prs:
                matched_pr = prs[0]
            if matched_pr is not None:
                pr_num = int(matched_pr["number"])
                live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
                return {
                    "kind": "pull_request",
                    "pr_number": pr_num,
                    "live_pr": live_pr,
                    "head_sha": live_pr["head"]["sha"],
                    "trigger_job": trigger_job,
                }
            pulls = caller(f"repos/{repo}/commits/{wf_head_sha}/pulls")
            # Prefer open PRs whose head matches wf_head_sha before falling back.
            ordered_pulls = sorted(
                [p for p in (pulls or []) if isinstance(p, dict) and p.get("number") is not None],
                key=lambda p: (
                    0 if str(p.get("state", "open")).lower() == "open" else 1,
                    0 if (p.get("head") or {}).get("sha") == wf_head_sha else 1,
                ),
            )
            for item in ordered_pulls:
                item_head = (item.get("head") or {}).get("sha")
                if item_head and item_head != wf_head_sha:
                    continue
                pr_num = int(item["number"])
                live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
                return {
                    "kind": "pull_request",
                    "pr_number": pr_num,
                    "live_pr": live_pr,
                    "head_sha": live_pr["head"]["sha"],
                    "trigger_job": trigger_job,
                }
            if ordered_pulls:
                pr_num = int(ordered_pulls[0]["number"])
                live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
                return {
                    "kind": "pull_request",
                    "pr_number": pr_num,
                    "live_pr": live_pr,
                    "head_sha": live_pr["head"]["sha"],
                    "trigger_job": trigger_job,
                }
            raise ValueError("cannot determine pull_request from pull_request workflow_run")

        raise ValueError(f"unsupported workflow_run event for gate-verdict: {run_event!r}")

    pr_payload = payload.get("pull_request")
    if isinstance(pr_payload, dict) and pr_payload.get("number") is not None:
        pr_num = int(pr_payload["number"])
        live_pr = caller(f"repos/{repo}/pulls/{pr_num}")
        return {
            "kind": "pull_request",
            "pr_number": pr_num,
            "live_pr": live_pr,
            "head_sha": live_pr["head"]["sha"],
            "trigger_job": None,
        }
    raise ValueError("cannot determine pull_request or merge_group from event payload")


def resolve_candidate_sha(repo, event_path, *, event_name="", api_caller=None):
    """Resolve the canonical candidate head_sha for concurrency serialization."""
    payload = json.loads(Path(event_path).read_bytes().decode("utf-8"))
    target = _resolve_event_target(repo, payload, event_name=event_name, api_caller=api_caller)
    head_sha = target["head_sha"]
    if not SHA_RE.fullmatch(head_sha or ""):
        raise ValueError(f"resolved invalid candidate head_sha: {head_sha!r}")
    return head_sha


def collect_live_snapshot(
    repo,
    event_path,
    *,
    event_name="",
    fast_path_enabled=False,
    mode="shadow",
    expected_head_sha=None,
    api_caller=None,
    artifact_loader=None,
):
    caller = api_caller or _gh_api_json
    loader = artifact_loader or (lambda r, rid, name, fn: _download_json_artifact(r, rid, name, fn, api_caller=caller))
    if expected_head_sha and not SHA_RE.fullmatch(expected_head_sha):
        raise ValueError(f"invalid expected_head_sha: {expected_head_sha!r}")
    payload = json.loads(Path(event_path).read_bytes().decode("utf-8"))
    target = _resolve_event_target(repo, payload, event_name=event_name, api_caller=caller)

    if expected_head_sha and target["head_sha"] != expected_head_sha:
        return {
            "repository": repo,
            "event_kind": target["kind"],
            "base_sha": target.get("base_sha") or ((target.get("live_pr") or {}).get("base") or {}).get("sha") or "",
            "head_sha": target["head_sha"],
            "expected_head_sha": expected_head_sha,
            "head_sha_drifted": True,
            "mode": mode,
            "fast_path_enabled": fast_path_enabled,
        }

    if target["kind"] == "merge_group":
        mg_head = target["head_sha"]
        head_ref = target.get("head_ref", "")
        base_ref = target.get("base_ref", "")
        base_sha = target["base_sha"]
        pin_run = None
        if not base_sha:
            pin_run = _latest_workflow_run(repo, "pin-gate.yml", mg_head, event="merge_group", api_caller=caller)
            if pin_run is not None:
                pin_att = int(pin_run.get("run_attempt", 1))
                rec = loader(
                    repo,
                    pin_run["id"],
                    f"pin-gate-receipt-mg-{pin_run['id']}-{pin_att}",
                    "pin-gate-receipt.json",
                )
                if isinstance(rec, dict) and SHA_RE.fullmatch(rec.get("base_sha") or ""):
                    base_sha = rec["base_sha"]
        if not base_sha:
            try:
                prev_cr = load_check_run_state(repo, mg_head, api_caller=caller)
            except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError):
                prev_cr = None
            if (
                isinstance(prev_cr, dict)
                and prev_cr.get("event_kind") == "merge_group"
                and SHA_RE.fullmatch(prev_cr.get("base_sha") or "")
            ):
                base_sha = prev_cr["base_sha"]
                if not head_ref and prev_cr.get("head_ref"):
                    head_ref = prev_cr["head_ref"]
                if not base_ref and prev_cr.get("base_ref"):
                    base_ref = prev_cr["base_ref"]
        if not base_sha:
            parsed_ref, _, cand_base = _parse_merge_queue_ref(head_ref)
            if cand_base:
                anc = _check_base_ancestry(repo, cand_base, mg_head, api_caller=caller)
                if anc["valid"]:
                    base_sha = cand_base
                    if not base_ref and parsed_ref:
                        base_ref = parsed_ref
        if not base_sha:
            # Never guess parents[0] on a merge_group (drops earlier PRs in a multi-PR batch).
            # If Pin Gate has not completed yet, stay in_progress; if completed without receipt, fail closed.
            if pin_run is None or pin_run.get("status") in IN_PROGRESS_STATUSES:
                ci_run_raw = _latest_workflow_run(repo, "ci.yml", mg_head, event="merge_group", api_caller=caller)
                ci_run = None
                if ci_run_raw is not None:
                    att = int(ci_run_raw.get("run_attempt", 1))
                    jobs = _collect_ci_attempt_jobs(repo, ci_run_raw["id"], att, api_caller=caller)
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
                if pin_run is not None:
                    pin_gate = {
                        "run_id": pin_run["id"],
                        "run_attempt": int(pin_run.get("run_attempt", 1)),
                        "status": pin_run.get("status"),
                        "conclusion": pin_run.get("conclusion"),
                        "receipt": None,
                    }
                snap = {
                    "repository": repo,
                    "event_kind": "merge_group",
                    "base_sha": "",
                    "head_sha": mg_head,
                    "mode": mode,
                    "fast_path_enabled": fast_path_enabled,
                    "pin_gate": pin_gate,
                    "ci_run": ci_run,
                    "merge_group": {
                        "base_sha": "",
                        "base_ref": base_ref,
                        "head_sha": mg_head,
                        "head_ref": head_ref,
                        "base_sha_pending": True,
                        "included_prs": [],
                        "unmapped_commits": [],
                    },
                }
                if target.get("trigger_job") is not None:
                    snap["trigger_job"] = target["trigger_job"]
                return snap
            raise ValueError("cannot determine authoritative merge_group base_sha from workflow run")
        snap = _collect_merge_group_snapshot(
            repo,
            base_sha,
            mg_head,
            head_ref,
            base_ref=base_ref,
            fast_path_enabled=fast_path_enabled,
            mode=mode,
            api_caller=caller,
            artifact_loader=loader,
        )
        if target.get("trigger_job") is not None:
            snap["trigger_job"] = target["trigger_job"]
        return snap

    return _collect_pull_request_snapshot(
        repo,
        target["pr_number"],
        live_pr=target.get("live_pr"),
        fast_path_enabled=fast_path_enabled,
        mode=mode,
        api_caller=caller,
        artifact_loader=loader,
        trigger_job=target.get("trigger_job"),
    )


def _is_managed_check_run(cr):
    if not isinstance(cr, dict) or type(cr.get("id")) is not int or cr["id"] < 1:
        return False
    ext = cr.get("external_id") or ""
    if isinstance(ext, str) and ext.startswith("af-gate-verdict:"):
        return True
    return decode_generation_state_marker((cr.get("output") or {}).get("text")) is not None


def _select_patchable_check_run(check_runs, target_status):
    """Select an existing managed `ci / gate-verdict` check-run eligible for PATCH.

    GitHub Checks API permits PATCHing an active (`status != "completed"`) check-run to
    `in_progress` or `completed`, and a `completed` check-run to `completed`. Moving a
    `completed` check-run back to `in_progress` requires creating a new check-run via POST.
    """
    managed = [cr for cr in check_runs if _is_managed_check_run(cr)]
    if not managed:
        return None
    active = [cr for cr in managed if cr.get("status") != "completed"]
    if active:
        return max(active, key=lambda cr: cr["id"])
    if target_status == "completed":
        return max(managed, key=lambda cr: cr["id"])
    return None


def _extra_active_managed_check_runs(check_runs, selected_id):
    """Return any extra active managed `ci / gate-verdict` check-runs beyond `selected_id`."""
    return sorted(
        [
            cr
            for cr in check_runs
            if _is_managed_check_run(cr)
            and cr.get("status") != "completed"
            and cr["id"] != selected_id
        ],
        key=lambda cr: cr["id"],
    )


def publish_check_run(
    repo,
    verdict,
    *,
    gen_state=None,
    previous_state=None,
    dry_run=False,
    recheck_live_generation=False,
    api_caller=None,
):
    """Publish `ci / gate-verdict` via GitHub Checks API (no-op if disabled, drifted, or stale)."""
    if verdict.get("head_sha_drifted"):
        return {"published": False, "reason": "head_sha_drifted"}
    if not verdict.get("enabled") or not verdict.get("publish_allowed"):
        return {"published": False, "reason": "disabled_or_fenced"}
    caller = api_caller or _gh_api_json
    gen = verdict.get("generation")
    existing_runs = []
    if not dry_run:
        existing_runs = _list_gate_verdict_check_runs(repo, verdict["head_sha"], api_caller=caller)
        if recheck_live_generation and gen is not None:
            live_state = _extract_best_check_run_state(existing_runs, verdict["head_sha"])
            if live_state is not None:
                live_gen = int(live_state["generation"])
                if live_gen > int(gen):
                    return {
                        "published": False,
                        "reason": "stale_generation_on_recheck",
                        "stale_generation_rejected": True,
                        "live_generation": live_gen,
                        "event_generation": int(gen),
                    }
                if live_gen == int(gen):
                    if verdict.get("conclusion") == "success":
                        equal_gen_race = (
                            bool(verdict.get("generation_advanced"))
                            or (previous_state is not None and live_state != previous_state)
                            or (
                                previous_state is None
                                and live_state.get("last_published_conclusion") != "success"
                            )
                        )
                        if equal_gen_race:
                            return {
                                "published": False,
                                "reason": "equal_generation_race_on_recheck",
                                "stale_generation_rejected": True,
                                "live_generation": live_gen,
                                "event_generation": int(gen),
                            }
                    elif (
                        verdict.get("status") == "in_progress"
                        and verdict.get("generation_advanced")
                        and live_state.get("last_published_status") == "completed"
                        and live_state.get("last_published_conclusion") in (FAILURE_CONCLUSIONS | {"cancelled"})
                    ):
                        return {
                            "published": False,
                            "reason": "equal_generation_race_on_recheck",
                            "stale_generation_rejected": True,
                            "live_generation": live_gen,
                            "event_generation": int(gen),
                        }
    summary_text = verdict["summary"] + ("\n\n- " + "\n- ".join(verdict["reasons"]) if verdict["reasons"] else "")
    output = {
        "title": verdict["summary"][:255],
        "summary": summary_text,
    }
    if isinstance(gen_state, dict):
        output["text"] = encode_generation_state_marker(gen_state)
    payload = {
        "name": CHECK_RUN_NAME,
        "head_sha": verdict["head_sha"],
        "status": verdict["status"],
        "output": output,
    }
    if gen is not None:
        payload["external_id"] = f"af-gate-verdict:gen:{gen}"
    if verdict["status"] == "completed" and verdict.get("conclusion") is not None:
        payload["conclusion"] = verdict["conclusion"]
    if dry_run:
        return {"published": False, "dry_run": True, "payload": payload}
    patch_target = _select_patchable_check_run(existing_runs, verdict["status"])
    if patch_target is not None:
        patch_body = {k: v for k, v in payload.items() if k != "head_sha"}
        response = caller(
            f"repos/{repo}/check-runs/{patch_target['id']}",
            method="PATCH",
            body=patch_body,
        )
        reconciled_ids = []
        extra_active = _extra_active_managed_check_runs(existing_runs, patch_target["id"])
        for extra in extra_active:
            if verdict["status"] == "completed" and verdict.get("conclusion") is not None:
                reconcile_body = patch_body
            else:
                reconcile_output = {
                    "title": f"Superseded duplicate {CHECK_RUN_NAME} check-run",
                    "summary": f"Superseded by active {CHECK_RUN_NAME} check-run #{patch_target['id']}.",
                }
                if isinstance(gen_state, dict):
                    reconcile_output["text"] = encode_generation_state_marker(gen_state)
                reconcile_body = {
                    "name": CHECK_RUN_NAME,
                    "status": "completed",
                    "conclusion": "neutral",
                    "output": reconcile_output,
                }
                if gen is not None:
                    reconcile_body["external_id"] = f"af-gate-verdict:gen:{gen}"
            caller(
                f"repos/{repo}/check-runs/{extra['id']}",
                method="PATCH",
                body=reconcile_body,
            )
            reconciled_ids.append(extra["id"])
        result = {
            "published": True,
            "method": "PATCH",
            "check_run_id": response.get("id", patch_target["id"]),
            "payload": patch_body,
        }
        if reconciled_ids:
            result["reconciled_check_run_ids"] = reconciled_ids
        return result
    response = caller(f"repos/{repo}/check-runs", method="POST", body=payload)
    return {
        "published": True,
        "method": "POST",
        "check_run_id": response.get("id"),
        "payload": payload,
    }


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
        p.add_argument(
            "--expected-head-sha",
            default="",
            help="expected candidate head SHA serialized by the concurrency group; no-op if live target drifted",
        )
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

    res_sha = sub.add_parser("resolve-sha")
    res_sha.add_argument("--event", required=True, help="path to GitHub event payload JSON")
    res_sha.add_argument("--event-name", default="", help="GitHub event name")
    res_sha.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""), help="GitHub OWNER/REPO")

    args = parser.parse_args(argv)

    if args.command == "resolve-sha":
        if not args.repo:
            raise ValueError("resolve-sha requires --repo or GITHUB_REPOSITORY")
        sys.stdout.write(resolve_candidate_sha(args.repo, args.event, event_name=args.event_name) + "\n")
        return 0

    if args.command == "pr-report-receipt":
        digest = args.body_sha256
        if digest is None:
            if args.body_file is None:
                raise ValueError("pr-report-receipt requires --body-file or --body-sha256")
            digest = body_sha256(Path(args.body_file).read_bytes().decode("utf-8"))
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
    expected_head_sha = (args.expected_head_sha or "").strip() or None
    if expected_head_sha and not SHA_RE.fullmatch(expected_head_sha):
        raise ValueError(f"invalid --expected-head-sha: {expected_head_sha!r}")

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
            args.repo,
            args.event,
            event_name=args.event_name,
            fast_path_enabled=fast_path,
            mode=mode,
            expected_head_sha=expected_head_sha,
        )
    else:
        raise ValueError("specify either --snapshot or --event")

    previous_state = None
    state_path = Path(args.state_file) if args.state_file else None
    target_repo = args.repo or snapshot.get("repository", "")
    drifted = bool(
        snapshot.get("head_sha_drifted")
        or (expected_head_sha and snapshot.get("head_sha") != expected_head_sha)
    )
    if state_path and state_path.exists():
        previous_state = json.loads(state_path.read_text(encoding="utf-8"))
    elif (
        not drifted
        and args.command == "publish"
        and not args.dry_run
        and args.event
        and target_repo
        and mode != "disabled"
    ):
        previous_state = load_check_run_state(target_repo, snapshot["head_sha"])

    verdict, new_state = evaluate_gate_verdict(
        snapshot,
        previous_state=previous_state,
        event_generation=args.event_generation,
        trigger_job_status=args.trigger_job_status,
        expected_head_sha=expected_head_sha,
    )
    if state_path and new_state is not None and not verdict.get("head_sha_drifted"):
        state_path.parent.mkdir(parents=True, exist_ok=True)
        state_path.write_text(json.dumps(new_state, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    publish_result = None
    if args.command == "publish":
        publish_result = publish_check_run(
            target_repo,
            verdict,
            gen_state=new_state,
            previous_state=previous_state,
            dry_run=args.dry_run,
            recheck_live_generation=bool(args.event and not args.dry_run),
        )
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
