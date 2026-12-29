#!/usr/bin/env python3
"""
AFL Golden E2E Test Harness (Internal to authors and CI; Mac & Linux)

Safety guarantees:
- Never creates or modifies credentials, /etc/af/host-admission.toml, or security/network settings.
- Never pushes to Git remotes, opens PRs, or merges PRs.
- Fails closed on empty/malformed JSON, schema drift, nonzero exit codes, suite errors,
  file/digest identity mismatches, missing or duplicate (file, case, seed) pairs,
  wrong outcomes, unexpected writes, or missing recovery reconciliation evidence.
- Supports:
  1. --mode offline: fixture validation, af lang check, compile, scaffold-mocks probe,
     and af lang test (--faults --seed 1..N) across all 5 golden AFL scripts and
     companion .afl.sim.json suites.
  2. --mode live-admission-probe: read-only probe of af lang pin against the machine's existing
     host admission configuration (using a disposable temp directory).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any


EXPECTED_DIAGNOSTICS_SCHEMA = "afl/diagnostics@1"
EXPECTED_COMPILATION_SCHEMA = "afl/compilation@6"
EXPECTED_SOURCEMAP_SCHEMA = "afl/sourcemap@1"
EXPECTED_SUITE_SCHEMA = "afl/sim-suite@2"
EXPECTED_SIM_REPORT_SCHEMA = "afl/sim-test-report@2"
EXPECTED_MOCKS_MODE = "strict"
EXPECTED_COST_MODE = "pinned_ceilings"

VALID_STATUSES = frozenset({"succeeded", "cancelled", "escalated", "failed"})
DENIAL_OR_ESCALATION_STATUSES = frozenset({"cancelled", "escalated", "failed"})
VALID_REASONS = frozenset(
    {
        "decide_expired",
        "decide_expired_short_quorum",
        "decide_excluded_and_expired",
        "decide_unsatisfiable_escalated",
        "max_quarantine_exceeded",
        "monitor_exhausted",
    }
)

REPORT_TOP_KEYS = frozenset(
    {
        "schema",
        "cost_mode",
        "paid_budget_verified",
        "faults",
        "seed_start",
        "seed_end",
        "passed",
        "failed",
        "suites",
    }
)
SUITE_REPORT_KEYS = frozenset({"file", "ir_digest", "error", "cases"})
CASE_REPORT_KEYS = frozenset(
    {
        "name",
        "seed",
        "passed",
        "status",
        "reason",
        "error_code",
        "detail",
        "outputs",
        "counts",
        "cost",
        "boot_ms",
        "utc_ms",
        "active_ms",
        "audited_dropped_signers",
        "valid_quorum_count",
        "events",
        "failures",
    }
)
COUNT_FIELDS = (
    "effect_calls",
    "remote_mutations",
    "receipts_consumed",
    "agent_attempts",
    "fault_reconciliations",
)
COUNT_KEYS = frozenset(COUNT_FIELDS)
COST_KEYS = frozenset(
    {"paid_budget_verified", "settled_ceiling_usd", "outstanding_ceiling_usd"}
)
EVENT_KEYS = frozenset({"sequence", "boot_ms", "step", "kind"})

SHA256_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
DECIMAL_USD_RE = re.compile(r"^(0|[1-9][0-9]*)(\.[0-9]{0,17}[1-9])?$")
AF_VERSION_RE = re.compile(r"^af\s+\S+")

RECOVERY_SCENARIO_ID = "05-dev-issue-to-pr"
RECOVERY_CASE_NAME = "repairs_once_passes_antigravity_eval_and_opens_pr"
RECOVERY_SEED = 8


@dataclass(frozen=True)
class GoldenScenario:
    id: str
    afl: str
    sim: str
    policy: str
    title: str
    expected_cases: int
    expected_remote_mutations_on_success: int


@dataclass(frozen=True)
class ExpectedCase:
    name: str
    status: str
    reason: str | None
    error_code: str | None
    outputs: dict[str, Any]


@dataclass(frozen=True)
class ExpectedSuite:
    scenario_id: str
    afl_file: str
    sim_file: str
    schema: str
    mocks_mode: str
    fixture_sha256: str
    workflow_sha256: str
    cases: tuple[ExpectedCase, ...]


SCENARIOS: tuple[GoldenScenario, ...] = (
    GoldenScenario(
        id="01-parallel-research",
        afl="01-parallel-research.afl",
        sim="01-parallel-research.afl.sim.json",
        policy="afl-policy.toml",
        title="Live Parallel Research over AFactory Codebase",
        expected_cases=3,
        expected_remote_mutations_on_success=0,
    ),
    GoldenScenario(
        id="02-stateful-investigation",
        afl="02-stateful-investigation.afl",
        sim="02-stateful-investigation.afl.sim.json",
        policy="02-stateful-investigation.policy.toml",
        title="Live Stateful Investigation (KeyValue + CAS + EventLog)",
        expected_cases=1,
        expected_remote_mutations_on_success=0,
    ),
    GoldenScenario(
        id="03-step-value-audit",
        afl="03-step-value-audit.afl",
        sim="03-step-value-audit.afl.sim.json",
        policy="afl-policy.toml",
        title="Structured Step Value Audit (for_each + tuples + fold)",
        expected_cases=2,
        expected_remote_mutations_on_success=0,
    ),
    GoldenScenario(
        id="04-pr-review-gate",
        afl="04-pr-review-gate.afl",
        sim="04-pr-review-gate.afl.sim.json",
        policy="afl-policy.toml",
        title="Diverse Multi-Provider PR Review Gate",
        expected_cases=2,
        expected_remote_mutations_on_success=0,
    ),
    GoldenScenario(
        id="05-dev-issue-to-pr",
        afl="05-dev-issue-to-pr.afl",
        sim="05-dev-issue-to-pr.afl.sim.json",
        policy="05-dev-issue-to-pr.policy.toml",
        title="End-to-End Simple Issue -> Green GitHub PR",
        expected_cases=3,
        expected_remote_mutations_on_success=1,
    ),
)


def _is_strict_int(value: Any) -> bool:
    return type(value) is int


def _is_nonneg_int(value: Any) -> bool:
    return type(value) is int and value >= 0


def _is_sha256_digest(value: Any) -> bool:
    return isinstance(value, str) and bool(SHA256_RE.match(value))


def _strict_json_equal(actual: Any, expected: Any) -> bool:
    """Compare JSON values with strict type distinction (bool != int/float)."""
    if type(actual) is bool or type(expected) is bool:
        return type(actual) is type(expected) and actual == expected
    if type(actual) is dict and type(expected) is dict:
        if actual.keys() != expected.keys():
            return False
        return all(_strict_json_equal(actual[k], expected[k]) for k in expected)
    if type(actual) is list and type(expected) is list:
        if len(actual) != len(expected):
            return False
        return all(_strict_json_equal(a, b) for a, b in zip(actual, expected))
    if type(actual) is not type(expected):
        return False
    return actual == expected


def _reject_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    obj: dict[str, Any] = {}
    for key, val in pairs:
        if key in obj:
            raise ValueError(f"duplicate JSON object key {key!r}")
        obj[key] = val
    return obj


def _reject_nonfinite_constant(token: str) -> Any:
    raise ValueError(f"non-finite JSON constant {token!r}")


def parse_json_strict(raw: str, label: str) -> Any:
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError(f"{label}: empty JSON output")
    try:
        return json.loads(
            raw,
            object_pairs_hook=_reject_duplicate_keys,
            parse_constant=_reject_nonfinite_constant,
        )
    except ValueError as exc:
        raise ValueError(f"{label}: malformed JSON: {exc}") from exc


def sha256_bytes(data: bytes) -> str:
    return f"sha256:{hashlib.sha256(data).hexdigest()}"


def _read_regular_bytes(path: Path) -> bytes:
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular file: {path}")
    return path.read_bytes()


def load_expected_suite(
    suite_dir: Path, sc: GoldenScenario, seeds: int
) -> tuple[ExpectedSuite | None, dict[str, Any]]:
    """Derive expected cases and contract identity directly from the fixture files."""
    summary: dict[str, Any] = {
        "passed": False,
        "schema": None,
        "mocks_mode": None,
        "scenario": None,
        "fixture_sha256": None,
        "workflow_sha256": None,
        "expected_cases": [],
        "expected_case_count": 0,
        "expected_unique_passes": 0,
        "error": None,
    }
    try:
        afl_bytes = _read_regular_bytes(suite_dir / sc.afl)
        sim_bytes = _read_regular_bytes(suite_dir / sc.sim)
        _read_regular_bytes(suite_dir / sc.policy)
        _read_regular_bytes(suite_dir / "afl.env.toml")
        workflow_sha256 = sha256_bytes(afl_bytes)
        fixture_sha256 = sha256_bytes(sim_bytes)
        summary["workflow_sha256"] = workflow_sha256
        summary["fixture_sha256"] = fixture_sha256

        payload = parse_json_strict(sim_bytes.decode("utf-8"), f"fixture {sc.sim}")
        if not isinstance(payload, dict):
            raise ValueError(f"fixture {sc.sim}: top-level JSON must be an object")

        schema = payload.get("schema")
        mocks_mode = payload.get("mocks_mode")
        scenario_file = payload.get("scenario")
        summary["schema"] = schema
        summary["mocks_mode"] = mocks_mode
        summary["scenario"] = scenario_file

        if schema != EXPECTED_SUITE_SCHEMA:
            raise ValueError(
                f"fixture {sc.sim}: expected schema {EXPECTED_SUITE_SCHEMA!r}, got {schema!r}"
            )
        if scenario_file != sc.afl:
            raise ValueError(
                f"fixture {sc.sim}: expected scenario {sc.afl!r}, got {scenario_file!r}"
            )
        if mocks_mode != EXPECTED_MOCKS_MODE:
            raise ValueError(
                f"fixture {sc.sim}: expected mocks_mode {EXPECTED_MOCKS_MODE!r}, got {mocks_mode!r}"
            )
        if not isinstance(payload.get("policy"), dict):
            raise ValueError(f"fixture {sc.sim}: missing or non-object policy")
        if not isinstance(payload.get("trust"), dict):
            raise ValueError(f"fixture {sc.sim}: missing or non-object trust")

        raw_cases = payload.get("cases")
        if not isinstance(raw_cases, list) or not raw_cases:
            raise ValueError(f"fixture {sc.sim}: cases must be a non-empty array")

        expected_cases: list[ExpectedCase] = []
        seen_names: set[str] = set()
        for idx, item in enumerate(raw_cases):
            if not isinstance(item, dict):
                raise ValueError(f"fixture {sc.sim}: cases[{idx}] must be an object")
            name = item.get("name")
            if not isinstance(name, str) or not name:
                raise ValueError(f"fixture {sc.sim}: cases[{idx}].name must be a non-empty string")
            if name in seen_names:
                raise ValueError(f"fixture {sc.sim}: duplicate fixture case name {name!r}")
            seen_names.add(name)

            expect = item.get("expect")
            if not isinstance(expect, dict):
                raise ValueError(f"fixture {sc.sim}: case {name!r} missing expect object")
            status = expect.get("status")
            if not isinstance(status, str) or status not in VALID_STATUSES:
                raise ValueError(
                    f"fixture {sc.sim}: case {name!r} invalid expect.status {status!r}"
                )
            reason = expect.get("reason")
            if reason is not None and (not isinstance(reason, str) or reason not in VALID_REASONS):
                raise ValueError(
                    f"fixture {sc.sim}: case {name!r} invalid expect.reason {reason!r}"
                )
            error_code = expect.get("error_code")
            if error_code is not None and (not isinstance(error_code, str) or not error_code):
                raise ValueError(
                    f"fixture {sc.sim}: case {name!r} invalid expect.error_code {error_code!r}"
                )
            outputs = expect.get("outputs", {})
            if not isinstance(outputs, dict):
                raise ValueError(
                    f"fixture {sc.sim}: case {name!r} expect.outputs must be an object"
                )
            expected_cases.append(
                ExpectedCase(
                    name=name,
                    status=status,
                    reason=reason,
                    error_code=error_code,
                    outputs=outputs,
                )
            )

        summary["expected_cases"] = [c.name for c in expected_cases]
        summary["expected_case_count"] = len(expected_cases)
        summary["expected_unique_passes"] = len(expected_cases) * seeds

        if len(expected_cases) != sc.expected_cases:
            raise ValueError(
                f"fixture {sc.sim}: expected {sc.expected_cases} cases, found {len(expected_cases)}"
            )

        summary["passed"] = True
        return (
            ExpectedSuite(
                scenario_id=sc.id,
                afl_file=sc.afl,
                sim_file=sc.sim,
                schema=schema,
                mocks_mode=mocks_mode,
                fixture_sha256=fixture_sha256,
                workflow_sha256=workflow_sha256,
                cases=tuple(expected_cases),
            ),
            summary,
        )
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        summary["error"] = str(exc)
        return None, summary


def run_cmd(cmd: list[str], cwd: Path, timeout: int = 120) -> dict[str, Any]:
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return {
            "cmd": cmd,
            "exit_code": proc.returncode,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": proc.stdout,
            "stderr": proc.stderr,
        }
    except subprocess.TimeoutExpired as exc:
        return {
            "cmd": cmd,
            "exit_code": 124,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": (exc.stdout or "") if isinstance(exc.stdout, str) else "",
            "stderr": f"timeout after {timeout}s",
        }


def validate_version(cmd_res: dict[str, Any]) -> tuple[bool, str, str | None]:
    exit_code = cmd_res.get("exit_code")
    stdout = (cmd_res.get("stdout") or "").strip()
    if exit_code != 0:
        detail = (cmd_res.get("stderr") or stdout or "nonzero exit").strip()[:300]
        return False, stdout, f"af --version exited {exit_code}: {detail}"
    if not stdout:
        return False, "", "af --version returned empty stdout"
    first_line = stdout.splitlines()[0].strip()
    if not AF_VERSION_RE.match(first_line):
        return False, first_line, f"af --version returned unexpected output: {first_line!r}"
    return True, first_line, None


def validate_check_output(
    cmd_res: dict[str, Any], expected_suite: ExpectedSuite | None
) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "passed": False,
        "exit_code": cmd_res["exit_code"],
        "duration_ms": cmd_res["duration_ms"],
        "schema": None,
        "source_digest": None,
        "error_count": None,
        "warning_count": None,
        "error": None,
    }
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:500]
        entry["error"] = f"check exited {cmd_res['exit_code']}: {detail}"
        return entry
    try:
        payload = parse_json_strict(cmd_res["stdout"], "check")
        if not isinstance(payload, dict):
            raise ValueError("check: top-level JSON must be an object")
        schema = payload.get("schema")
        source_digest = payload.get("source_digest")
        error_count = payload.get("error_count")
        warning_count = payload.get("warning_count")
        diagnostics = payload.get("diagnostics")
        entry["schema"] = schema
        entry["source_digest"] = source_digest
        entry["error_count"] = error_count
        entry["warning_count"] = warning_count

        if schema != EXPECTED_DIAGNOSTICS_SCHEMA:
            raise ValueError(
                f"check: expected schema {EXPECTED_DIAGNOSTICS_SCHEMA!r}, got {schema!r}"
            )
        if not _is_sha256_digest(source_digest):
            raise ValueError(f"check: invalid source_digest {source_digest!r}")
        if expected_suite is not None and source_digest != expected_suite.workflow_sha256:
            raise ValueError(
                f"check: source_digest {source_digest} does not match fixture workflow "
                f"{expected_suite.workflow_sha256}"
            )
        if not _is_strict_int(error_count) or error_count != 0:
            raise ValueError(f"check: expected error_count == 0, got {error_count!r}")
        if not _is_strict_int(warning_count) or warning_count != 0:
            raise ValueError(f"check: expected warning_count == 0, got {warning_count!r}")
        if not isinstance(diagnostics, list) or diagnostics:
            raise ValueError(f"check: expected empty diagnostics array, got {len(diagnostics) if isinstance(diagnostics, list) else type(diagnostics).__name__}")
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = str(exc)
    return entry


def validate_compile_output(
    cmd_res: dict[str, Any],
    expected_suite: ExpectedSuite | None,
    compile_schema: str = EXPECTED_COMPILATION_SCHEMA,
) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "passed": False,
        "exit_code": cmd_res["exit_code"],
        "duration_ms": cmd_res["duration_ms"],
        "schema": None,
        "ir_digest": None,
        "closure_digest": None,
        "error": None,
    }
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:500]
        entry["error"] = f"compile exited {cmd_res['exit_code']}: {detail}"
        return entry
    try:
        payload = parse_json_strict(cmd_res["stdout"], "compile")
        if not isinstance(payload, dict):
            raise ValueError("compile: top-level JSON must be an object")
        schema = payload.get("schema")
        entry["schema"] = schema
        if schema != compile_schema:
            raise ValueError(f"compile: expected schema {compile_schema!r}, got {schema!r}")

        ir = payload.get("ir")
        if not isinstance(ir, dict):
            raise ValueError("compile: missing or non-object ir")
        ir_digest = ir.get("ir_digest")
        if not _is_sha256_digest(ir_digest):
            raise ValueError(f"compile: invalid ir.ir_digest {ir_digest!r}")
        entry["ir_digest"] = ir_digest

        source_map = payload.get("source_map")
        if not isinstance(source_map, dict):
            raise ValueError("compile: missing or non-object source_map")
        if source_map.get("schema") != EXPECTED_SOURCEMAP_SCHEMA:
            raise ValueError(
                f"compile: expected source_map.schema {EXPECTED_SOURCEMAP_SCHEMA!r}, "
                f"got {source_map.get('schema')!r}"
            )
        if source_map.get("ir_digest") != ir_digest:
            raise ValueError(
                f"compile: source_map.ir_digest {source_map.get('ir_digest')!r} != ir.ir_digest {ir_digest!r}"
            )
        sm_source_digest = source_map.get("source_digest")
        if not _is_sha256_digest(sm_source_digest):
            raise ValueError(f"compile: invalid source_map.source_digest {sm_source_digest!r}")
        if expected_suite is not None and sm_source_digest != expected_suite.workflow_sha256:
            raise ValueError(
                f"compile: source_map.source_digest {sm_source_digest} does not match "
                f"fixture workflow {expected_suite.workflow_sha256}"
            )

        closure_digest = payload.get("closure_digest")
        if not _is_sha256_digest(closure_digest):
            raise ValueError(f"compile: invalid closure_digest {closure_digest!r}")
        entry["closure_digest"] = closure_digest

        if not isinstance(payload.get("source"), str) or not payload["source"]:
            raise ValueError("compile: missing or empty embedded source")
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = str(exc)
    return entry


def validate_scaffold_mocks_output(
    cmd_res: dict[str, Any],
    sc: GoldenScenario,
    expected_ir_digest: str | None,
) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "passed": False,
        "exit_code": cmd_res["exit_code"],
        "duration_ms": cmd_res["duration_ms"],
        "source": None,
        "ir_digest": None,
        "error": None,
    }
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:500]
        entry["error"] = f"scaffold-mocks exited {cmd_res['exit_code']}: {detail}"
        return entry
    try:
        payload = parse_json_strict(cmd_res["stdout"], "scaffold-mocks")
        if not isinstance(payload, list) or len(payload) != 1:
            raise ValueError(
                f"scaffold-mocks: expected JSON array of length 1, got "
                f"{len(payload) if isinstance(payload, list) else type(payload).__name__}"
            )
        item = payload[0]
        if not isinstance(item, dict):
            raise ValueError("scaffold-mocks: entry[0] must be an object")
        source = item.get("source")
        ir_digest = item.get("ir_digest")
        mocks = item.get("mocks")
        entry["source"] = source
        entry["ir_digest"] = ir_digest

        if source != sc.afl:
            raise ValueError(f"scaffold-mocks: expected source {sc.afl!r}, got {source!r}")
        if not _is_sha256_digest(ir_digest):
            raise ValueError(f"scaffold-mocks: invalid ir_digest {ir_digest!r}")
        if expected_ir_digest is not None and ir_digest != expected_ir_digest:
            raise ValueError(
                f"scaffold-mocks: ir_digest {ir_digest} != compiled ir_digest {expected_ir_digest}"
            )
        if not isinstance(mocks, dict):
            raise ValueError("scaffold-mocks: mocks must be an object")
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = str(exc)
    return entry


def _validate_case_events(
    events: Any, counts: dict[str, int], ctx: str
) -> list[str]:
    errors: list[str] = []
    if not isinstance(events, list):
        return [f"{ctx}: events must be an array"]
    if not events:
        return [f"{ctx}: events must be non-empty"]

    prev_seq: int | None = None
    prev_boot: int | None = None
    kind_counts = {
        "remote_committed": 0,
        "receipt_consumed": 0,
        "completion_lost": 0,
        "reconcile_started": 0,
        "remote_reconciled": 0,
    }
    first_by_kind: dict[str, dict[str, Any]] = {}

    for idx, ev in enumerate(events):
        if not isinstance(ev, dict):
            errors.append(f"{ctx}: events[{idx}] must be an object")
            return errors
        ev_keys = set(ev.keys())
        if ev_keys != EVENT_KEYS:
            errors.append(
                f"{ctx}: events[{idx}] keys mismatch: missing={sorted(EVENT_KEYS - ev_keys)}, "
                f"extra={sorted(ev_keys - EVENT_KEYS)}"
            )
            return errors
        seq = ev["sequence"]
        boot = ev["boot_ms"]
        step = ev["step"]
        kind = ev["kind"]
        if not _is_nonneg_int(seq):
            errors.append(f"{ctx}: events[{idx}].sequence invalid: {seq!r}")
            return errors
        if not _is_nonneg_int(boot):
            errors.append(f"{ctx}: events[{idx}].boot_ms invalid: {boot!r}")
            return errors
        if not isinstance(step, str) or not isinstance(kind, str):
            errors.append(f"{ctx}: events[{idx}] step/kind must be strings")
            return errors
        if idx == 0 and seq != 0:
            errors.append(f"{ctx}: events[0].sequence must be 0, got {seq}")
            return errors
        if prev_seq is not None and seq != prev_seq + 1:
            errors.append(f"{ctx}: non-consecutive event sequence {prev_seq} -> {seq}")
            return errors
        if prev_boot is not None and boot < prev_boot:
            errors.append(f"{ctx}: non-monotonic event boot_ms {prev_boot} -> {boot}")
            return errors
        prev_seq = seq
        prev_boot = boot
        if kind in kind_counts:
            kind_counts[kind] += 1
            first_by_kind.setdefault(kind, ev)

    if kind_counts["remote_committed"] != counts["remote_mutations"]:
        errors.append(
            f"{ctx}: remote_committed events ({kind_counts['remote_committed']}) != "
            f"counts.remote_mutations ({counts['remote_mutations']})"
        )
    if kind_counts["receipt_consumed"] != counts["receipts_consumed"]:
        errors.append(
            f"{ctx}: receipt_consumed events ({kind_counts['receipt_consumed']}) != "
            f"counts.receipts_consumed ({counts['receipts_consumed']})"
        )
    if kind_counts["remote_reconciled"] != counts["fault_reconciliations"]:
        errors.append(
            f"{ctx}: remote_reconciled events ({kind_counts['remote_reconciled']}) != "
            f"counts.fault_reconciliations ({counts['fault_reconciliations']})"
        )
    if kind_counts["completion_lost"] != kind_counts["remote_reconciled"]:
        errors.append(
            f"{ctx}: completion_lost events ({kind_counts['completion_lost']}) != "
            f"remote_reconciled events ({kind_counts['remote_reconciled']})"
        )
    if counts["fault_reconciliations"] > 0:
        needed = (
            "remote_committed",
            "completion_lost",
            "reconcile_started",
            "remote_reconciled",
        )
        missing = [k for k in needed if k not in first_by_kind]
        if missing:
            errors.append(f"{ctx}: reconciliation missing events {missing}")
        else:
            ordered = [first_by_kind[k] for k in needed]
            steps = {e["step"] for e in ordered}
            if len(steps) != 1:
                errors.append(f"{ctx}: reconciliation events span multiple steps {sorted(steps)}")
            seqs = [e["sequence"] for e in ordered]
            if seqs != sorted(seqs) or len(set(seqs)) != len(seqs):
                errors.append(f"{ctx}: reconciliation events out of order: {seqs}")
    return errors


def validate_simulation_report(
    cmd_res: dict[str, Any],
    sc: GoldenScenario,
    expected_suite: ExpectedSuite | None,
    seeds: int,
    expected_ir_digest: str | None,
) -> dict[str, Any]:
    """Fail-closed validation of `af lang test ... --json` (`afl/sim-test-report@2`)."""
    expected_unique = (
        len(expected_suite.cases) * seeds
        if expected_suite is not None
        else sc.expected_cases * seeds
    )
    summary: dict[str, Any] = {
        "passed": False,
        "exit_code": cmd_res["exit_code"],
        "duration_ms": cmd_res["duration_ms"],
        "schema": None,
        "report_sha256": None,
        "file": None,
        "ir_digest": None,
        "cost_mode": None,
        "paid_budget_verified": None,
        "faults": None,
        "seed_start": None,
        "seed_end": None,
        "cases_passed": None,
        "cases_failed": None,
        "expected_unique_passes": expected_unique,
        "unique_passes": 0,
        "duplicate_pairs": 0,
        "missing_pairs": 0,
        "denial_escalation_cases_checked": 0,
        "denial_escalation_writes": 0,
        "reconciliations_total": 0,
        "recovery_seed_8": None,
        "errors": [],
        "error": None,
    }
    errors: list[str] = []

    if expected_suite is None:
        errors.append("fixture validation failed; cannot verify simulation expectations")

    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:600]
        errors.append(f"simulation exited {cmd_res['exit_code']}: {detail}")
        summary["errors"] = errors
        summary["error"] = errors[0]
        return summary

    raw_stdout = cmd_res.get("stdout", "")
    try:
        parsed = parse_json_strict(raw_stdout, "simulation")
    except ValueError as exc:
        errors.append(str(exc))
        summary["errors"] = errors
        summary["error"] = errors[0]
        return summary

    summary["report_sha256"] = sha256_bytes(raw_stdout.encode("utf-8"))

    if not isinstance(parsed, dict):
        errors.append("simulation: top-level JSON must be an object")
        summary["errors"] = errors
        summary["error"] = errors[0]
        return summary

    top_keys = set(parsed.keys())
    if top_keys != REPORT_TOP_KEYS:
        missing = sorted(REPORT_TOP_KEYS - top_keys)
        extra = sorted(top_keys - REPORT_TOP_KEYS)
        errors.append(
            f"simulation: top-level keys mismatch (missing={missing}, extra={extra})"
        )

    schema = parsed.get("schema")
    cost_mode = parsed.get("cost_mode")
    paid_budget_verified = parsed.get("paid_budget_verified")
    faults = parsed.get("faults")
    seed_start = parsed.get("seed_start")
    seed_end = parsed.get("seed_end")
    reported_passed = parsed.get("passed")
    reported_failed = parsed.get("failed")
    suites = parsed.get("suites")

    summary["schema"] = schema
    summary["cost_mode"] = cost_mode
    summary["paid_budget_verified"] = paid_budget_verified
    summary["faults"] = faults
    summary["seed_start"] = seed_start
    summary["seed_end"] = seed_end
    summary["cases_passed"] = reported_passed
    summary["cases_failed"] = reported_failed

    if schema != EXPECTED_SIM_REPORT_SCHEMA:
        errors.append(
            f"simulation: expected schema {EXPECTED_SIM_REPORT_SCHEMA!r}, got {schema!r}"
        )
    if cost_mode != EXPECTED_COST_MODE:
        errors.append(
            f"simulation: expected cost_mode {EXPECTED_COST_MODE!r}, got {cost_mode!r}"
        )
    if type(paid_budget_verified) is not bool:
        errors.append(
            f"simulation: paid_budget_verified must be boolean, got {paid_budget_verified!r}"
        )
    if faults is not True:
        errors.append(f"simulation: expected faults=true, got {faults!r}")
    if not _is_strict_int(seed_start) or seed_start != 1:
        errors.append(f"simulation: expected seed_start=1, got {seed_start!r}")
    if not _is_strict_int(seed_end) or seed_end != seeds:
        errors.append(f"simulation: expected seed_end={seeds}, got {seed_end!r}")
    if not _is_strict_int(reported_failed) or reported_failed != 0:
        errors.append(f"simulation: expected failed=0, got {reported_failed!r}")
    if not _is_strict_int(reported_passed) or reported_passed != expected_unique:
        errors.append(
            f"simulation: expected passed={expected_unique}, got {reported_passed!r}"
        )

    if not isinstance(suites, list) or len(suites) != 1:
        errors.append(
            f"simulation: expected suites array of length 1, got "
            f"{len(suites) if isinstance(suites, list) else type(suites).__name__}"
        )
        summary["errors"] = errors
        summary["error"] = "; ".join(errors[:5])
        return summary

    suite = suites[0]
    if not isinstance(suite, dict):
        errors.append("simulation: suites[0] must be an object")
        summary["errors"] = errors
        summary["error"] = "; ".join(errors[:5])
        return summary

    suite_keys = set(suite.keys())
    if suite_keys != SUITE_REPORT_KEYS:
        errors.append(
            f"simulation: suites[0] keys mismatch "
            f"(missing={sorted(SUITE_REPORT_KEYS - suite_keys)}, "
            f"extra={sorted(suite_keys - SUITE_REPORT_KEYS)})"
        )

    suite_file = suite.get("file")
    suite_ir_digest = suite.get("ir_digest")
    suite_error = suite.get("error")
    cases = suite.get("cases")

    summary["file"] = suite_file
    summary["ir_digest"] = suite_ir_digest

    suite_file_is_str = isinstance(suite_file, str)
    if suite_error is not None:
        errors.append(f"simulation: suite error: {suite_error}")
    if not suite_file_is_str:
        errors.append(
            f"simulation: suite file identity must be string {sc.sim!r}, got "
            f"{type(suite_file).__name__} ({suite_file!r})"
        )
    elif suite_file != sc.sim:
        errors.append(
            f"simulation: suite file identity mismatch: expected {sc.sim!r}, got {suite_file!r}"
        )
    if not _is_sha256_digest(suite_ir_digest):
        errors.append(f"simulation: invalid suite ir_digest {suite_ir_digest!r}")
    elif expected_ir_digest is not None and suite_ir_digest != expected_ir_digest:
        errors.append(
            f"simulation: suite ir_digest {suite_ir_digest} != compiled ir_digest {expected_ir_digest}"
        )

    if not isinstance(cases, list):
        errors.append("simulation: suites[0].cases must be an array")
        summary["errors"] = errors
        summary["error"] = "; ".join(errors[:5])
        return summary

    if expected_suite is None:
        summary["errors"] = errors
        summary["error"] = "; ".join(errors[:5])
        return summary

    expected_by_name = {c.name: c for c in expected_suite.cases}
    expected_pairs = {
        (expected_suite.sim_file, c.name, seed)
        for c in expected_suite.cases
        for seed in range(1, seeds + 1)
    }

    seen_pairs: set[tuple[str, str, int]] = set()
    passed_unique_pairs: set[tuple[str, str, int]] = set()
    duplicate_pairs: list[tuple[str, str, int]] = []
    denial_checked = 0
    denial_writes = 0
    reconciliations_total = 0
    recovery_seed_8: dict[str, int] | None = None
    observed_cost_verified: list[bool] = []

    for idx, case in enumerate(cases):
        if not isinstance(case, dict):
            errors.append(f"simulation: cases[{idx}] must be an object")
            continue
        case_keys = set(case.keys())
        if case_keys != CASE_REPORT_KEYS:
            errors.append(
                f"simulation: cases[{idx}] keys mismatch "
                f"(missing={sorted(CASE_REPORT_KEYS - case_keys)}, "
                f"extra={sorted(case_keys - CASE_REPORT_KEYS)})"
            )
            continue

        name = case["name"]
        seed = case["seed"]
        ctx = f"{sc.id}/{name}@seed={seed}"

        if not isinstance(name, str) or name not in expected_by_name:
            errors.append(f"simulation: cases[{idx}] unexpected case name {name!r}")
            continue
        if not _is_strict_int(seed) or not (1 <= seed <= seeds):
            errors.append(
                f"{ctx}: seed {seed!r} out of expected range 1..={seeds}"
            )
            continue

        pair_file = suite_file if suite_file_is_str else "<invalid-file>"
        pair = (pair_file, name, seed)
        if pair in seen_pairs:
            duplicate_pairs.append(pair)
            errors.append(f"{ctx}: duplicate (file, case, seed) pair {pair}")
            continue
        seen_pairs.add(pair)

        case_errors: list[str] = []
        if case["passed"] is not True:
            case_errors.append(f"{ctx}: passed is {case['passed']!r}, expected True")

        failures = case["failures"]
        if not isinstance(failures, list) or failures:
            case_errors.append(f"{ctx}: expected empty failures list, got {failures!r}")

        exp = expected_by_name[name]
        status = case["status"]
        if not isinstance(status, str) or status != exp.status:
            case_errors.append(
                f"{ctx}: outcome status mismatch: expected {exp.status!r}, got {status!r}"
            )

        reason = case["reason"]
        if reason is not None and (not isinstance(reason, str) or reason not in VALID_REASONS):
            case_errors.append(f"{ctx}: invalid reason {reason!r}")
        if exp.reason is not None and reason != exp.reason:
            case_errors.append(
                f"{ctx}: outcome reason mismatch: expected {exp.reason!r}, got {reason!r}"
            )
        if exp.reason is None and exp.status == "succeeded" and reason is not None:
            case_errors.append(f"{ctx}: unexpected non-null reason {reason!r} on succeeded case")

        error_code = case["error_code"]
        if error_code is not None and not isinstance(error_code, str):
            case_errors.append(f"{ctx}: invalid error_code {error_code!r}")
        if exp.error_code is not None and error_code != exp.error_code:
            case_errors.append(
                f"{ctx}: error_code mismatch: expected {exp.error_code!r}, got {error_code!r}"
            )
        if exp.error_code is None and exp.status == "succeeded" and error_code is not None:
            case_errors.append(
                f"{ctx}: unexpected non-null error_code {error_code!r} on succeeded case"
            )

        if case["detail"] is not None and not isinstance(case["detail"], str):
            case_errors.append(f"{ctx}: detail must be string or null")

        outputs = case["outputs"]
        if not isinstance(outputs, dict):
            case_errors.append(f"{ctx}: outputs must be an object")
        else:
            for out_k, out_v in exp.outputs.items():
                if out_k not in outputs or not _strict_json_equal(outputs[out_k], out_v):
                    actual_v = outputs.get(out_k)
                    case_errors.append(
                        f"{ctx}: output {out_k!r} mismatch: expected {out_v!r} "
                        f"({type(out_v).__name__}), got {actual_v!r} ({type(actual_v).__name__})"
                    )

        for field_name in ("boot_ms", "active_ms", "valid_quorum_count"):
            if not _is_nonneg_int(case[field_name]):
                case_errors.append(f"{ctx}: invalid {field_name}={case[field_name]!r}")
        if not _is_strict_int(case["utc_ms"]):
            case_errors.append(f"{ctx}: invalid utc_ms={case['utc_ms']!r}")
        if not isinstance(case["audited_dropped_signers"], dict) or not all(
            isinstance(k, str)
            and isinstance(v, list)
            and all(isinstance(item, str) for item in v)
            for k, v in case["audited_dropped_signers"].items()
        ):
            case_errors.append(f"{ctx}: invalid audited_dropped_signers")

        cost = case["cost"]
        if not isinstance(cost, dict) or set(cost.keys()) != COST_KEYS:
            case_errors.append(f"{ctx}: invalid cost object")
        else:
            if type(cost["paid_budget_verified"]) is not bool:
                case_errors.append(f"{ctx}: cost.paid_budget_verified must be boolean")
            else:
                observed_cost_verified.append(cost["paid_budget_verified"])
            for usd_field in ("settled_ceiling_usd", "outstanding_ceiling_usd"):
                usd_val = cost[usd_field]
                if not isinstance(usd_val, str) or not DECIMAL_USD_RE.match(usd_val):
                    case_errors.append(f"{ctx}: invalid cost.{usd_field}={usd_val!r}")

        counts = case["counts"]
        valid_counts = (
            isinstance(counts, dict)
            and set(counts.keys()) == COUNT_KEYS
            and all(_is_nonneg_int(counts[k]) for k in COUNT_FIELDS)
        )
        if not valid_counts:
            case_errors.append(f"{ctx}: invalid counts object {counts!r}")
        else:
            rm = counts["remote_mutations"]
            rc = counts["receipts_consumed"]
            fr = counts["fault_reconciliations"]
            reconciliations_total += fr

            case_errors.extend(_validate_case_events(case["events"], counts, ctx))

            if exp.status in DENIAL_OR_ESCALATION_STATUSES:
                denial_checked += 1
                denial_writes += rm
                if rm != 0:
                    case_errors.append(
                        f"{ctx}: denial/escalation case had unexpected write: remote_mutations={rm} (expected 0)"
                    )
                if rc != 0:
                    case_errors.append(
                        f"{ctx}: denial/escalation case consumed receipt: receipts_consumed={rc} (expected 0)"
                    )
                if fr != 0:
                    case_errors.append(
                        f"{ctx}: denial/escalation case had reconciliation: fault_reconciliations={fr} (expected 0)"
                    )
            else:
                exp_writes = sc.expected_remote_mutations_on_success
                if rm != exp_writes:
                    case_errors.append(
                        f"{ctx}: unexpected remote_mutations={rm} (expected {exp_writes})"
                    )
                if rc != exp_writes:
                    case_errors.append(
                        f"{ctx}: unexpected receipts_consumed={rc} (expected {exp_writes})"
                    )
                if exp_writes == 0 and fr != 0:
                    case_errors.append(
                        f"{ctx}: unexpected fault_reconciliations={fr} on zero-write workflow"
                    )
                if exp_writes > 0 and fr > exp_writes:
                    case_errors.append(
                        f"{ctx}: fault_reconciliations={fr} exceeds expected writes ({exp_writes})"
                    )

            if (
                sc.id == RECOVERY_SCENARIO_ID
                and name == RECOVERY_CASE_NAME
                and seed == RECOVERY_SEED
            ):
                recovery_seed_8 = {k: counts[k] for k in COUNT_FIELDS}
                if rm != 1:
                    case_errors.append(
                        f"{ctx}: seed 8 must have 1 simulated write (remote_mutations=1), got {rm}"
                    )
                if rc != 1:
                    case_errors.append(
                        f"{ctx}: seed 8 must have 1 consumed receipt (receipts_consumed=1), got {rc}"
                    )
                if fr != 1:
                    case_errors.append(
                        f"{ctx}: seed 8 must have 1 reconciliation (fault_reconciliations=1), got {fr}"
                    )

        if case_errors:
            errors.extend(case_errors)
        elif suite_file_is_str and suite_file == expected_suite.sim_file:
            passed_unique_pairs.add(pair)

    missing_pairs = sorted(expected_pairs - seen_pairs)
    if missing_pairs:
        sample = ", ".join(f"{f}:{c}@{s}" for f, c, s in missing_pairs[:5])
        errors.append(
            f"simulation: missing {len(missing_pairs)} expected (file, case, seed) pairs "
            f"(e.g. {sample})"
        )

    extra_pairs = sorted(seen_pairs - expected_pairs)
    if extra_pairs:
        sample = ", ".join(f"{f}:{c}@{s}" for f, c, s in extra_pairs[:5])
        errors.append(
            f"simulation: unexpected {len(extra_pairs)} (file, case, seed) pairs (e.g. {sample})"
        )

    if len(passed_unique_pairs) != expected_unique:
        errors.append(
            f"simulation: expected {expected_unique} unique passing pairs, got {len(passed_unique_pairs)}"
        )

    if sc.id == RECOVERY_SCENARIO_ID and seeds >= RECOVERY_SEED and recovery_seed_8 is None:
        errors.append(
            f"simulation: missing seed {RECOVERY_SEED} recovery case {RECOVERY_CASE_NAME!r}"
        )

    if (
        type(paid_budget_verified) is bool
        and observed_cost_verified
        and len(observed_cost_verified) == len(cases)
        and all(observed_cost_verified) != paid_budget_verified
    ):
        errors.append(
            f"simulation: top-level paid_budget_verified={paid_budget_verified!r} disagrees with "
            f"per-case cost.paid_budget_verified"
        )

    summary["unique_passes"] = len(passed_unique_pairs)
    summary["duplicate_pairs"] = len(duplicate_pairs)
    summary["missing_pairs"] = len(missing_pairs)
    summary["denial_escalation_cases_checked"] = denial_checked
    summary["denial_escalation_writes"] = denial_writes
    summary["reconciliations_total"] = reconciliations_total
    summary["recovery_seed_8"] = recovery_seed_8
    summary["errors"] = errors[:25]
    if errors:
        summary["error"] = "; ".join(errors[:5])
        if len(errors) > 5:
            summary["error"] += f" (+{len(errors) - 5} more)"
    else:
        summary["passed"] = True

    return summary


USER_HOME_PREFIX_RE = re.compile(r"/(?:Users|home)/[^/\s:'\",;)\]]+")


def _redact_text(text: str) -> str:
    home = str(Path.home().resolve())
    if len(home) > 1 and home not in ("/tmp", "/private/tmp", "/var"):
        text = re.sub(
            re.escape(home) + r"(?=/|\s|['\",;)\]]|$)",
            "$HOME",
            text,
        )
    return USER_HOME_PREFIX_RE.sub("$HOME", text)


def _redact_path(path_str: str) -> str:
    return _redact_text(path_str)


def redact_value(value: Any) -> Any:
    """Recursively scrub local home directory paths from all strings in a JSON structure."""
    if isinstance(value, str):
        return _redact_text(value)
    if isinstance(value, list):
        return [redact_value(item) for item in value]
    if isinstance(value, dict):
        return {k: redact_value(v) for k, v in value.items()}
    return value


def run_offline(
    af_bin: str,
    suite_dir: Path,
    seeds: int,
    compile_schema: str = EXPECTED_COMPILATION_SCHEMA,
    redact: bool = False,
) -> dict[str, Any]:
    if not _is_strict_int(seeds) or seeds < 1:
        raise ValueError(f"seeds must be a positive integer, got {seeds!r}")

    version_cmd = run_cmd([af_bin, "--version"], suite_dir)
    version_ok, af_version, version_error = validate_version(version_cmd)

    top_errors: list[str] = []
    if not version_ok and version_error:
        top_errors.append(version_error)

    results: dict[str, Any] = {
        "mode": "offline",
        "passed": False,
        "host": "<redacted>" if redact else platform.node(),
        "os": platform.platform(),
        "af_bin": _redact_path(af_bin) if redact else af_bin,
        "af_version": af_version,
        "af_version_ok": version_ok,
        "compile_schema": compile_schema,
        "seeds": seeds,
        "expected_total_unique_passes": sum(sc.expected_cases for sc in SCENARIOS) * seeds,
        "actual_total_unique_passes": 0,
        "errors": top_errors,
        "summary": {},
        "scenarios": [],
    }
    env_file = "afl.env.toml"
    unique_passes_by_scenario: dict[str, int] = {}
    recovery_seed_8: dict[str, int] | None = None

    for sc in SCENARIOS:
        expected_suite, fixture_summary = load_expected_suite(suite_dir, sc, seeds)
        entry: dict[str, Any] = {
            "id": sc.id,
            "title": sc.title,
            "afl": sc.afl,
            "sim": sc.sim,
            "policy": sc.policy,
            "passed": False,
            "fixture": fixture_summary,
        }

        # 1. Static check (Gates 1-7 + env + policy)
        chk = run_cmd(
            [af_bin, "lang", "check", sc.afl, "--env", env_file, "--policy", sc.policy, "--json"],
            suite_dir,
        )
        entry["check"] = validate_check_output(chk, expected_suite)

        # 2. Compile to identity IR
        comp = run_cmd([af_bin, "lang", "compile", sc.afl, "--json"], suite_dir)
        entry["compile"] = validate_compile_output(comp, expected_suite, compile_schema=compile_schema)
        compiled_ir_digest = (
            entry["compile"]["ir_digest"] if entry["compile"]["passed"] else None
        )

        # 3. Scaffold-mocks probe
        scaf = run_cmd([af_bin, "lang", "test", sc.afl, "--scaffold-mocks"], suite_dir)
        entry["scaffold_mocks"] = validate_scaffold_mocks_output(scaf, sc, compiled_ir_digest)

        # 4. Simulation suite with fault injection across seeds 1..N
        sim = run_cmd(
            [
                af_bin,
                "lang",
                "test",
                sc.sim,
                "--faults",
                "--seed",
                f"1..{seeds}",
                "--env",
                env_file,
                "--policy",
                sc.policy,
                "--json",
            ],
            suite_dir,
            timeout=180,
        )
        entry["simulation"] = validate_simulation_report(
            sim, sc, expected_suite, seeds, compiled_ir_digest
        )

        entry["passed"] = bool(
            entry["fixture"]["passed"]
            and entry["check"]["passed"]
            and entry["compile"]["passed"]
            and entry["scaffold_mocks"]["passed"]
            and entry["simulation"]["passed"]
        )

        unique_passes_by_scenario[sc.id] = entry["simulation"]["unique_passes"]
        if sc.id == RECOVERY_SCENARIO_ID:
            recovery_seed_8 = entry["simulation"]["recovery_seed_8"]

        results["scenarios"].append(entry)

    total_unique_passes = sum(unique_passes_by_scenario.values())
    results["actual_total_unique_passes"] = total_unique_passes
    if total_unique_passes != results["expected_total_unique_passes"]:
        top_errors.append(
            f"total unique passes mismatch: expected {results['expected_total_unique_passes']}, "
            f"got {total_unique_passes}"
        )

    scenarios_passed = sum(1 for s in results["scenarios"] if s["passed"])
    results["summary"] = {
        "scenarios_total": len(SCENARIOS),
        "scenarios_passed": scenarios_passed,
        "unique_passes_by_scenario": unique_passes_by_scenario,
        "total_unique_passes": total_unique_passes,
        "expected_total_unique_passes": results["expected_total_unique_passes"],
        "recovery_seed_8": recovery_seed_8,
    }
    results["passed"] = bool(
        version_ok
        and len(results["scenarios"]) == len(SCENARIOS)
        and scenarios_passed == len(SCENARIOS)
        and total_unique_passes == results["expected_total_unique_passes"]
        and not top_errors
    )
    if redact:
        results = redact_value(results)
        results["host"] = "<redacted>"
    return results


def _validate_probe_json_step(cmd_res: dict[str, Any], label: str) -> tuple[bool, str | None]:
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"{label} exited {cmd_res['exit_code']}: {detail}"
    try:
        parsed = parse_json_strict(cmd_res["stdout"], label)
    except ValueError as exc:
        return False, str(exc)
    if not isinstance(parsed, dict):
        return False, f"{label}: expected JSON object"
    return True, None


def run_live_admission_probe(
    af_bin: str, suite_dir: Path, redact: bool = False
) -> dict[str, Any]:
    """Read-only probe of af lang pin against the host's existing /etc/af/host-admission.toml."""
    version_cmd = run_cmd([af_bin, "--version"], suite_dir)
    version_ok, af_version, version_error = validate_version(version_cmd)
    report: dict[str, Any] = {
        "mode": "live-admission-probe",
        "passed": False,
        "host": "<redacted>" if redact else platform.node(),
        "os": platform.platform(),
        "af_bin": _redact_path(af_bin) if redact else af_bin,
        "af_version": af_version,
        "af_version_ok": version_ok,
        "errors": [version_error] if version_error else [],
        "probes": [],
    }
    with tempfile.TemporaryDirectory(prefix="af-golden-probe-") as tmp:
        tmp_path = Path(tmp)
        work_dir = tmp_path / "suite"
        shutil.copytree(suite_dir, work_dir)
        trust_file = tmp_path / "dev-trust.toml"
        init_res = run_cmd(
            [af_bin, "lang", "trust-dev-init", "--unsafe-local-dev", "--out", str(trust_file), "--json"],
            work_dir,
        )
        init_ok, init_err = _validate_probe_json_step(init_res, "trust-dev-init")
        report["trust_dev_init"] = {
            "exit_code": init_res["exit_code"],
            "ok": init_ok,
            "error": init_err,
        }
        for sc in SCENARIOS[:2]:
            lock_res = run_cmd([af_bin, "lang", "pkg", "lock", sc.afl, "--json"], work_dir)
            lock_ok, lock_err = _validate_probe_json_step(lock_res, "pkg lock")
            pin_res = run_cmd(
                [
                    af_bin,
                    "lang",
                    "pin",
                    sc.afl,
                    "--env",
                    "afl.env.toml",
                    "--policy",
                    sc.policy,
                    "--trust",
                    str(trust_file),
                    "--allow-unsafe-local-trust",
                    "--json",
                ],
                work_dir,
                timeout=30,
            )
            pin_ok, pin_err = _validate_probe_json_step(pin_res, "pin")
            report["probes"].append(
                {
                    "id": sc.id,
                    "lock_ok": lock_ok,
                    "lock_error": lock_err,
                    "exit_code": pin_res["exit_code"],
                    "admitted": pin_ok,
                    "error": pin_err,
                    "detail": (pin_res["stdout"] or pin_res["stderr"]).strip()[:500],
                }
            )
    report["passed"] = bool(
        version_ok
        and report["trust_dev_init"]["ok"]
        and bool(report["probes"])
        and all(p["lock_ok"] and p["admitted"] for p in report["probes"])
    )
    if redact:
        report = redact_value(report)
        report["host"] = "<redacted>"
    return report


