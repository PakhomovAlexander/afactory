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
import tomllib
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any


EXPECTED_DIAGNOSTICS_SCHEMA = "afl/diagnostics@1"
EXPECTED_COMPILATION_SCHEMA = "afl/compilation@6"
EXPECTED_SOURCEMAP_SCHEMA = "afl/sourcemap@1"
EXPECTED_SUITE_SCHEMA = "afl/sim-suite@2"
EXPECTED_SIM_REPORT_SCHEMA = "afl/sim-test-report@2"
EXPECTED_LOCK_SCHEMA = "afl-lock/1"
EXPECTED_PIN_SCHEMA = "afl/pin@1"
EXPECTED_UNSAFE_LOCAL_TRUST_SCHEMA = "afl/unsafe-local-trust@1"
EXPECTED_TRUST_SCHEMA = "afl-trust/1"
EXPECTED_MOCKS_MODE = "strict"
EXPECTED_COST_MODE = "pinned_ceilings"

COMPILATION_TOP_KEYS = frozenset(
    {
        "schema",
        "ir",
        "source_map",
        "source",
        "closure_digest",
        "package_files",
        "closure",
    }
)
LOCK_TOP_KEYS = frozenset({"schema", "closure", "closure_digest"})
LOCK_CLOSURE_KEYS = frozenset({"source_digest", "imports", "packages"})
LOCK_PACKAGE_KEYS = frozenset(
    {"selector", "path", "source_digest", "dependencies", "artifacts", "targets"}
)
LOCK_ARTIFACT_KEYS = frozenset({"path", "digest"})
TARGET_PYTHON_REQ_KEYS = frozenset(
    {
        "kind",
        "os",
        "arch",
        "python_abi",
        "python_runtime_cas_sha256",
        "stdlib_cas_sha256",
        "wheel_tags",
        "wheel_cas_digests",
        "native_deps_cas",
        "uv_lock_sha256",
    }
)
TARGET_RUST_REQ_KEYS = frozenset(
    {"kind", "os", "arch", "bin_cas_sha256", "native_deps_cas"}
)
TARGET_WASM_KEYS = frozenset(
    {"kind", "os", "target", "wit_world_digest", "wasm_cas_sha256"}
)
LOCK_MIN_PACKAGES = 7

DEV_TRUST_TOP_KEYS = frozenset({"schema", "anchor", "trust"})
TRUST_ANCHOR_KEYS = frozenset({"minimum_serial", "roots", "policy_admins"})
KEY_QUORUM_KEYS = frozenset({"threshold", "keys"})
TRUST_PROOF_KEYS = frozenset({"signer", "signature"})
TRUST_BODY_REQ_KEYS = frozenset(
    {
        "schema",
        "serial",
        "expires_at",
        "principals",
        "owners",
        "workflows",
        "packages",
        "root_signatures",
        "policy_admin_signatures",
    }
)
TRUST_BODY_OPT_KEYS = frozenset(
    {"identity_directory", "payee_directory", "requester_delegates", "grants"}
)
TRUST_PRINCIPAL_KEYS = frozenset({"pubkey"})
TRUST_WORKFLOW_REQ_KEYS = frozenset(
    {
        "repositories",
        "allowed_ops",
        "allow_self_approval",
        "quorum_group",
        "minimum_quorum",
        "required_groups",
        "protected_paths",
    }
)
TRUST_WORKFLOW_OPT_KEYS = frozenset(
    {"sole_operator", "all_of_groups", "protected_group"}
)
TRUST_PACKAGE_REQ_KEYS = frozenset({"allowed_ops", "allowed_effect_classes"})
TRUST_PACKAGE_OPT_KEYS = frozenset(
    {"protected_paths", "max_output_trust", "allowed_attestations"}
)

TRUST_INIT_OUT_KEYS = frozenset({"trust"})
PKG_LOCK_OUT_KEYS = frozenset({"lock", "closure_digest"})
PIN_OUT_KEYS = frozenset({"pin_digest", "pin"})
PIN_OBJECT_KEYS = frozenset(
    {
        "schema",
        "source",
        "env",
        "trust",
        "policy",
        "source_digest",
        "ir_digest",
        "closure_digest",
        "environment_digest",
        "trust_digest",
        "trust_document_digest",
        "policy_digest",
    }
)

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
PACKAGE_SELECTOR_RE = re.compile(r"^@(?:std|af|ext)/[a-z][a-z0-9_-]*@[1-9][0-9]*$")
ED25519_PUBKEY_RE = re.compile(r"^ed25519:[0-9a-f]{64}$")
ED25519_SIG_RE = re.compile(r"^ed25519:[A-Za-z0-9_-]{86}$")
PRINCIPAL_RE = re.compile(r"^principal:[A-Za-z0-9._@:/-]+$")
IDENTIFIER_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")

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
    workflow_source: str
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
        workflow_source = afl_bytes.decode("utf-8")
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
                workflow_source=workflow_source,
                cases=tuple(expected_cases),
            ),
            summary,
        )
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        summary["error"] = str(exc)
        return None, summary


def run_cmd(
    cmd: list[str],
    cwd: Path,
    timeout: int = 120,
    env: dict[str, str] | None = None,
) -> dict[str, Any]:
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=str(cwd),
            env=env,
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
    if compile_schema != EXPECTED_COMPILATION_SCHEMA:
        entry["error"] = (
            f"compile: retired or unsupported compile_schema {compile_schema!r}; "
            f"only current {EXPECTED_COMPILATION_SCHEMA!r} is permitted"
        )
        return entry
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:500]
        entry["error"] = f"compile exited {cmd_res['exit_code']}: {detail}"
        return entry
    try:
        payload = parse_json_strict(cmd_res["stdout"], "compile")
        if not isinstance(payload, dict):
            raise ValueError("compile: top-level JSON must be an object")
        top_keys = set(payload.keys())
        if top_keys != COMPILATION_TOP_KEYS:
            raise ValueError(
                f"compile: top-level keys mismatch "
                f"(missing={sorted(COMPILATION_TOP_KEYS - top_keys)}, "
                f"extra={sorted(top_keys - COMPILATION_TOP_KEYS)})"
            )
        schema = payload.get("schema")
        entry["schema"] = schema
        if schema != EXPECTED_COMPILATION_SCHEMA:
            raise ValueError(
                f"compile: expected schema {EXPECTED_COMPILATION_SCHEMA!r}, got {schema!r}"
            )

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

        recomputed_closure_digest = validate_and_hash_lock_closure(
            payload.get("closure"), sm_source_digest, "compile"
        )
        if closure_digest != recomputed_closure_digest:
            raise ValueError(
                f"compile: closure_digest {closure_digest!r} does not match "
                f"recomputed closure digest {recomputed_closure_digest!r}"
            )

        if not isinstance(payload.get("package_files"), dict):
            raise ValueError("compile: package_files must be an object")

        embedded_source = payload.get("source")
        if not isinstance(embedded_source, str) or not embedded_source:
            raise ValueError("compile: missing or empty embedded source")
        embedded_digest = sha256_bytes(embedded_source.encode("utf-8"))
        if embedded_digest != sm_source_digest:
            raise ValueError(
                f"compile: embedded source digest {embedded_digest} does not match "
                f"source_map.source_digest {sm_source_digest}"
            )
        if expected_suite is not None:
            if embedded_source != expected_suite.workflow_source:
                raise ValueError(
                    f"compile: embedded source does not match fixture workflow {expected_suite.afl_file!r}"
                )
            if embedded_digest != expected_suite.workflow_sha256:
                raise ValueError(
                    f"compile: embedded source digest {embedded_digest} does not match "
                    f"fixture workflow {expected_suite.workflow_sha256}"
                )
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
    """Recursively scrub local home directory paths from all strings and JSON object keys."""
    if isinstance(value, str):
        return _redact_text(value)
    if isinstance(value, list):
        return [redact_value(item) for item in value]
    if isinstance(value, dict):
        redacted: dict[Any, Any] = {}
        for raw_key, raw_val in value.items():
            key = _redact_text(raw_key) if isinstance(raw_key, str) else raw_key
            if key in redacted:
                suffix = 2
                while f"{key} ({suffix})" in redacted:
                    suffix += 1
                key = f"{key} ({suffix})"
            redacted[key] = redact_value(raw_val)
        return redacted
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
    if compile_schema != EXPECTED_COMPILATION_SCHEMA:
        raise ValueError(
            f"retired or unsupported compile_schema {compile_schema!r}; "
            f"only current {EXPECTED_COMPILATION_SCHEMA!r} is permitted"
        )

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


def _copy_writable_tree(src: Path, dst: Path) -> None:
    """Copy a fixture directory into a temp tree with writable modes (safe in read-only sandboxes)."""
    shutil.copytree(src, dst, copy_function=shutil.copyfile)
    for root, dirs, files in os.walk(dst, topdown=True):
        os.chmod(root, 0o700)
        for d in dirs:
            p = os.path.join(root, d)
            if not os.path.islink(p):
                os.chmod(p, 0o700)
        for f in files:
            p = os.path.join(root, f)
            if not os.path.islink(p):
                os.chmod(p, 0o600)


def _paths_match(actual_raw: str, expected_path: Path, base_dir: Path | None = None) -> bool:
    actual = Path(actual_raw)
    if not actual.is_absolute() and base_dir is not None:
        actual = base_dir / actual
    return actual.resolve() == expected_path.resolve()