def resolve_af_bin(explicit: str | None, redact: bool = False) -> str:
    """Resolve the af binary under test portably without machine-specific paths."""
    if explicit:
        candidate = Path(explicit).expanduser()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
        found = shutil.which(explicit)
        if found:
            return str(Path(found).resolve())
        shown = _redact_text(explicit) if redact else explicit
        raise SystemExit(f"error: --af-bin not found or not executable: {shown}")

    repo_root = Path(__file__).resolve().parent.parent
    for rel in ("target/debug/af", "target/release/af"):
        candidate = repo_root / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
    found = shutil.which("af")
    if found:
        return str(Path(found).resolve())
    raise SystemExit(
        "error: no af binary found (checked target/debug/af, target/release/af, and PATH); "
        "build af or pass --af-bin <path>"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="AFL Golden E2E Test Harness")
    parser.add_argument(
        "--af-bin",
        default=None,
        help="Path to the af binary under test (defaults to target/debug/af, target/release/af, or af on PATH)",
    )
    parser.add_argument(
        "--suite-dir",
        default=str(Path(__file__).resolve().parent.parent / "examples" / "golden-e2e"),
        help="Directory containing golden .afl and .afl.sim.json files",
    )
    parser.add_argument(
        "--mode",
        choices=["offline", "live-admission-probe"],
        default="offline",
    )
    parser.add_argument("--seeds", type=int, default=100, help="Inclusive seed count for --faults")
    parser.add_argument(
        "--compile-schema",
        default=EXPECTED_COMPILATION_SCHEMA,
        help=f"Expected af lang compile --json schema (default: {EXPECTED_COMPILATION_SCHEMA})",
    )
    parser.add_argument(
        "--redact",
        action="store_true",
        help="Redact local hostname and $HOME prefix in emitted JSON report",
    )
    parser.add_argument("--out", help="Optional path to write JSON report")
    args = parser.parse_args(argv)

    if args.seeds < 1:
        parser.error("--seeds must be >= 1")

    af_bin = resolve_af_bin(args.af_bin, redact=args.redact)
    suite_dir = Path(args.suite_dir).resolve()
    if args.mode == "offline":
        result = run_offline(
            af_bin,
            suite_dir,
            args.seeds,
            compile_schema=args.compile_schema,
            redact=args.redact,
        )
    else:
        result = run_live_admission_probe(af_bin, suite_dir, redact=args.redact)

    encoded = json.dumps(result, indent=2, ensure_ascii=False)
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)

    if not result.get("passed"):
        failure_reasons: list[str] = list(result.get("errors") or [])
        for sc in result.get("scenarios", []):
            if not sc.get("passed"):
                for step in ("fixture", "check", "compile", "scaffold_mocks", "simulation"):
                    step_res = sc.get(step, {})
                    if not step_res.get("passed"):
                        failure_reasons.append(
                            f"{sc['id']}.{step}: {step_res.get('error') or 'failed'}"
                        )
        trust_init = result.get("trust_dev_init")
        if isinstance(trust_init, dict) and not trust_init.get("ok"):
            failure_reasons.append(
                f"trust_dev_init: {trust_init.get('error') or 'failed'}"
            )
        for probe in result.get("probes", []):
            if not probe.get("lock_ok"):
                failure_reasons.append(
                    f"{probe['id']}.lock: {probe.get('lock_error') or 'failed'}"
                )
            if not probe.get("admitted"):
                failure_reasons.append(
                    f"{probe['id']}.pin: {probe.get('error') or 'failed'}"
                )
        summary_msg = "; ".join(failure_reasons[:6]) or "golden suite validation failed"
        if args.redact:
            summary_msg = _redact_text(summary_msg)
        print(f"error: golden e2e harness failed: {summary_msg}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