def _validate_target_entry(target: Any, label: str) -> dict[str, Any]:
    """Validate an afl-package/1 target entry and normalize it into Rust serde field order."""
    if not isinstance(target, dict):
        raise ValueError(f"{label}: target entry must be an object")
    kind = target.get("kind")
    keys = set(target.keys())
    if kind == "python":
        opt = {"libc"}
        missing = sorted(TARGET_PYTHON_REQ_KEYS - keys)
        extra = sorted(keys - (TARGET_PYTHON_REQ_KEYS | opt))
        if missing or extra:
            raise ValueError(
                f"{label}: python target keys mismatch (missing={missing}, extra={extra})"
            )
        os_name = target["os"]
        if os_name not in ("linux", "macos", "windows"):
            raise ValueError(f"{label}: invalid python target os {os_name!r}")
        if not isinstance(target["arch"], str) or not target["arch"]:
            raise ValueError(f"{label}: invalid python target arch")
        libc = target.get("libc")
        if os_name == "linux" and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: linux python target requires non-empty libc")
        if libc is not None and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: invalid python target libc {libc!r}")
        if not isinstance(target["python_abi"], str) or not target["python_abi"]:
            raise ValueError(f"{label}: invalid python_abi")
        for df in ("python_runtime_cas_sha256", "stdlib_cas_sha256", "uv_lock_sha256"):
            if not _is_sha256_digest(target[df]):
                raise ValueError(f"{label}: invalid python target {df}")
        if not isinstance(target["wheel_tags"], list) or not all(
            isinstance(t, str) and bool(t) for t in target["wheel_tags"]
        ):
            raise ValueError(f"{label}: invalid python target wheel_tags")
        for dlf in ("wheel_cas_digests", "native_deps_cas"):
            if not isinstance(target[dlf], list) or not all(
                _is_sha256_digest(d) for d in target[dlf]
            ):
                raise ValueError(f"{label}: invalid python target {dlf}")
        ordered: dict[str, Any] = {
            "kind": "python",
            "os": os_name,
            "arch": target["arch"],
        }
        if libc is not None:
            ordered["libc"] = libc
        ordered.update(
            {
                "python_abi": target["python_abi"],
                "python_runtime_cas_sha256": target["python_runtime_cas_sha256"],
                "stdlib_cas_sha256": target["stdlib_cas_sha256"],
                "wheel_tags": list(target["wheel_tags"]),
                "wheel_cas_digests": list(target["wheel_cas_digests"]),
                "native_deps_cas": list(target["native_deps_cas"]),
                "uv_lock_sha256": target["uv_lock_sha256"],
            }
        )
        return ordered
    if kind == "rust":
        opt = {"libc"}
        missing = sorted(TARGET_RUST_REQ_KEYS - keys)
        extra = sorted(keys - (TARGET_RUST_REQ_KEYS | opt))
        if missing or extra:
            raise ValueError(
                f"{label}: rust target keys mismatch (missing={missing}, extra={extra})"
            )
        os_name = target["os"]
        if os_name not in ("linux", "macos", "windows"):
            raise ValueError(f"{label}: invalid rust target os {os_name!r}")
        if not isinstance(target["arch"], str) or not target["arch"]:
            raise ValueError(f"{label}: invalid rust target arch")
        libc = target.get("libc")
        if os_name == "linux" and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: linux rust target requires non-empty libc")
        if libc is not None and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: invalid rust target libc {libc!r}")
        if not _is_sha256_digest(target["bin_cas_sha256"]):
            raise ValueError(f"{label}: invalid rust target bin_cas_sha256")
        if not isinstance(target["native_deps_cas"], list) or not all(
            _is_sha256_digest(d) for d in target["native_deps_cas"]
        ):
            raise ValueError(f"{label}: invalid rust target native_deps_cas")
        ordered = {
            "kind": "rust",
            "os": os_name,
            "arch": target["arch"],
        }
        if libc is not None:
            ordered["libc"] = libc
        ordered.update(
            {
                "bin_cas_sha256": target["bin_cas_sha256"],
                "native_deps_cas": list(target["native_deps_cas"]),
            }
        )
        return ordered
    if kind == "wasm":
        if keys != TARGET_WASM_KEYS:
            raise ValueError(
                f"{label}: wasm target keys mismatch "
                f"(missing={sorted(TARGET_WASM_KEYS - keys)}, extra={sorted(keys - TARGET_WASM_KEYS)})"
            )
        if target["os"] != "wasi" or target["target"] != "wasm32-wasip2":
            raise ValueError(f"{label}: invalid wasm target os/target")
        if not _is_sha256_digest(target["wit_world_digest"]) or not _is_sha256_digest(
            target["wasm_cas_sha256"]
        ):
            raise ValueError(f"{label}: invalid wasm target digest")
        return {
            "kind": "wasm",
            "os": "wasi",
            "target": "wasm32-wasip2",
            "wit_world_digest": target["wit_world_digest"],
            "wasm_cas_sha256": target["wasm_cas_sha256"],
        }
    raise ValueError(f"{label}: unknown target kind {kind!r}")


def validate_and_hash_lock_closure(
    closure: Any, expected_source_digest: str, label: str
) -> str:
    """Validate `afl-lock/1` closure structure and recompute canonical Rust closure_digest.

    Matches `crates/afl-ir/src/package.rs::Lock::new`:
    `sha256("afl-lock/1\\n" + serde_json::to_string(&closure))`.
    """
    if not isinstance(closure, dict):
        raise ValueError(f"{label}: closure must be an object")
    closure_keys = set(closure.keys())
    if closure_keys != LOCK_CLOSURE_KEYS:
        raise ValueError(
            f"{label}: closure keys mismatch "
            f"(missing={sorted(LOCK_CLOSURE_KEYS - closure_keys)}, "
            f"extra={sorted(closure_keys - LOCK_CLOSURE_KEYS)})"
        )
    source_digest = closure["source_digest"]
    if not _is_sha256_digest(source_digest):
        raise ValueError(f"{label}: invalid closure.source_digest {source_digest!r}")
    if source_digest != expected_source_digest:
        raise ValueError(
            f"{label}: closure.source_digest {source_digest!r} != "
            f"expected source digest {expected_source_digest!r}"
        )

    imports = closure["imports"]
    if not isinstance(imports, dict):
        raise ValueError(f"{label}: closure.imports must be an object")
    ordered_imports: dict[str, str] = {}
    for imp_key in sorted(imports.keys()):
        imp_val = imports[imp_key]
        if not isinstance(imp_key, str) or not imp_key:
            raise ValueError(f"{label}: closure.imports key must be non-empty string")
        if not isinstance(imp_val, str) or not PACKAGE_SELECTOR_RE.match(imp_val):
            raise ValueError(
                f"{label}: closure.imports[{imp_key!r}] invalid selector {imp_val!r}"
            )
        ordered_imports[imp_key] = imp_val

    packages = closure["packages"]
    if not isinstance(packages, list) or len(packages) < LOCK_MIN_PACKAGES:
        raise ValueError(
            f"{label}: closure.packages must be an array with at least {LOCK_MIN_PACKAGES} entries, "
            f"got {len(packages) if isinstance(packages, list) else type(packages).__name__}"
        )
    ordered_packages: list[dict[str, Any]] = []
    seen_selectors: set[str] = set()
    for idx, pkg in enumerate(packages):
        pkg_ctx = f"{label}: closure.packages[{idx}]"
        if not isinstance(pkg, dict):
            raise ValueError(f"{pkg_ctx} must be an object")
        pkg_keys = set(pkg.keys())
        if pkg_keys != LOCK_PACKAGE_KEYS:
            raise ValueError(
                f"{pkg_ctx} keys mismatch "
                f"(missing={sorted(LOCK_PACKAGE_KEYS - pkg_keys)}, "
                f"extra={sorted(pkg_keys - LOCK_PACKAGE_KEYS)})"
            )
        selector = pkg["selector"]
        if not isinstance(selector, str) or not PACKAGE_SELECTOR_RE.match(selector):
            raise ValueError(f"{pkg_ctx}.selector invalid: {selector!r}")
        if selector in seen_selectors:
            raise ValueError(f"{pkg_ctx}.selector duplicate: {selector!r}")
        seen_selectors.add(selector)

        pkg_path = pkg["path"]
        if pkg_path is not None and (not isinstance(pkg_path, str) or not pkg_path):
            raise ValueError(f"{pkg_ctx}.path must be null or non-empty string")
        pkg_src_digest = pkg["source_digest"]
        if not _is_sha256_digest(pkg_src_digest):
            raise ValueError(f"{pkg_ctx}.source_digest invalid: {pkg_src_digest!r}")

        deps = pkg["dependencies"]
        if not isinstance(deps, list):
            raise ValueError(f"{pkg_ctx}.dependencies must be an array")
        seen_deps: set[str] = set()
        for dep in deps:
            if not isinstance(dep, str) or not PACKAGE_SELECTOR_RE.match(dep):
                raise ValueError(f"{pkg_ctx}.dependencies invalid selector: {dep!r}")
            if dep in seen_deps:
                raise ValueError(f"{pkg_ctx}.dependencies duplicate selector: {dep!r}")
            seen_deps.add(dep)
        sorted_deps = sorted(seen_deps)
        if deps != sorted_deps:
            raise ValueError(f"{pkg_ctx}.dependencies must be canonically sorted")

        artifacts = pkg["artifacts"]
        if not isinstance(artifacts, list):
            raise ValueError(f"{pkg_ctx}.artifacts must be an array")
        ordered_artifacts: list[dict[str, str]] = []
        for aidx, art in enumerate(artifacts):
            if not isinstance(art, dict) or set(art.keys()) != LOCK_ARTIFACT_KEYS:
                raise ValueError(f"{pkg_ctx}.artifacts[{aidx}] must have path and digest")
            if not isinstance(art["path"], str) or not art["path"]:
                raise ValueError(f"{pkg_ctx}.artifacts[{aidx}].path invalid")
            if not _is_sha256_digest(art["digest"]):
                raise ValueError(f"{pkg_ctx}.artifacts[{aidx}].digest invalid")
            ordered_artifacts.append({"path": art["path"], "digest": art["digest"]})

        targets = pkg["targets"]
        if not isinstance(targets, list):
            raise ValueError(f"{pkg_ctx}.targets must be an array")
        ordered_targets = [
            _validate_target_entry(t, f"{pkg_ctx}.targets[{tidx}]")
            for tidx, t in enumerate(targets)
        ]

        ordered_packages.append(
            {
                "selector": selector,
                "path": pkg_path,
                "source_digest": pkg_src_digest,
                "dependencies": sorted(seen_deps),
                "artifacts": ordered_artifacts,
                "targets": ordered_targets,
            }
        )

    canonical_closure = {
        "source_digest": source_digest,
        "imports": ordered_imports,
        "packages": ordered_packages,
    }
    encoded = json.dumps(canonical_closure, separators=(",", ":"), ensure_ascii=False)
    return sha256_bytes(f"{EXPECTED_LOCK_SCHEMA}\n{encoded}".encode("utf-8"))


def _validate_key_quorum(quorum: Any, label: str) -> dict[str, Any]:
    if not isinstance(quorum, dict):
        raise ValueError(f"{label}: expected quorum table")
    keys = set(quorum.keys())
    if keys != KEY_QUORUM_KEYS:
        raise ValueError(
            f"{label}: quorum keys mismatch "
            f"(missing={sorted(KEY_QUORUM_KEYS - keys)}, extra={sorted(keys - KEY_QUORUM_KEYS)})"
        )
    threshold = quorum["threshold"]
    if not _is_strict_int(threshold) or threshold < 1:
        raise ValueError(f"{label}: threshold must be positive integer, got {threshold!r}")
    key_map = quorum["keys"]
    if not isinstance(key_map, dict) or not key_map:
        raise ValueError(f"{label}: keys must be a non-empty table")
    for signer, pubkey in key_map.items():
        if not isinstance(signer, str) or not signer:
            raise ValueError(f"{label}: signer key must be non-empty string")
        if not isinstance(pubkey, str) or not ED25519_PUBKEY_RE.match(pubkey):
            raise ValueError(f"{label}: invalid ed25519 pubkey for {signer!r}: {pubkey!r}")
    if threshold > len(key_map):
        raise ValueError(
            f"{label}: threshold {threshold} exceeds available keys ({len(key_map)})"
        )
    return quorum


def _validate_trust_proofs(
    proofs: Any, quorum: dict[str, Any], label: str
) -> None:
    if not isinstance(proofs, list) or not proofs:
        raise ValueError(f"{label}: expected non-empty signature list")
    valid_signers: set[str] = set()
    for idx, proof in enumerate(proofs):
        if not isinstance(proof, dict) or set(proof.keys()) != TRUST_PROOF_KEYS:
            raise ValueError(f"{label}[{idx}]: proof must have signer and signature")
        signer = proof["signer"]
        sig = proof["signature"]
        if not isinstance(signer, str) or signer not in quorum["keys"]:
            raise ValueError(f"{label}[{idx}]: signer {signer!r} not in anchor quorum keys")
        if signer in valid_signers:
            raise ValueError(f"{label}[{idx}]: duplicate signature for signer {signer!r}")
        if not isinstance(sig, str) or not ED25519_SIG_RE.match(sig):
            raise ValueError(f"{label}[{idx}]: invalid ed25519 signature format")
        valid_signers.add(signer)
    if len(valid_signers) < quorum["threshold"]:
        raise ValueError(
            f"{label}: valid signer count {len(valid_signers)} < quorum threshold {quorum['threshold']}"
        )


def validate_trust_dev_init_output(
    cmd_res: dict[str, Any], trust_file: Path
) -> tuple[bool, str | None, str | None]:
    """Validate `af lang trust-dev-init --json` stdout and complete `DevTrust` + `afl-trust/1` artifact."""
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"trust-dev-init exited {cmd_res['exit_code']}: {detail}", None
    try:
        parsed = parse_json_strict(cmd_res["stdout"], "trust-dev-init")
        if not isinstance(parsed, dict):
            raise ValueError("trust-dev-init: expected JSON object")
        keys = set(parsed.keys())
        if keys != TRUST_INIT_OUT_KEYS:
            raise ValueError(
                f"trust-dev-init: keys mismatch "
                f"(missing={sorted(TRUST_INIT_OUT_KEYS - keys)}, "
                f"extra={sorted(keys - TRUST_INIT_OUT_KEYS)})"
            )
        trust_out = parsed["trust"]
        if not isinstance(trust_out, str) or not trust_out:
            raise ValueError("trust-dev-init: trust path must be a non-empty string")
        if not _paths_match(trust_out, trust_file):
            raise ValueError(
                f"trust-dev-init: trust path {trust_out!r} does not match expected {str(trust_file)!r}"
            )
        trust_bytes = _read_regular_bytes(trust_file)
        if not trust_bytes:
            raise ValueError("trust-dev-init: generated trust file is empty")
        try:
            doc = tomllib.loads(trust_bytes.decode("utf-8"))
        except (UnicodeDecodeError, tomllib.TOMLDecodeError) as exc:
            raise ValueError(f"trust-dev-init: invalid TOML in trust file: {exc}") from exc

        doc_keys = set(doc.keys())
        if doc_keys != DEV_TRUST_TOP_KEYS:
            raise ValueError(
                f"trust-dev-init: DevTrust keys mismatch "
                f"(missing={sorted(DEV_TRUST_TOP_KEYS - doc_keys)}, "
                f"extra={sorted(doc_keys - DEV_TRUST_TOP_KEYS)})"
            )
        if doc["schema"] != EXPECTED_UNSAFE_LOCAL_TRUST_SCHEMA:
            raise ValueError(
                f"trust-dev-init: expected trust file schema {EXPECTED_UNSAFE_LOCAL_TRUST_SCHEMA!r}, "
                f"got {doc['schema']!r}"
            )

        anchor = doc["anchor"]
        if not isinstance(anchor, dict):
            raise ValueError("trust-dev-init: trust file missing anchor table")
        anchor_keys = set(anchor.keys())
        if anchor_keys != TRUST_ANCHOR_KEYS:
            raise ValueError(
                f"trust-dev-init: anchor keys mismatch "
                f"(missing={sorted(TRUST_ANCHOR_KEYS - anchor_keys)}, "
                f"extra={sorted(anchor_keys - TRUST_ANCHOR_KEYS)})"
            )
        min_serial = anchor["minimum_serial"]
        if not _is_strict_int(min_serial) or min_serial < 1:
            raise ValueError(
                f"trust-dev-init: anchor.minimum_serial must be >= 1, got {min_serial!r}"
            )
        roots_quorum = _validate_key_quorum(anchor["roots"], "trust-dev-init: anchor.roots")
        admins_quorum = _validate_key_quorum(
            anchor["policy_admins"], "trust-dev-init: anchor.policy_admins"
        )

        inner_raw = doc["trust"]
        if not isinstance(inner_raw, str) or not inner_raw.strip():
            raise ValueError("trust-dev-init: trust file missing embedded trust document")
        try:
            inner = tomllib.loads(inner_raw)
        except tomllib.TOMLDecodeError as exc:
            raise ValueError(f"trust-dev-init: invalid embedded trust TOML: {exc}") from exc

        inner_keys = set(inner.keys())
        missing_inner = sorted(TRUST_BODY_REQ_KEYS - inner_keys)
        extra_inner = sorted(inner_keys - (TRUST_BODY_REQ_KEYS | TRUST_BODY_OPT_KEYS))
        if missing_inner or extra_inner:
            raise ValueError(
                f"trust-dev-init: embedded afl-trust/1 keys mismatch "
                f"(missing={missing_inner}, extra={extra_inner})"
            )
        if inner["schema"] != EXPECTED_TRUST_SCHEMA:
            raise ValueError(
                f"trust-dev-init: expected embedded trust schema {EXPECTED_TRUST_SCHEMA!r}, "
                f"got {inner['schema']!r}"
            )
        serial = inner["serial"]
        if not _is_strict_int(serial) or serial < 1 or serial < min_serial:
            raise ValueError(
                f"trust-dev-init: embedded serial {serial!r} must be >= {min_serial}"
            )
        expires_at = inner["expires_at"]
        if not isinstance(expires_at, str) or not expires_at:
            raise ValueError("trust-dev-init: embedded expires_at must be non-empty RFC 3339 string")
        try:
            parsed_expiry = datetime.fromisoformat(expires_at)
        except ValueError as exc:
            raise ValueError(
                f"trust-dev-init: embedded expires_at invalid RFC 3339 timestamp: {exc}"
            ) from exc
        if parsed_expiry.tzinfo is None:
            raise ValueError("trust-dev-init: embedded expires_at must include timezone offset")

        principals = inner["principals"]
        if not isinstance(principals, dict) or not principals:
            raise ValueError("trust-dev-init: embedded principals must be a non-empty table")
        seen_pubkeys: set[str] = set()
        for pname, pentry in principals.items():
            if not isinstance(pname, str) or not PRINCIPAL_RE.match(pname):
                raise ValueError(f"trust-dev-init: invalid principal name {pname!r}")
            if not isinstance(pentry, dict) or set(pentry.keys()) != TRUST_PRINCIPAL_KEYS:
                raise ValueError(f"trust-dev-init: principal {pname!r} must declare only pubkey")
            pk = pentry["pubkey"]
            if not isinstance(pk, str) or not ED25519_PUBKEY_RE.match(pk):
                raise ValueError(f"trust-dev-init: principal {pname!r} invalid pubkey {pk!r}")
            if pk in seen_pubkeys:
                raise ValueError(f"trust-dev-init: duplicate principal pubkey on {pname!r}")
            seen_pubkeys.add(pk)

        owners = inner["owners"]
        if not isinstance(owners, dict) or not owners:
            raise ValueError("trust-dev-init: embedded owners must be a non-empty table")
        for gname, members in owners.items():
            if not isinstance(gname, str) or not IDENTIFIER_RE.match(gname):
                raise ValueError(f"trust-dev-init: invalid owner group {gname!r}")
            if not isinstance(members, list) or not members:
                raise ValueError(f"trust-dev-init: owner group {gname!r} must be non-empty list")
            for member in members:
                if not isinstance(member, str) or member not in principals:
                    raise ValueError(
                        f"trust-dev-init: owner group {gname!r} references unknown principal {member!r}"
                    )

        workflows = inner["workflows"]
        if not isinstance(workflows, dict) or not workflows:
            raise ValueError("trust-dev-init: embedded workflows must be a non-empty table")
        for wname, wpol in workflows.items():
            if not isinstance(wname, str) or not IDENTIFIER_RE.match(wname):
                raise ValueError(f"trust-dev-init: invalid workflow identifier {wname!r}")
            if not isinstance(wpol, dict):
                raise ValueError(f"trust-dev-init: workflow {wname!r} must be a table")
            wkeys = set(wpol.keys())
            wmissing = sorted(TRUST_WORKFLOW_REQ_KEYS - wkeys)
            wextra = sorted(wkeys - (TRUST_WORKFLOW_REQ_KEYS | TRUST_WORKFLOW_OPT_KEYS))
            if wmissing or wextra:
                raise ValueError(
                    f"trust-dev-init: workflow {wname!r} keys mismatch "
                    f"(missing={wmissing}, extra={wextra})"
                )
            if not isinstance(wpol["repositories"], list) or not wpol["repositories"] or not all(
                isinstance(r, str) and bool(r) for r in wpol["repositories"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} repositories must be non-empty string list")
            if not isinstance(wpol["allowed_ops"], list) or not wpol["allowed_ops"] or not all(
                isinstance(op, str) and bool(op) for op in wpol["allowed_ops"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} allowed_ops must be non-empty string list")
            if type(wpol["allow_self_approval"]) is not bool:
                raise ValueError(f"trust-dev-init: workflow {wname!r} allow_self_approval must be bool")
            if not isinstance(wpol["quorum_group"], str) or wpol["quorum_group"] not in owners:
                raise ValueError(f"trust-dev-init: workflow {wname!r} quorum_group must reference owners")
            if not _is_strict_int(wpol["minimum_quorum"]) or wpol["minimum_quorum"] < 1:
                raise ValueError(f"trust-dev-init: workflow {wname!r} minimum_quorum must be >= 1")
            if not isinstance(wpol["required_groups"], list) or not all(
                isinstance(g, str) and g in owners for g in wpol["required_groups"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid required_groups")
            if not isinstance(wpol["protected_paths"], list) or not all(
                isinstance(p, str) and bool(p) for p in wpol["protected_paths"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid protected_paths")
            if "sole_operator" in wpol and (
                not isinstance(wpol["sole_operator"], str) or wpol["sole_operator"] not in principals
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} sole_operator must reference principals")
            if "all_of_groups" in wpol and (
                not isinstance(wpol["all_of_groups"], list)
                or not all(isinstance(g, str) and g in owners for g in wpol["all_of_groups"])
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid all_of_groups")
            if "protected_group" in wpol and (
                not isinstance(wpol["protected_group"], str) or wpol["protected_group"] not in owners
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid protected_group")
            if wpol["protected_paths"] and "protected_group" not in wpol:
                raise ValueError(f"trust-dev-init: workflow {wname!r} protected_paths requires protected_group")

        packages = inner["packages"]
        if not isinstance(packages, dict):
            raise ValueError("trust-dev-init: embedded packages must be a table")
        for pkg_name, pkg_pol in packages.items():
            if not isinstance(pkg_name, str) or not pkg_name or not isinstance(pkg_pol, dict):
                raise ValueError(f"trust-dev-init: invalid package policy entry {pkg_name!r}")
            pkeys = set(pkg_pol.keys())
            pmissing = sorted(TRUST_PACKAGE_REQ_KEYS - pkeys)
            pextra = sorted(pkeys - (TRUST_PACKAGE_REQ_KEYS | TRUST_PACKAGE_OPT_KEYS))
            if pmissing or pextra:
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} keys mismatch "
                    f"(missing={pmissing}, extra={pextra})"
                )

        for opt_map in TRUST_BODY_OPT_KEYS:
            if opt_map in inner and not isinstance(inner[opt_map], dict):
                raise ValueError(f"trust-dev-init: embedded {opt_map} must be a table")

        _validate_trust_proofs(
            inner["root_signatures"], roots_quorum, "trust-dev-init: root_signatures"
        )
        _validate_trust_proofs(
            inner["policy_admin_signatures"],
            admins_quorum,
            "trust-dev-init: policy_admin_signatures",
        )
        return True, None, sha256_bytes(trust_bytes)
    except (OSError, ValueError) as exc:
        return False, str(exc), None


def validate_pkg_lock_output(
    cmd_res: dict[str, Any], work_dir: Path, expected_source_digest: str
) -> tuple[bool, str | None, str | None]:
    """Validate `af lang pkg lock --json` stdout, `afl-lock/1` closure, and canonical closure_digest."""
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"pkg lock exited {cmd_res['exit_code']}: {detail}", None
    try:
        parsed = parse_json_strict(cmd_res["stdout"], "pkg lock")
        if not isinstance(parsed, dict):
            raise ValueError("pkg lock: expected JSON object")
        keys = set(parsed.keys())
        if keys != PKG_LOCK_OUT_KEYS:
            raise ValueError(
                f"pkg lock: keys mismatch "
                f"(missing={sorted(PKG_LOCK_OUT_KEYS - keys)}, "
                f"extra={sorted(keys - PKG_LOCK_OUT_KEYS)})"
            )
        lock_out = parsed["lock"]
        closure_digest = parsed["closure_digest"]
        if not isinstance(lock_out, str) or not lock_out:
            raise ValueError("pkg lock: lock path must be a non-empty string")
        expected_lock_path = work_dir / "afl.lock"
        if not _paths_match(lock_out, expected_lock_path, base_dir=work_dir):
            raise ValueError(
                f"pkg lock: lock path {lock_out!r} does not resolve to {str(expected_lock_path)!r}"
            )
        if not _is_sha256_digest(closure_digest):
            raise ValueError(f"pkg lock: invalid closure_digest {closure_digest!r}")

        lock_bytes = _read_regular_bytes(expected_lock_path)
        lock_doc = parse_json_strict(lock_bytes.decode("utf-8"), "afl.lock")
        if not isinstance(lock_doc, dict):
            raise ValueError("pkg lock: afl.lock must be a JSON object")
        lock_keys = set(lock_doc.keys())
        if lock_keys != LOCK_TOP_KEYS:
            raise ValueError(
                f"pkg lock: afl.lock keys mismatch "
                f"(missing={sorted(LOCK_TOP_KEYS - lock_keys)}, "
                f"extra={sorted(lock_keys - LOCK_TOP_KEYS)})"
            )
        if lock_doc["schema"] != EXPECTED_LOCK_SCHEMA:
            raise ValueError(
                f"pkg lock: expected afl.lock schema {EXPECTED_LOCK_SCHEMA!r}, got {lock_doc['schema']!r}"
            )
        recomputed_digest = validate_and_hash_lock_closure(
            lock_doc["closure"], expected_source_digest, "pkg lock: afl.lock"
        )
        if lock_doc["closure_digest"] != recomputed_digest:
            raise ValueError(
                f"pkg lock: afl.lock closure_digest {lock_doc['closure_digest']!r} != "
                f"recomputed closure digest {recomputed_digest!r}"
            )
        if closure_digest != recomputed_digest:
            raise ValueError(
                f"pkg lock: stdout closure_digest {closure_digest!r} != "
                f"recomputed closure digest {recomputed_digest!r}"
            )
        return True, None, recomputed_digest
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        return False, str(exc), None


def validate_pin_output(
    cmd_res: dict[str, Any],
    sc: GoldenScenario,
    work_dir: Path,
    trust_file: Path,
    state_dir: Path,
    *,
    expected_source_digest: str,
    expected_env_digest: str,
    expected_policy_digest: str,
    expected_trust_document_digest: str | None,
    expected_closure_digest: str | None,
) -> tuple[bool, str | None, str | None]:
    """Validate `af lang pin --json` unsafe-local `afl/pin@1` response and persisted pin state."""
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"pin exited {cmd_res['exit_code']}: {detail}", None
    try:
        if expected_trust_document_digest is None:
            raise ValueError("pin: prerequisite trust-dev-init did not produce a valid trust file")
        if expected_closure_digest is None:
            raise ValueError("pin: prerequisite pkg lock did not produce a valid afl.lock")

        parsed = parse_json_strict(cmd_res["stdout"], "pin")
        if not isinstance(parsed, dict):
            raise ValueError("pin: expected JSON object")
        keys = set(parsed.keys())
        if keys != PIN_OUT_KEYS:
            raise ValueError(
                f"pin: unexpected top-level keys {sorted(keys)}; expected exact "
                f"{sorted(PIN_OUT_KEYS)} (publication_pin is invalid for unsafe-local probe)"
            )
        pin_digest = parsed["pin_digest"]
        if not _is_sha256_digest(pin_digest):
            raise ValueError(f"pin: invalid pin_digest {pin_digest!r}")

        pin_obj = parsed["pin"]
        if not isinstance(pin_obj, dict):
            raise ValueError("pin: pin field must be a JSON object")
        pin_keys = set(pin_obj.keys())
        if pin_keys != PIN_OBJECT_KEYS:
            raise ValueError(
                f"pin: afl/pin@1 keys mismatch "
                f"(missing={sorted(PIN_OBJECT_KEYS - pin_keys)}, "
                f"extra={sorted(pin_keys - PIN_OBJECT_KEYS)})"
            )
        if pin_obj["schema"] != EXPECTED_PIN_SCHEMA:
            raise ValueError(
                f"pin: expected pin.schema {EXPECTED_PIN_SCHEMA!r}, got {pin_obj['schema']!r}"
            )

        for field_name, expected_path in (
            ("source", work_dir / sc.afl),
            ("env", work_dir / "afl.env.toml"),
            ("trust", trust_file),
            ("policy", work_dir / sc.policy),
        ):
            val = pin_obj[field_name]
            if not isinstance(val, str) or not val:
                raise ValueError(f"pin: pin.{field_name} must be a non-empty string")
            if not _paths_match(val, expected_path, base_dir=work_dir):
                raise ValueError(
                    f"pin: pin.{field_name} {val!r} does not match expected {str(expected_path)!r}"
                )

        for digest_field, expected_val in (
            ("source_digest", expected_source_digest),
            ("closure_digest", expected_closure_digest),
            ("environment_digest", expected_env_digest),
            ("trust_document_digest", expected_trust_document_digest),
            ("policy_digest", expected_policy_digest),
        ):
            val = pin_obj[digest_field]
            if val != expected_val:
                raise ValueError(
                    f"pin: pin.{digest_field} {val!r} != expected {expected_val!r}"
                )

        for digest_field in ("ir_digest", "trust_digest"):
            if not _is_sha256_digest(pin_obj[digest_field]):
                raise ValueError(f"pin: invalid pin.{digest_field} {pin_obj[digest_field]!r}")

        pin_hex = pin_digest.removeprefix("sha256:")
        persisted_path = state_dir / "afl" / f"pin-{pin_hex}"
        persisted_bytes = _read_regular_bytes(persisted_path)
        actual_persisted_digest = sha256_bytes(persisted_bytes)
        if actual_persisted_digest != pin_digest:
            raise ValueError(
                f"pin: persisted state digest {actual_persisted_digest} != pin_digest {pin_digest}"
            )
        persisted_doc = parse_json_strict(persisted_bytes.decode("utf-8"), "persisted pin")
        if not _strict_json_equal(persisted_doc, pin_obj):
            raise ValueError("pin: persisted pin object does not match emitted pin")
        return True, None, pin_digest
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        return False, str(exc), None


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
        _copy_writable_tree(suite_dir, work_dir)
        state_dir = tmp_path / "state"
        state_dir.mkdir(mode=0o700)
        probe_env = dict(os.environ, XDG_STATE_HOME=str(state_dir))
        trust_file = tmp_path / "dev-trust.toml"
        init_res = run_cmd(
            [af_bin, "lang", "trust-dev-init", "--unsafe-local-dev", "--out", str(trust_file), "--json"],
            work_dir,
            env=probe_env,
        )
        init_ok, init_err, trust_doc_digest = validate_trust_dev_init_output(init_res, trust_file)
        report["trust_dev_init"] = {
            "exit_code": init_res["exit_code"],
            "ok": init_ok,
            "trust_document_digest": trust_doc_digest,
            "error": init_err,
        }
        env_digest = sha256_bytes(_read_regular_bytes(work_dir / "afl.env.toml"))
        for sc in SCENARIOS[:2]:
            source_digest = sha256_bytes(_read_regular_bytes(work_dir / sc.afl))
            policy_digest = sha256_bytes(_read_regular_bytes(work_dir / sc.policy))
            lock_res = run_cmd(
                [af_bin, "lang", "pkg", "lock", sc.afl, "--json"],
                work_dir,
                env=probe_env,
            )
            lock_ok, lock_err, closure_digest = validate_pkg_lock_output(
                lock_res, work_dir, source_digest
            )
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
                env=probe_env,
            )
            pin_ok, pin_err, pin_digest = validate_pin_output(
                pin_res,
                sc,
                work_dir,
                trust_file,
                state_dir,
                expected_source_digest=source_digest,
                expected_env_digest=env_digest,
                expected_policy_digest=policy_digest,
                expected_trust_document_digest=trust_doc_digest,
                expected_closure_digest=closure_digest,
            )
            report["probes"].append(
                {
                    "id": sc.id,
                    "lock_ok": lock_ok,
                    "closure_digest": closure_digest,
                    "lock_error": lock_err,
                    "exit_code": pin_res["exit_code"],
                    "admitted": pin_ok,
                    "pin_digest": pin_digest,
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
    if args.compile_schema != EXPECTED_COMPILATION_SCHEMA:
        parser.error(
            f"--compile-schema must be {EXPECTED_COMPILATION_SCHEMA!r}; "
            f"retired or non-current schemas ({args.compile_schema!r}) are refused"
        )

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
