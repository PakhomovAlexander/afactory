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
import base64
import hashlib
import heapq
import json
import math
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
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


EXPECTED_DIAGNOSTICS_SCHEMA = "afl/diagnostics@1"
EXPECTED_COMPILATION_SCHEMA = "afl/compilation@6"
EXPECTED_IR_SCHEMA = "afl/ir@5"
EXPECTED_IR_AFL_VERSION = 1
EXPECTED_IR_OPT_MODE = "none"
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
IR_TOP_KEYS = frozenset(
    {
        "schema",
        "afl_version",
        "workflow_id",
        "ir_digest",
        "inputs",
        "outputs",
        "opcodes",
        "edges",
        "opt_mode",
    }
)
IR_INPUT_KEYS = frozenset({"name", "type", "range", "within", "default"})
IR_OUTPUT_KEYS = frozenset({"name", "value"})
IR_OPCODE_KEYS = frozenset({"path", "op", "operands"})
IR_EDGE_KEYS = frozenset({"from", "to"})
SOURCEMAP_KEYS = frozenset({"schema", "source_digest", "ir_digest", "spans"})
SOURCEMAP_LOCATION_KEYS = frozenset({"file", "line", "col", "byte_start", "byte_end"})
IDENTITY_OPCODES = frozenset(
    {
        "policy",
        "limits",
        "memory",
        "outputs",
        "context",
        "monitor",
        "let",
        "require",
        "escalate",
        "decide",
        "call",
        "subflow",
        "branch",
        "match",
        "cleanup",
        "hook",
        "parallel",
        "revise",
        "for",
        "for_each",
        "emit",
        "yield",
        "continue",
        "break",
        "abort",
    }
)
MONITOR_OPERAND_REQ_KEYS = frozenset(
    {
        "name",
        "mode",
        "every_ms",
        "max_events",
        "max_events_upper",
        "max_polls",
        "max_polls_upper",
        "watch",
        "event_binding",
        "handler_path",
        "until",
        "until_uses_event",
        "on_exhaust",
    }
)
MONITOR_GRANT_KEYS = frozenset(
    {"name", "authority", "scope", "targets", "max_sends", "expires_ms"}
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
TRUST_GRANT_REQ_KEYS = frozenset({"authority_group", "allowed_ops", "max_sends"})
TRUST_GRANT_OPT_KEYS = frozenset({"scope_keys"})
EFFECT_CLASS_ORDER = (
    "pure",
    "read_only",
    "sandbox_exec",
    "idempotent_notify",
    "cas_mutation",
    "reconcilable_mutation",
)
EFFECT_CLASS_INDEX = {name: idx for idx, name in enumerate(EFFECT_CLASS_ORDER)}
TRUST_LEVEL_VALUES = frozenset(
    {
        "Untrusted",
        "TaskOutput",
        "VerifiedOp",
        "PolicyLiteral",
        "HumanSigned",
        "Top",
    }
)
JCS_MAX_SAFE_INT = (1 << 53) - 1
U64_MAX = (1 << 64) - 1
I64_MIN = -(1 << 63)
I64_MAX = (1 << 63) - 1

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

SHA256_RE = re.compile(r"\Asha256:[0-9a-f]{64}\Z")
DECIMAL_USD_RE = re.compile(r"\A(0|[1-9][0-9]*)(\.[0-9]{0,17}[1-9])?\Z")
AF_VERSION_RE = re.compile(r"\Aaf[ \t]+\S+")
PACKAGE_SELECTOR_RE = re.compile(r"\A@(?:std|af|ext)/[a-z][a-z0-9_-]*@[1-9][0-9]*\Z")
ED25519_PUBKEY_RE = re.compile(r"\Aed25519:[0-9a-f]{64}\Z")
ED25519_SIG_RE = re.compile(r"\Aed25519:[A-Za-z0-9_-]{86}\Z")
PRINCIPAL_RE = re.compile(r"\Aprincipal:[a-z0-9_.@+-]+\Z")
IDENTIFIER_RE = re.compile(r"\A[A-Za-z0-9_.-]+\Z")
RFC3339_RE = re.compile(
    r"\A\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:[Zz]|[+-]\d{2}:\d{2})\Z"
)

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


def _is_u64(value: Any) -> bool:
    return type(value) is int and 0 <= value <= U64_MAX


def _is_pos_u64(value: Any) -> bool:
    return type(value) is int and 1 <= value <= U64_MAX


def _is_i64(value: Any) -> bool:
    return type(value) is int and I64_MIN <= value <= I64_MAX


def _is_sha256_digest(value: Any) -> bool:
    return isinstance(value, str) and bool(SHA256_RE.fullmatch(value))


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


def _parse_finite_float(token: str) -> float:
    val = float(token)
    if not math.isfinite(val):
        raise ValueError(f"non-finite JSON float literal {token!r}")
    if val == 0.0 and math.copysign(1.0, val) < 0:
        raise ValueError(f"negative-zero JSON float literal {token!r}")
    return val


SURROGATE_RE = re.compile(r"[\ud800-\udfff]")


def _reject_surrogates(value: Any, label: str) -> None:
    """Reject unpaired UTF-16 surrogate code points (U+D800..U+DFFF) across parsed JSON."""
    stack: list[Any] = [value]
    while stack:
        item = stack.pop()
        if isinstance(item, str):
            if SURROGATE_RE.search(item):
                raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON string")
        elif isinstance(item, dict):
            for k, v in item.items():
                if isinstance(k, str) and SURROGATE_RE.search(k):
                    raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON key")
                stack.append(v)
        elif isinstance(item, list):
            stack.extend(item)


def _sanitize_surrogate_str(text: str) -> str:
    if not SURROGATE_RE.search(text):
        return text
    return SURROGATE_RE.sub(lambda m: f"\\u{ord(m.group(0)):04x}", text)


def _sanitize_report_value(value: Any) -> Any:
    """Sanitize unpaired surrogates and any non-finite floats so RFC 8259 ASCII JSON output never fails."""
    if isinstance(value, str):
        return _sanitize_surrogate_str(value)
    if type(value) is float and not math.isfinite(value):
        return f"<non-finite-float:{value!r}>"
    if isinstance(value, list):
        return [_sanitize_report_value(item) for item in value]
    if isinstance(value, dict):
        return {
            (_sanitize_surrogate_str(k) if isinstance(k, str) else k): _sanitize_report_value(v)
            for k, v in value.items()
        }
    return value


def _write_stderr_line(message: str) -> None:
    line = _sanitize_surrogate_str(message) + "\n"
    enc = getattr(sys.stderr, "encoding", None) or "utf-8"
    try:
        line.encode(enc)
        sys.stderr.write(line)
    except UnicodeEncodeError:
        sys.stderr.write(line.encode(enc, errors="backslashreplace").decode(enc))
    sys.stderr.flush()


def parse_json_strict(raw: str, label: str) -> Any:
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError(f"{label}: empty JSON output")
    try:
        parsed = json.loads(
            raw,
            object_pairs_hook=_reject_duplicate_keys,
            parse_constant=_reject_nonfinite_constant,
            parse_float=_parse_finite_float,
        )
    except ValueError as exc:
        raise ValueError(f"{label}: malformed JSON: {exc}") from exc
    _reject_surrogates(parsed, label)
    return parsed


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
            text=False,
            timeout=timeout,
            check=False,
        )
        duration_ms = int((time.monotonic() - t0) * 1000)
        stdout_raw = proc.stdout or b""
        stderr_raw = proc.stderr or b""
        decode_errors: list[str] = []
        try:
            stdout_text = stdout_raw.decode("utf-8")
        except UnicodeDecodeError as exc:
            decode_errors.append(f"non-UTF-8 stdout ({exc})")
            stdout_text = stdout_raw.decode("utf-8", errors="replace")
        try:
            stderr_text = stderr_raw.decode("utf-8")
        except UnicodeDecodeError as exc:
            decode_errors.append(f"non-UTF-8 stderr ({exc})")
            stderr_text = stderr_raw.decode("utf-8", errors="replace")
        if decode_errors:
            err_msg = "; ".join(decode_errors)
            combined_stderr = f"{err_msg}: {stderr_text}".strip() if stderr_text else err_msg
            return {
                "cmd": cmd,
                "exit_code": proc.returncode if proc.returncode != 0 else 1,
                "raw_exit_code": proc.returncode,
                "decode_error": err_msg,
                "duration_ms": duration_ms,
                "stdout": stdout_text,
                "stderr": combined_stderr,
            }
        return {
            "cmd": cmd,
            "exit_code": proc.returncode,
            "duration_ms": duration_ms,
            "stdout": stdout_text,
            "stderr": stderr_text,
        }
    except subprocess.TimeoutExpired as exc:
        out_raw = (
            exc.stdout
            if isinstance(exc.stdout, bytes)
            else (exc.stdout.encode("utf-8") if isinstance(exc.stdout, str) else b"")
        )
        return {
            "cmd": cmd,
            "exit_code": 124,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": out_raw.decode("utf-8", errors="replace"),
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


def _validate_monitor_operands(operands: Any, label: str) -> None:
    if not isinstance(operands, dict):
        raise ValueError(f"{label}: monitor operands must be an object")
    keys = set(operands.keys())
    has_grant = "grant" in operands
    expected = MONITOR_OPERAND_REQ_KEYS | ({"grant"} if has_grant else set())
    if keys != expected:
        raise ValueError(
            f"{label}: monitor operands keys mismatch "
            f"(missing={sorted(expected - keys)}, extra={sorted(keys - expected)})"
        )
    if not isinstance(operands["name"], str):
        raise ValueError(f"{label}: monitor name must be a string")
    if operands["mode"] not in ("on_diff", "on_tick"):
        raise ValueError(f"{label}: invalid monitor mode {operands['mode']!r}")
    if not _is_pos_u64(operands["every_ms"]):
        raise ValueError(
            f"{label}: invalid monitor every_ms {operands['every_ms']!r} (must be 1..={U64_MAX})"
        )
    if has_grant:
        grant = operands["grant"]
        if not isinstance(grant, dict) or set(grant.keys()) != MONITOR_GRANT_KEYS:
            raise ValueError(f"{label}: invalid monitor grant object")
        if not isinstance(grant["name"], str) or not isinstance(grant["authority"], str):
            raise ValueError(f"{label}: invalid monitor grant name/authority")
        if not isinstance(grant["scope"], dict):
            raise ValueError(f"{label}: invalid monitor grant scope")
        targets = grant["targets"]
        if not isinstance(targets, list) or not targets or not all(isinstance(t, str) for t in targets):
            raise ValueError(f"{label}: invalid monitor grant targets")
        if not _is_pos_u64(grant["max_sends"]):
            raise ValueError(
                f"{label}: invalid monitor grant max_sends {grant['max_sends']!r} (must be 1..={U64_MAX})"
            )
        if not _is_pos_u64(grant["expires_ms"]):
            raise ValueError(
                f"{label}: invalid monitor grant expires_ms {grant['expires_ms']!r} (must be 1..={U64_MAX})"
            )


def _validate_call_operands(operands: Any, label: str) -> None:
    if not isinstance(operands, dict):
        raise ValueError(f"{label}: call operands must be an object")
    if "workspace_access" in operands:
        if operands.get("operation") != "@std/agent@1.run@1":
            raise ValueError(f"{label}: workspace_access is only valid on @std/agent@1.run@1")
        ws = operands["workspace_access"]
        ro = operands.get("read_only")
        if ws == "readonly":
            if ro is not True:
                raise ValueError(f"{label}: readonly workspace_access requires read_only=true")
        elif ws == "readwrite":
            if ro is not False:
                raise ValueError(f"{label}: readwrite workspace_access requires read_only=false")
        else:
            raise ValueError(f"{label}: invalid workspace_access {ws!r}")


def validate_and_hash_identity_ir(ir: Any, label: str) -> str:
    """Validate `afl/ir@5` identity IR matching `crates/afl-ir/src/model.rs::Ir::check_identity`
    and recompute `ir_digest` with an empty digest slot via `Ir::compute_digest`.
    """
    if not isinstance(ir, dict):
        raise ValueError(f"{label}: missing or non-object ir")
    ir_keys = set(ir.keys())
    if ir_keys != IR_TOP_KEYS:
        raise ValueError(
            f"{label}: ir keys mismatch "
            f"(missing={sorted(IR_TOP_KEYS - ir_keys)}, extra={sorted(ir_keys - IR_TOP_KEYS)})"
        )
    if (
        ir["schema"] != EXPECTED_IR_SCHEMA
        or not _is_strict_int(ir["afl_version"])
        or ir["afl_version"] != EXPECTED_IR_AFL_VERSION
        or ir["opt_mode"] != EXPECTED_IR_OPT_MODE
    ):
        raise ValueError(
            f"{label}: expected {EXPECTED_IR_SCHEMA!r} (afl_version=1, opt_mode='none'), "
            f"got schema={ir['schema']!r}, afl_version={ir['afl_version']!r}, opt_mode={ir['opt_mode']!r}"
        )
    workflow_id = ir["workflow_id"]
    if not isinstance(workflow_id, str) or not IDENTIFIER_RE.fullmatch(workflow_id):
        raise ValueError(f"{label}: invalid ir.workflow_id {workflow_id!r}")
    claimed_digest = ir["ir_digest"]
    if not _is_sha256_digest(claimed_digest):
        raise ValueError(f"{label}: invalid ir.ir_digest {claimed_digest!r}")

    inputs = ir["inputs"]
    if not isinstance(inputs, list):
        raise ValueError(f"{label}: ir.inputs must be a list")
    for idx, field in enumerate(inputs):
        if (
            not isinstance(field, dict)
            or set(field.keys()) != IR_INPUT_KEYS
            or not isinstance(field["name"], str)
            or not isinstance(field["type"], dict)
            or (field["range"] is not None and not isinstance(field["range"], list))
            or (field["within"] is not None and not isinstance(field["within"], str))
            or (field["default"] is not None and not isinstance(field["default"], dict))
        ):
            raise ValueError(f"{label}: invalid ir.inputs[{idx}] declaration")

    outputs = ir["outputs"]
    if not isinstance(outputs, list):
        raise ValueError(f"{label}: ir.outputs must be a list")
    for idx, field in enumerate(outputs):
        if (
            not isinstance(field, dict)
            or set(field.keys()) != IR_OUTPUT_KEYS
            or not isinstance(field["name"], str)
            or not isinstance(field["value"], dict)
        ):
            raise ValueError(f"{label}: invalid ir.outputs[{idx}] declaration")

    opcodes = ir["opcodes"]
    if not isinstance(opcodes, list):
        raise ValueError(f"{label}: ir.opcodes must be a list")
    ordered_opcodes: list[dict[str, Any]] = []
    for idx, opcode in enumerate(opcodes):
        if (
            not isinstance(opcode, dict)
            or set(opcode.keys()) != IR_OPCODE_KEYS
            or not isinstance(opcode["path"], str)
            or not isinstance(opcode["op"], str)
            or opcode["op"] not in IDENTITY_OPCODES
            or not isinstance(opcode["operands"], (dict, list))
        ):
            raise ValueError(f"{label}: invalid ir.opcodes[{idx}]")
        if opcode["op"] == "monitor":
            _validate_monitor_operands(opcode["operands"], f"{label}: ir.opcodes[{idx}]")
        elif opcode["op"] == "call":
            _validate_call_operands(opcode["operands"], f"{label}: ir.opcodes[{idx}]")
        ordered_opcodes.append(
            {
                "path": opcode["path"],
                "op": opcode["op"],
                "operands": opcode["operands"],
            }
        )

    edges = ir["edges"]
    if not isinstance(edges, list):
        raise ValueError(f"{label}: ir.edges must be a list")
    ordered_edges: list[dict[str, str]] = []
    for idx, edge in enumerate(edges):
        if (
            not isinstance(edge, dict)
            or set(edge.keys()) != IR_EDGE_KEYS
            or not isinstance(edge["from"], str)
            or not isinstance(edge["to"], str)
        ):
            raise ValueError(f"{label}: invalid ir.edges[{idx}]")
        ordered_edges.append({"from": edge["from"], "to": edge["to"]})

    # Recompute Ir::compute_digest: serialize in exact Rust struct declaration order with
    # ir_digest == "" and preserved key order inside serde_json::Value fields (preserve_order).
    rebuilt_ir = {
        "schema": ir["schema"],
        "afl_version": ir["afl_version"],
        "workflow_id": workflow_id,
        "ir_digest": "",
        "inputs": inputs,
        "outputs": outputs,
        "opcodes": ordered_opcodes,
        "edges": ordered_edges,
        "opt_mode": ir["opt_mode"],
    }
    try:
        encoded = json.dumps(
            rebuilt_ir, separators=(",", ":"), ensure_ascii=False, allow_nan=False
        ).encode("utf-8")
    except UnicodeEncodeError as exc:
        raise ValueError(f"{label}: ir contains non-UTF-8-encodable surrogate code point") from exc
    recomputed = sha256_bytes(encoded)
    if claimed_digest != recomputed:
        raise ValueError(
            f"{label}: ir.ir_digest {claimed_digest!r} does not match "
            f"recomputed IR digest {recomputed!r}"
        )
    return recomputed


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

        ir_digest = validate_and_hash_identity_ir(payload.get("ir"), "compile")
        entry["ir_digest"] = ir_digest

        source_map = payload.get("source_map")
        if not isinstance(source_map, dict):
            raise ValueError("compile: missing or non-object source_map")
        sm_keys = set(source_map.keys())
        if sm_keys != SOURCEMAP_KEYS:
            raise ValueError(
                f"compile: source_map keys mismatch "
                f"(missing={sorted(SOURCEMAP_KEYS - sm_keys)}, "
                f"extra={sorted(sm_keys - SOURCEMAP_KEYS)})"
            )
        spans = source_map.get("spans")
        if not isinstance(spans, dict):
            raise ValueError("compile: source_map.spans must be an object")
        for span_key, loc in spans.items():
            if (
                not isinstance(span_key, str)
                or not isinstance(loc, dict)
                or set(loc.keys()) != SOURCEMAP_LOCATION_KEYS
                or not isinstance(loc["file"], str)
                or not _is_u64(loc["line"])
                or not _is_u64(loc["col"])
                or not _is_u64(loc["byte_start"])
                or not _is_u64(loc["byte_end"])
            ):
                raise ValueError(f"compile: invalid source_map.spans[{span_key!r}] location")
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
        if not _is_u64(seq):
            errors.append(f"{ctx}: events[{idx}].sequence invalid: {seq!r}")
            return errors
        if not _is_u64(boot):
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
    *,
    seed_start: int = 1,
    seed_end: int | None = None,
) -> dict[str, Any]:
    """Fail-closed validation of `af lang test ... --json` (`afl/sim-test-report@2`)."""
    expected_seed_start = seed_start
    expected_seed_end = seeds if seed_end is None else seed_end
    valid_seed_range = (
        _is_pos_u64(expected_seed_start)
        and _is_pos_u64(expected_seed_end)
        and expected_seed_start <= expected_seed_end
    )
    seed_count = (expected_seed_end - expected_seed_start + 1) if valid_seed_range else 0
    expected_unique = (
        len(expected_suite.cases) * seed_count
        if expected_suite is not None
        else sc.expected_cases * seed_count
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

    if not valid_seed_range:
        errors.append(
            f"simulation: invalid expected seed range {expected_seed_start!r}..={expected_seed_end!r} "
            f"(must satisfy 1 <= seed_start <= seed_end <= {U64_MAX})"
        )
        summary["errors"] = errors
        summary["error"] = "; ".join(errors[:5])
        return summary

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
    if not _is_strict_int(seed_start) or seed_start != expected_seed_start:
        errors.append(
            f"simulation: expected seed_start={expected_seed_start}, got {seed_start!r}"
        )
    if not _is_strict_int(seed_end) or seed_end != expected_seed_end:
        errors.append(
            f"simulation: expected seed_end={expected_seed_end}, got {seed_end!r}"
        )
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
    max_diag_sample = 5

    seen_pairs: set[tuple[str, str, int]] = set()
    valid_expected_seen: set[tuple[str, str, int]] = set()
    seen_by_case: dict[str, int] = {}
    passed_unique_pairs: set[tuple[str, str, int]] = set()
    duplicate_count = 0
    duplicate_sample: list[tuple[str, str, int]] = []
    extra_count = 0
    per_case_error_count = 0
    per_case_error_samples: list[str] = []
    denial_checked = 0
    denial_writes = 0
    reconciliations_total = 0
    recovery_seed_8: dict[str, int] | None = None
    observed_cost_count = 0
    observed_cost_all_true = True

    def _record_case_error(msg: str) -> None:
        nonlocal per_case_error_count
        per_case_error_count += 1
        if len(per_case_error_samples) < max_diag_sample:
            per_case_error_samples.append(msg)

    for idx, case in enumerate(cases):
        if not isinstance(case, dict):
            _record_case_error(f"simulation: cases[{idx}] must be an object")
            continue
        case_keys = set(case.keys())
        if case_keys != CASE_REPORT_KEYS:
            if len(per_case_error_samples) < max_diag_sample:
                missing_keys = sorted(CASE_REPORT_KEYS - case_keys)
                extra_keys = heapq.nsmallest(max_diag_sample, case_keys - CASE_REPORT_KEYS)
                _record_case_error(
                    f"simulation: cases[{idx}] keys mismatch "
                    f"(missing={missing_keys}, extra={extra_keys})"
                )
            else:
                per_case_error_count += 1
            continue

        name = case["name"]
        seed = case["seed"]
        ctx = f"{sc.id}/{name}@seed={seed}"

        name_is_str = isinstance(name, str)
        seed_is_int = _is_strict_int(seed)
        seed_in_range = seed_is_int and (expected_seed_start <= seed <= expected_seed_end)

        if not name_is_str:
            _record_case_error(f"simulation: cases[{idx}] unexpected case name {name!r}")
            continue
        if not seed_is_int:
            if name not in expected_by_name:
                _record_case_error(f"simulation: cases[{idx}] unexpected case name {name!r}")
            _record_case_error(
                f"{ctx}: seed {seed!r} out of expected range {expected_seed_start}..={expected_seed_end}"
            )
            continue

        # Record every well-typed (file, case, seed) pair BEFORE checking expected_by_name
        # so unexpected case names and out-of-range integer seeds are reflected in unexpected-pair
        # and duplicate accounting (bounded to <= max_diag_sample diagnostic samples).
        pair_file = suite_file if suite_file_is_str else "<invalid-file>"
        pair = (pair_file, name, seed)
        if pair in seen_pairs:
            duplicate_count += 1
            if pair not in duplicate_sample:
                if len(duplicate_sample) < max_diag_sample:
                    duplicate_sample.append(pair)
                    duplicate_sample.sort()
                elif pair < duplicate_sample[-1]:
                    duplicate_sample[-1] = pair
                    duplicate_sample.sort()
            continue
        seen_pairs.add(pair)

        is_expected_pair = (
            suite_file_is_str
            and suite_file == expected_suite.sim_file
            and name in expected_by_name
            and seed_in_range
        )
        if is_expected_pair:
            valid_expected_seen.add(pair)
            seen_by_case[name] = seen_by_case.get(name, 0) + 1
        else:
            extra_count += 1

        if name not in expected_by_name:
            _record_case_error(f"simulation: cases[{idx}] unexpected case name {name!r}")
            if not seed_in_range:
                _record_case_error(
                    f"{ctx}: seed {seed!r} out of expected range {expected_seed_start}..={expected_seed_end}"
                )
            continue
        if not seed_in_range:
            _record_case_error(
                f"{ctx}: seed {seed!r} out of expected range {expected_seed_start}..={expected_seed_end}"
            )
            continue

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
            if not _is_u64(case[field_name]):
                case_errors.append(f"{ctx}: invalid {field_name}={case[field_name]!r}")
        if not _is_i64(case["utc_ms"]):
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
                observed_cost_count += 1
                if not cost["paid_budget_verified"]:
                    observed_cost_all_true = False
            for usd_field in ("settled_ceiling_usd", "outstanding_ceiling_usd"):
                usd_val = cost[usd_field]
                if not isinstance(usd_val, str) or not DECIMAL_USD_RE.fullmatch(usd_val):
                    case_errors.append(f"{ctx}: invalid cost.{usd_field}={usd_val!r}")

        counts = case["counts"]
        valid_counts = (
            isinstance(counts, dict)
            and set(counts.keys()) == COUNT_KEYS
            and all(_is_u64(counts[k]) for k in COUNT_FIELDS)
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
            for err_msg in case_errors:
                _record_case_error(err_msg)
        elif is_expected_pair:
            passed_unique_pairs.add(pair)

    # Aggregate completeness diagnostics: always emitted (never truncated by per-case or duplicate spam)
    # and computed in strictly O(|expected_cases| + |observed_cases|) time without full-set sorting.
    aggregate_errors: list[str] = []

    if duplicate_count > 0:
        sample = ", ".join(f"{f}:{c}@{s}" for f, c, s in duplicate_sample)
        pair_word = "pair" if duplicate_count == 1 else "pairs"
        aggregate_errors.append(
            f"simulation: {duplicate_count} duplicate (file, case, seed) {pair_word} "
            f"(e.g. {sample})"
        )

    missing_count = expected_unique - len(valid_expected_seen)
    if missing_count > 0:
        missing_sample: list[tuple[str, str, int]] = []
        # Select at most max_diag_sample lexicographically smallest expected case names that still
        # have missing seeds, in O(|expected_by_name| log 5) without sorting all expected names.
        candidate_names = heapq.nsmallest(
            max_diag_sample,
            (cname for cname in expected_by_name if seen_by_case.get(cname, 0) < seed_count),
        )
        for cname in candidate_names:
            s = expected_seed_start
            while len(missing_sample) < max_diag_sample and s <= expected_seed_end:
                cand = (expected_suite.sim_file, cname, s)
                if cand not in valid_expected_seen:
                    missing_sample.append(cand)
                s += 1
            if len(missing_sample) >= max_diag_sample:
                break
        sample = ", ".join(f"{f}:{c}@{s}" for f, c, s in missing_sample)
        aggregate_errors.append(
            f"simulation: missing {missing_count} expected (file, case, seed) pairs "
            f"(e.g. {sample})"
        )

    if extra_count > 0:
        # Linear-time O(|observed_cases| log 5) selection of the 5 smallest unexpected pairs
        # (never sort all N unexpected pairs).
        extra_sample = heapq.nsmallest(
            max_diag_sample, (p for p in seen_pairs if p not in valid_expected_seen)
        )
        sample = ", ".join(f"{f}:{c}@{s}" for f, c, s in extra_sample)
        aggregate_errors.append(
            f"simulation: unexpected {extra_count} (file, case, seed) pairs (e.g. {sample})"
        )

    if len(passed_unique_pairs) != expected_unique:
        aggregate_errors.append(
            f"simulation: expected {expected_unique} unique passing pairs, got {len(passed_unique_pairs)}"
        )

    if (
        sc.id == RECOVERY_SCENARIO_ID
        and expected_seed_start <= RECOVERY_SEED <= expected_seed_end
        and recovery_seed_8 is None
    ):
        aggregate_errors.append(
            f"simulation: missing seed {RECOVERY_SEED} recovery case {RECOVERY_CASE_NAME!r}"
        )

    if (
        type(paid_budget_verified) is bool
        and observed_cost_count > 0
        and observed_cost_count == len(cases)
        and observed_cost_all_true != paid_budget_verified
    ):
        aggregate_errors.append(
            f"simulation: top-level paid_budget_verified={paid_budget_verified!r} disagrees with "
            f"per-case cost.paid_budget_verified"
        )

    all_errors: list[str] = list(errors)
    all_errors.extend(per_case_error_samples)
    if per_case_error_count > len(per_case_error_samples):
        omitted = per_case_error_count - len(per_case_error_samples)
        err_word = "error" if omitted == 1 else "errors"
        all_errors.append(f"simulation: {omitted} additional per-case {err_word} omitted")
    all_errors.extend(aggregate_errors)

    summary["unique_passes"] = len(passed_unique_pairs)
    summary["duplicate_pairs"] = duplicate_count
    summary["missing_pairs"] = missing_count
    summary["denial_escalation_cases_checked"] = denial_checked
    summary["denial_escalation_writes"] = denial_writes
    summary["reconciliations_total"] = reconciliations_total
    summary["recovery_seed_8"] = recovery_seed_8
    summary["errors"] = all_errors
    if all_errors:
        summary["error"] = "; ".join(all_errors[:5])
        if len(all_errors) > 5:
            summary["error"] += f" (+{len(all_errors) - 5} more)"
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


def validate_offline_trust(af_bin: str) -> dict[str, Any]:
    """Verify offline trust initialization, RFC 8032 Ed25519 signatures, deep trust values,
    and canonical trust-preimage digest using isolated temporary state (safe in read-only checkouts).
    """
    summary: dict[str, Any] = {
        "passed": False,
        "exit_code": None,
        "preimage_exit_code": None,
        "trust_document_digest": None,
        "trust_digest": None,
        "preimage_digest": None,
        "error": None,
    }
    with tempfile.TemporaryDirectory(prefix="af-golden-trust-") as tmp:
        tmp_path = Path(tmp)
        state_dir = tmp_path / "state"
        state_dir.mkdir(mode=0o700)
        trust_env = dict(os.environ, XDG_STATE_HOME=str(state_dir))
        trust_file = tmp_path / "dev-trust.toml"
        init_res = run_cmd(
            [
                af_bin,
                "lang",
                "trust-dev-init",
                "--unsafe-local-dev",
                "--out",
                str(trust_file),
                "--json",
            ],
            tmp_path,
            env=trust_env,
        )
        summary["exit_code"] = init_res["exit_code"]
        init_ok, init_err, trust_doc_digest, trust_digest = validate_trust_dev_init_output(
            init_res, trust_file
        )
        summary["trust_document_digest"] = trust_doc_digest
        summary["trust_digest"] = trust_digest
        if not init_ok:
            summary["error"] = init_err
            return summary

        try:
            doc = tomllib.loads(_read_regular_bytes(trust_file).decode("utf-8"))
            inner_raw = doc["trust"]
            inner_file = tmp_path / "embedded-trust.toml"
            inner_file.write_text(inner_raw, encoding="utf-8")
        except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError, KeyError) as exc:
            summary["error"] = f"trust-preimage setup failed: {exc}"
            return summary

        preimage_res = run_cmd(
            [af_bin, "lang", "trust-preimage", str(inner_file)],
            tmp_path,
            env=trust_env,
        )
        summary["preimage_exit_code"] = preimage_res["exit_code"]
        if preimage_res["exit_code"] != 0:
            detail = (preimage_res["stderr"] or preimage_res["stdout"] or "nonzero exit").strip()[:300]
            summary["error"] = f"trust-preimage exited {preimage_res['exit_code']}: {detail}"
            return summary
        preimage_out = preimage_res["stdout"]
        if not preimage_out:
            summary["error"] = "trust-preimage returned empty stdout"
            return summary
        preimage_digest = sha256_bytes(preimage_out.encode("utf-8"))
        summary["preimage_digest"] = preimage_digest
        if preimage_digest != trust_digest:
            summary["error"] = (
                f"trust-preimage digest {preimage_digest} != verified trust_digest {trust_digest}"
            )
            return summary

        summary["passed"] = True
        return summary


def run_offline(
    af_bin: str,
    suite_dir: Path,
    seeds: int,
    compile_schema: str = EXPECTED_COMPILATION_SCHEMA,
    redact: bool = False,
) -> dict[str, Any]:
    if not _is_pos_u64(seeds):
        raise ValueError(f"seeds must be a positive u64 integer (1..={U64_MAX}), got {seeds!r}")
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

    trust_verification = validate_offline_trust(af_bin)
    if not trust_verification["passed"]:
        top_errors.append(
            f"trust_verification: {trust_verification['error'] or 'failed'}"
        )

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
        "trust_verification": trust_verification,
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

        # 5. Always exercise and validate recovery seed 8 even when --seeds < 8.
        recovery_probe_passed = True
        if sc.id == RECOVERY_SCENARIO_ID:
            if seeds >= RECOVERY_SEED:
                recovery_seed_8 = entry["simulation"]["recovery_seed_8"]
                recovery_probe_passed = recovery_seed_8 is not None
            else:
                rec_sim = run_cmd(
                    [
                        af_bin,
                        "lang",
                        "test",
                        sc.sim,
                        "--faults",
                        "--seed",
                        f"{RECOVERY_SEED}..{RECOVERY_SEED}",
                        "--env",
                        env_file,
                        "--policy",
                        sc.policy,
                        "--json",
                    ],
                    suite_dir,
                    timeout=180,
                )
                entry["recovery_seed_8_probe"] = validate_simulation_report(
                    rec_sim,
                    sc,
                    expected_suite,
                    1,
                    compiled_ir_digest,
                    seed_start=RECOVERY_SEED,
                    seed_end=RECOVERY_SEED,
                )
                recovery_seed_8 = entry["recovery_seed_8_probe"]["recovery_seed_8"]
                recovery_probe_passed = bool(
                    entry["recovery_seed_8_probe"]["passed"]
                    and recovery_seed_8 is not None
                )

        entry["passed"] = bool(
            entry["fixture"]["passed"]
            and entry["check"]["passed"]
            and entry["compile"]["passed"]
            and entry["scaffold_mocks"]["passed"]
            and entry["simulation"]["passed"]
            and recovery_probe_passed
        )

        unique_passes_by_scenario[sc.id] = entry["simulation"]["unique_passes"]
        results["scenarios"].append(entry)

    total_unique_passes = sum(unique_passes_by_scenario.values())
    results["actual_total_unique_passes"] = total_unique_passes
    if total_unique_passes != results["expected_total_unique_passes"]:
        top_errors.append(
            f"total unique passes mismatch: expected {results['expected_total_unique_passes']}, "
            f"got {total_unique_passes}"
        )
    if recovery_seed_8 is None:
        top_errors.append(
            f"missing required recovery reconciliation evidence for {RECOVERY_SCENARIO_ID} seed {RECOVERY_SEED}"
        )

    scenarios_passed = sum(1 for s in results["scenarios"] if s["passed"])
    results["summary"] = {
        "scenarios_total": len(SCENARIOS),
        "scenarios_passed": scenarios_passed,
        "trust_verification_passed": trust_verification["passed"],
        "unique_passes_by_scenario": unique_passes_by_scenario,
        "total_unique_passes": total_unique_passes,
        "expected_total_unique_passes": results["expected_total_unique_passes"],
        "recovery_seed_8": recovery_seed_8,
    }
    results["passed"] = bool(
        version_ok
        and trust_verification["passed"]
        and recovery_seed_8 is not None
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
        if not isinstance(imp_val, str) or not PACKAGE_SELECTOR_RE.fullmatch(imp_val):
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
        if not isinstance(selector, str) or not PACKAGE_SELECTOR_RE.fullmatch(selector):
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
            if not isinstance(dep, str) or not PACKAGE_SELECTOR_RE.fullmatch(dep):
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
    try:
        encoded = json.dumps(
            canonical_closure, separators=(",", ":"), ensure_ascii=False, allow_nan=False
        )
        return sha256_bytes(f"{EXPECTED_LOCK_SCHEMA}\n{encoded}".encode("utf-8"))
    except UnicodeEncodeError as exc:
        raise ValueError(
            f"{label}: closure contains non-UTF-8-encodable surrogate code point"
        ) from exc


_ED_P = (1 << 255) - 19
_ED_L = (1 << 252) + 27742317777372353535851937790883648493
_ED_D = (-121665 * pow(121666, _ED_P - 2, _ED_P)) % _ED_P
_ED_I = pow(2, (_ED_P - 1) // 4, _ED_P)
_ED_BY = (4 * pow(5, _ED_P - 2, _ED_P)) % _ED_P
_ED_BX = 15112221349535400772501151409588531511454012693041857206046113283949847762202
_ED_IDENT = (0, 1, 1, 0)
_ED_B = (_ED_BX, _ED_BY, 1, (_ED_BX * _ED_BY) % _ED_P)


def _ed_add(
    p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]
) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    a = ((y1 - x1) * (y2 - x2)) % _ED_P
    b = ((y1 + x1) * (y2 + x2)) % _ED_P
    c = (t1 * 2 * _ED_D * t2) % _ED_P
    d = (z1 * 2 * z2) % _ED_P
    e = (b - a) % _ED_P
    f = (d - c) % _ED_P
    g = (d + c) % _ED_P
    h = (b + a) % _ED_P
    return ((e * f) % _ED_P, (g * h) % _ED_P, (f * g) % _ED_P, (e * h) % _ED_P)


def _ed_scalarmult(
    point: tuple[int, int, int, int], scalar: int
) -> tuple[int, int, int, int]:
    acc = _ED_IDENT
    addend = point
    k = scalar
    while k > 0:
        if k & 1:
            acc = _ed_add(acc, addend)
        addend = _ed_add(addend, addend)
        k >>= 1
    return acc


def _ed_equal(
    p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]
) -> bool:
    x1, y1, z1, _ = p1
    x2, y2, z2, _ = p2
    return (x1 * z2 - x2 * z1) % _ED_P == 0 and (y1 * z2 - y2 * z1) % _ED_P == 0


def _ed_is_small_order(point: tuple[int, int, int, int]) -> bool:
    p2 = _ed_add(point, point)
    p4 = _ed_add(p2, p2)
    p8 = _ed_add(p4, p4)
    return _ed_equal(p8, _ED_IDENT)


def _ed_decode_point(raw: bytes) -> tuple[int, int, int, int] | None:
    if len(raw) != 32:
        return None
    y_int = int.from_bytes(raw, "little")
    sign = y_int >> 255
    y = y_int & ((1 << 255) - 1)
    if y >= _ED_P:
        return None
    u = (y * y - 1) % _ED_P
    v = (_ED_D * y * y + 1) % _ED_P
    x = (
        u
        * pow(v, 3, _ED_P)
        * pow((u * pow(v, 7, _ED_P)) % _ED_P, (_ED_P - 5) // 8, _ED_P)
    ) % _ED_P
    vx2 = (v * x * x) % _ED_P
    if vx2 == (-u) % _ED_P:
        x = (x * _ED_I) % _ED_P
    elif vx2 != u:
        return None
    if x == 0 and sign == 1:
        return None
    if (x & 1) != sign:
        x = (_ED_P - x) % _ED_P
    return (x, y, 1, (x * y) % _ED_P)


def _ed_decode_pubkey(encoded: Any, label: str) -> tuple[bytes, tuple[int, int, int, int]]:
    if not isinstance(encoded, str) or not ED25519_PUBKEY_RE.fullmatch(encoded):
        raise ValueError(f"{label}: invalid ed25519 pubkey {encoded!r}")
    raw = bytes.fromhex(encoded[8:])
    point = _ed_decode_point(raw)
    if point is None:
        raise ValueError(f"{label}: non-canonical or off-curve ed25519 pubkey")
    if _ed_is_small_order(point):
        raise ValueError(f"{label}: weak small-order ed25519 pubkey")
    return raw, point


def _ed_verify_strict(pubkey_encoded: str, sig_encoded: Any, message: bytes) -> bool:
    """Strict RFC 8032 / ed25519-dalek verify_strict (no cofactor, canonical R/A, non-weak, S < L)."""
    try:
        pub_raw, pub_point = _ed_decode_pubkey(pubkey_encoded, "pubkey")
    except ValueError:
        return False
    if not isinstance(sig_encoded, str) or not ED25519_SIG_RE.fullmatch(sig_encoded):
        return False
    sig_b64 = sig_encoded[8:]
    try:
        sig_raw = base64.urlsafe_b64decode(sig_b64 + "==")
    except ValueError:
        return False
    if (
        len(sig_raw) != 64
        or base64.urlsafe_b64encode(sig_raw).rstrip(b"=").decode("ascii") != sig_b64
    ):
        return False
    r_bytes = sig_raw[:32]
    s = int.from_bytes(sig_raw[32:], "little")
    if s >= _ED_L:
        return False
    r_point = _ed_decode_point(r_bytes)
    if r_point is None or _ed_is_small_order(r_point):
        return False
    k = int.from_bytes(hashlib.sha512(r_bytes + pub_raw + message).digest(), "little") % _ED_L
    return _ed_equal(_ed_scalarmult(_ED_B, s), _ed_add(r_point, _ed_scalarmult(pub_point, k)))


def _canonical_json_bytes(value: Any) -> bytes:
    """RFC 8785 / af_contracts::canonical_json::canonicalize for trust Body signing preimage."""
    if value is None:
        return b"null"
    if type(value) is bool:
        return b"true" if value else b"false"
    if _is_strict_int(value):
        if abs(value) > JCS_MAX_SAFE_INT:
            raise ValueError(f"canonical JSON integer exceeds interoperable range: {value}")
        return str(value).encode("ascii")
    if isinstance(value, str):
        if SURROGATE_RE.search(value):
            raise ValueError("canonical JSON string contains unpaired UTF-16 surrogate")
        return json.dumps(value, ensure_ascii=False).encode("utf-8")
    if isinstance(value, list):
        return b"[" + b",".join(_canonical_json_bytes(item) for item in value) + b"]"
    if isinstance(value, dict):
        for k in value:
            if not isinstance(k, str) or SURROGATE_RE.search(k):
                raise ValueError("canonical JSON key contains invalid or surrogate character")
        items = sorted(value.items(), key=lambda kv: kv[0].encode("utf-16-be"))
        parts = [
            json.dumps(k, ensure_ascii=False).encode("utf-8") + b":" + _canonical_json_bytes(v)
            for k, v in items
        ]
        return b"{" + b",".join(parts) + b"}"
    raise ValueError(f"unsupported canonical JSON value type: {type(value).__name__}")


def _validate_glob_pattern(pattern: Any, label: str) -> str:
    """Validate a protected-path glob faithfully mirroring `globset 0.4.18`
    (`GlobBuilder::new(pat).literal_separator(true).backslash_escape(false).build()`).
    """
    if not isinstance(pattern, str) or SURROGATE_RE.search(pattern):
        raise ValueError(f"{label}: invalid protected path pattern {pattern!r}")
    n = len(pattern)
    brace_depth = 0
    idx = 0
    while idx < n:
        ch = pattern[idx]
        idx += 1
        if ch == "[":
            # Exact mirror of globset-0.4.18/src/glob.rs Parser::parse_class
            # with allow_unclosed_class=false and backslash_escape=false.
            if idx < n and pattern[idx] in ("!", "^"):
                idx += 1
            ranges: list[list[str]] = []
            first = True
            in_range = False
            closed = False
            while idx < n:
                c = pattern[idx]
                idx += 1
                if c == "]":
                    if first:
                        ranges.append(["]", "]"])
                    else:
                        closed = True
                        break
                elif c == "-":
                    if first:
                        ranges.append(["-", "-"])
                    elif in_range:
                        start = ranges[-1][0]
                        if ord("-") < ord(start):
                            raise ValueError(
                                f"{label}: invalid descending character range [{start}--] "
                                f"in glob pattern {pattern!r}"
                            )
                        ranges[-1][1] = "-"
                        in_range = False
                    else:
                        in_range = True
                else:
                    if in_range:
                        start = ranges[-1][0]
                        if ord(c) < ord(start):
                            raise ValueError(
                                f"{label}: invalid descending character range [{start}-{c}] "
                                f"in glob pattern {pattern!r}"
                            )
                        ranges[-1][1] = c
                    else:
                        ranges.append([c, c])
                    in_range = False
                first = False
            if not closed:
                raise ValueError(f"{label}: unclosed character class in glob pattern {pattern!r}")
        elif ch == "{":
            brace_depth += 1
        elif ch == "}":
            if brace_depth == 0:
                raise ValueError(f"{label}: unmatched '}}' in glob pattern {pattern!r}")
            brace_depth -= 1
    if brace_depth != 0:
        raise ValueError(f"{label}: unclosed brace alternation in glob pattern {pattern!r}")
    return pattern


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
    distinct_raw: set[bytes] = set()
    for signer, pubkey in key_map.items():
        if not isinstance(signer, str) or not signer:
            raise ValueError(f"{label}: signer key must be non-empty string")
        raw, _ = _ed_decode_pubkey(pubkey, f"{label}.keys[{signer!r}]")
        if raw in distinct_raw:
            raise ValueError(f"{label}: duplicate public key in quorum for {signer!r}")
        distinct_raw.add(raw)
    if threshold > len(distinct_raw):
        raise ValueError(
            f"{label}: threshold {threshold} exceeds available keys ({len(distinct_raw)})"
        )
    return quorum


def _validate_trust_proofs(
    proofs: Any, quorum: dict[str, Any], message: bytes, label: str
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
        if not isinstance(sig, str) or not ED25519_SIG_RE.fullmatch(sig):
            raise ValueError(f"{label}[{idx}]: invalid ed25519 signature format")
        if not _ed_verify_strict(quorum["keys"][signer], sig, message):
            raise ValueError(
                f"{label}[{idx}]: ed25519 signature verification failed for signer {signer!r}"
            )
        valid_signers.add(signer)
    if len(valid_signers) < quorum["threshold"]:
        raise ValueError(
            f"{label}: valid signer count {len(valid_signers)} < quorum threshold {quorum['threshold']}"
        )


def validate_trust_dev_init_output(
    cmd_res: dict[str, Any], trust_file: Path
) -> tuple[bool, str | None, str | None, str | None]:
    """Validate `af lang trust-dev-init --json` stdout, complete `DevTrust` + `afl-trust/1` schema,
    and cryptographic Ed25519 proofs over the canonical trust body.

    Returns `(ok, error, trust_document_digest, trust_digest)`.
    """
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"trust-dev-init exited {cmd_res['exit_code']}: {detail}", None, None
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
        if not _is_strict_int(min_serial) or min_serial < 1 or min_serial > JCS_MAX_SAFE_INT:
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
        if not _is_strict_int(serial) or serial < 1 or serial < min_serial or serial > JCS_MAX_SAFE_INT:
            raise ValueError(
                f"trust-dev-init: embedded serial {serial!r} must be >= {min_serial}"
            )
        expires_at = inner["expires_at"]
        if not isinstance(expires_at, str) or not RFC3339_RE.fullmatch(expires_at):
            raise ValueError("trust-dev-init: embedded expires_at must be valid RFC 3339 string")
        try:
            parsed_expiry = datetime.fromisoformat(expires_at)
        except ValueError as exc:
            raise ValueError(
                f"trust-dev-init: embedded expires_at invalid RFC 3339 timestamp: {exc}"
            ) from exc
        if parsed_expiry.tzinfo is None:
            raise ValueError("trust-dev-init: embedded expires_at must include timezone offset")
        if parsed_expiry <= datetime.now(timezone.utc):
            raise ValueError(f"trust-dev-init: embedded trust document expired at {expires_at!r}")

        principals = inner["principals"]
        if not isinstance(principals, dict) or not principals:
            raise ValueError("trust-dev-init: embedded principals must be a non-empty table")
        seen_pubkeys: set[bytes] = set()
        normalized_principals: dict[str, dict[str, str]] = {}
        for pname, pentry in principals.items():
            if not isinstance(pname, str) or not PRINCIPAL_RE.fullmatch(pname):
                raise ValueError(f"trust-dev-init: invalid principal name {pname!r}")
            if not isinstance(pentry, dict) or set(pentry.keys()) != TRUST_PRINCIPAL_KEYS:
                raise ValueError(f"trust-dev-init: principal {pname!r} must declare only pubkey")
            pk = pentry["pubkey"]
            pk_raw, _ = _ed_decode_pubkey(pk, f"trust-dev-init: principal {pname!r}")
            if pk_raw in seen_pubkeys:
                raise ValueError(f"trust-dev-init: duplicate principal pubkey on {pname!r}")
            seen_pubkeys.add(pk_raw)
            normalized_principals[pname] = {"pubkey": pk}

        owners = inner["owners"]
        if not isinstance(owners, dict) or not owners:
            raise ValueError("trust-dev-init: embedded owners must be a non-empty table")
        normalized_owners: dict[str, list[str]] = {}
        for gname, members in owners.items():
            if not isinstance(gname, str) or not IDENTIFIER_RE.fullmatch(gname):
                raise ValueError(f"trust-dev-init: invalid owner group {gname!r}")
            if not isinstance(members, list) or not members:
                raise ValueError(f"trust-dev-init: owner group {gname!r} must be non-empty list")
            for member in members:
                if not isinstance(member, str) or member not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: owner group {gname!r} references unknown principal {member!r}"
                    )
            normalized_owners[gname] = sorted(set(members))

        workflows = inner["workflows"]
        if not isinstance(workflows, dict) or not workflows:
            raise ValueError("trust-dev-init: embedded workflows must be a non-empty table")
        normalized_workflows: dict[str, dict[str, Any]] = {}
        for wname, wpol in workflows.items():
            if not isinstance(wname, str) or not IDENTIFIER_RE.fullmatch(wname):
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
            if not isinstance(wpol["quorum_group"], str) or wpol["quorum_group"] not in normalized_owners:
                raise ValueError(f"trust-dev-init: workflow {wname!r} quorum_group must reference owners")
            if (
                not _is_strict_int(wpol["minimum_quorum"])
                or wpol["minimum_quorum"] < 1
                or wpol["minimum_quorum"] > JCS_MAX_SAFE_INT
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} minimum_quorum must be >= 1")
            if not isinstance(wpol["required_groups"], list) or not all(
                isinstance(g, str) and g in normalized_owners for g in wpol["required_groups"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid required_groups")
            if not isinstance(wpol["protected_paths"], list):
                raise ValueError(f"trust-dev-init: workflow {wname!r} protected_paths must be list")
            for pp in wpol["protected_paths"]:
                _validate_glob_pattern(pp, f"trust-dev-init: workflow {wname!r} protected_paths")
            if "sole_operator" in wpol and (
                not isinstance(wpol["sole_operator"], str)
                or wpol["sole_operator"] not in normalized_principals
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} sole_operator must reference principals")
            if "all_of_groups" in wpol and (
                not isinstance(wpol["all_of_groups"], list)
                or not all(isinstance(g, str) and g in normalized_owners for g in wpol["all_of_groups"])
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid all_of_groups")
            if "protected_group" in wpol and (
                not isinstance(wpol["protected_group"], str)
                or wpol["protected_group"] not in normalized_owners
            ):
                raise ValueError(f"trust-dev-init: workflow {wname!r} invalid protected_group")
            if wpol["protected_paths"] and "protected_group" not in wpol:
                raise ValueError(f"trust-dev-init: workflow {wname!r} protected_paths requires protected_group")
            normalized_workflows[wname] = {
                "repositories": sorted(set(wpol["repositories"])),
                "allowed_ops": sorted(set(wpol["allowed_ops"])),
                "allow_self_approval": wpol["allow_self_approval"],
                "sole_operator": wpol.get("sole_operator"),
                "quorum_group": wpol["quorum_group"],
                "minimum_quorum": wpol["minimum_quorum"],
                "required_groups": sorted(set(wpol["required_groups"])),
                "all_of_groups": sorted(set(wpol.get("all_of_groups", []))),
                "protected_group": wpol.get("protected_group"),
                "protected_paths": sorted(set(wpol["protected_paths"])),
            }

        packages = inner["packages"]
        if not isinstance(packages, dict):
            raise ValueError("trust-dev-init: embedded packages must be a table")
        normalized_packages: dict[str, dict[str, Any]] = {}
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
            p_ops = pkg_pol["allowed_ops"]
            if not isinstance(p_ops, list) or not all(isinstance(op, str) and bool(op) for op in p_ops):
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} allowed_ops must be list of non-empty strings"
                )
            p_effects = pkg_pol["allowed_effect_classes"]
            if not isinstance(p_effects, list) or not all(
                isinstance(ec, str) and ec in EFFECT_CLASS_INDEX for ec in p_effects
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} allowed_effect_classes must be list of "
                    f"valid EffectClass values {list(EFFECT_CLASS_ORDER)}"
                )
            p_paths = pkg_pol.get("protected_paths", [])
            if not isinstance(p_paths, list):
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} protected_paths must be list of strings"
                )
            for pp in p_paths:
                _validate_glob_pattern(pp, f"trust-dev-init: package {pkg_name!r} protected_paths")
            p_max_trust = pkg_pol.get("max_output_trust")
            if "max_output_trust" in pkg_pol and (
                not isinstance(p_max_trust, str) or p_max_trust not in TRUST_LEVEL_VALUES
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} max_output_trust must be one of "
                    f"{sorted(TRUST_LEVEL_VALUES)}, got {p_max_trust!r}"
                )
            p_attest = pkg_pol.get("allowed_attestations", [])
            if not isinstance(p_attest, list) or not all(
                isinstance(att, str) and bool(att) for att in p_attest
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_name!r} allowed_attestations must be list of non-empty strings"
                )
            normalized_packages[pkg_name] = {
                "allowed_ops": sorted(set(p_ops)),
                "allowed_effect_classes": sorted(
                    set(p_effects), key=lambda ec: EFFECT_CLASS_INDEX[ec]
                ),
                "protected_paths": sorted(set(p_paths)),
                "max_output_trust": p_max_trust if "max_output_trust" in pkg_pol else None,
                "allowed_attestations": sorted(set(p_attest)),
            }

        normalized_identity_dir: dict[str, str] = {}
        if "identity_directory" in inner:
            id_dir = inner["identity_directory"]
            if not isinstance(id_dir, dict):
                raise ValueError("trust-dev-init: embedded identity_directory must be a table")
            for alias, princ in id_dir.items():
                if not isinstance(alias, str) or not alias:
                    raise ValueError(
                        f"trust-dev-init: embedded identity_directory key must be non-empty string, got {alias!r}"
                    )
                if not isinstance(princ, str) or princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded identity_directory[{alias!r}] must reference a declared principal, got {princ!r}"
                    )
                normalized_identity_dir[alias] = princ

        normalized_payee_dir: dict[str, str] = {}
        if "payee_directory" in inner:
            payee_dir = inner["payee_directory"]
            if not isinstance(payee_dir, dict):
                raise ValueError("trust-dev-init: embedded payee_directory must be a table")
            for payee, princ in payee_dir.items():
                if not isinstance(payee, str) or not payee:
                    raise ValueError(
                        f"trust-dev-init: embedded payee_directory key must be non-empty string, got {payee!r}"
                    )
                if not isinstance(princ, str) or princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded payee_directory[{payee!r}] must reference a declared principal, got {princ!r}"
                    )
                normalized_payee_dir[payee] = princ

        normalized_delegates: dict[str, list[str]] = {}
        if "requester_delegates" in inner:
            req_del = inner["requester_delegates"]
            if not isinstance(req_del, dict):
                raise ValueError("trust-dev-init: embedded requester_delegates must be a table")
            for req_princ, delegates in req_del.items():
                if not isinstance(req_princ, str) or req_princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded requester_delegates key {req_princ!r} must reference a declared principal"
                    )
                if not isinstance(delegates, list) or not delegates:
                    raise ValueError(
                        f"trust-dev-init: embedded requester_delegates[{req_princ!r}] must be non-empty list of principals"
                    )
                for dprinc in delegates:
                    if not isinstance(dprinc, str) or dprinc not in normalized_principals:
                        raise ValueError(
                            f"trust-dev-init: embedded requester_delegates[{req_princ!r}] references unknown principal {dprinc!r}"
                        )
                normalized_delegates[req_princ] = sorted(set(delegates))

        normalized_grants: dict[str, dict[str, dict[str, Any]]] = {}
        if "grants" in inner:
            grants_map = inner["grants"]
            if not isinstance(grants_map, dict):
                raise ValueError("trust-dev-init: embedded grants must be a table")
            for gw_name, wf_grants in grants_map.items():
                if not isinstance(gw_name, str) or not gw_name or not isinstance(wf_grants, dict):
                    raise ValueError(
                        f"trust-dev-init: embedded grants[{gw_name!r}] must be a table of grants"
                    )
                norm_wf_grants: dict[str, dict[str, Any]] = {}
                for g_name, g_entry in wf_grants.items():
                    if not isinstance(g_name, str) or not g_name or not isinstance(g_entry, dict):
                        raise ValueError(
                            f"trust-dev-init: embedded grants[{gw_name!r}][{g_name!r}] must be a table"
                        )
                    gkeys = set(g_entry.keys())
                    gmissing = sorted(TRUST_GRANT_REQ_KEYS - gkeys)
                    gextra = sorted(gkeys - (TRUST_GRANT_REQ_KEYS | TRUST_GRANT_OPT_KEYS))
                    if gmissing or gextra:
                        raise ValueError(
                            f"trust-dev-init: grant {gw_name}.{g_name} keys mismatch "
                            f"(missing={gmissing}, extra={gextra})"
                        )
                    if not isinstance(g_entry["authority_group"], str) or not g_entry["authority_group"]:
                        raise ValueError(
                            f"trust-dev-init: grant {gw_name}.{g_name} authority_group must be non-empty string"
                        )
                    if not isinstance(g_entry["allowed_ops"], list) or not all(
                        isinstance(op, str) and bool(op) for op in g_entry["allowed_ops"]
                    ):
                        raise ValueError(
                            f"trust-dev-init: grant {gw_name}.{g_name} allowed_ops must be list of non-empty strings"
                        )
                    max_sends = g_entry["max_sends"]
                    if not _is_strict_int(max_sends) or max_sends < 0 or max_sends > JCS_MAX_SAFE_INT:
                        raise ValueError(
                            f"trust-dev-init: grant {gw_name}.{g_name} max_sends must be non-negative integer, got {max_sends!r}"
                        )
                    scope_keys = g_entry.get("scope_keys", [])
                    if not isinstance(scope_keys, list) or not all(
                        isinstance(sk, str) and bool(sk) for sk in scope_keys
                    ):
                        raise ValueError(
                            f"trust-dev-init: grant {gw_name}.{g_name} scope_keys must be list of non-empty strings"
                        )
                    norm_wf_grants[g_name] = {
                        "authority_group": g_entry["authority_group"],
                        "allowed_ops": sorted(set(g_entry["allowed_ops"])),
                        "max_sends": max_sends,
                        "scope_keys": sorted(set(scope_keys)),
                    }
                normalized_grants[gw_name] = norm_wf_grants

        canonical_body: dict[str, Any] = {
            "schema": inner["schema"],
            "serial": serial,
            "expires_at": expires_at,
            "principals": normalized_principals,
            "owners": normalized_owners,
            "workflows": normalized_workflows,
            "packages": normalized_packages,
            "identity_directory": normalized_identity_dir,
            "payee_directory": normalized_payee_dir,
            "requester_delegates": normalized_delegates,
        }
        if normalized_grants:
            canonical_body["grants"] = normalized_grants

        signing_preimage = _canonical_json_bytes(canonical_body)
        _validate_trust_proofs(
            inner["root_signatures"],
            roots_quorum,
            signing_preimage,
            "trust-dev-init: root_signatures",
        )
        _validate_trust_proofs(
            inner["policy_admin_signatures"],
            admins_quorum,
            signing_preimage,
            "trust-dev-init: policy_admin_signatures",
        )
        return True, None, sha256_bytes(trust_bytes), sha256_bytes(signing_preimage)
    except (OSError, ValueError) as exc:
        return False, str(exc), None, None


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
    expected_trust_digest: str | None,
    expected_closure_digest: str | None,
) -> tuple[bool, str | None, str | None]:
    """Validate `af lang pin --json` unsafe-local `afl/pin@1` response and persisted pin state."""
    if cmd_res["exit_code"] != 0:
        detail = (cmd_res["stderr"] or cmd_res["stdout"] or "nonzero exit").strip()[:300]
        return False, f"pin exited {cmd_res['exit_code']}: {detail}", None
    try:
        if expected_trust_document_digest is None or expected_trust_digest is None:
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
            ("trust_digest", expected_trust_digest),
            ("trust_document_digest", expected_trust_document_digest),
            ("policy_digest", expected_policy_digest),
        ):
            val = pin_obj[digest_field]
            if val != expected_val:
                raise ValueError(
                    f"pin: pin.{digest_field} {val!r} != expected {expected_val!r}"
                )

        if not _is_sha256_digest(pin_obj["ir_digest"]):
            raise ValueError(f"pin: invalid pin.ir_digest {pin_obj['ir_digest']!r}")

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
        init_ok, init_err, trust_doc_digest, trust_digest = validate_trust_dev_init_output(
            init_res, trust_file
        )
        report["trust_dev_init"] = {
            "exit_code": init_res["exit_code"],
            "ok": init_ok,
            "trust_document_digest": trust_doc_digest,
            "trust_digest": trust_digest,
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
                expected_trust_digest=trust_digest,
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
    if args.seeds > U64_MAX:
        parser.error(f"--seeds must be <= {U64_MAX}")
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

    safe_result = _sanitize_report_value(result)
    encoded = json.dumps(safe_result, indent=2, ensure_ascii=True, allow_nan=False)
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(encoded + "\n", encoding="utf-8")
    print(encoded)

    if not result.get("passed"):
        failure_reasons: list[str] = list(result.get("errors") or [])
        for sc in result.get("scenarios", []):
            if not sc.get("passed"):
                for step in (
                    "fixture",
                    "check",
                    "compile",
                    "scaffold_mocks",
                    "simulation",
                    "recovery_seed_8_probe",
                ):
                    step_res = sc.get(step)
                    if isinstance(step_res, dict) and not step_res.get("passed"):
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
        bounded_reasons = [str(r) for r in failure_reasons[:6]] or [
            "golden suite validation failed"
        ]
        if args.redact:
            bounded_reasons = [_redact_text(r) for r in bounded_reasons]
        stderr_payload = _sanitize_report_value(
            {
                "error": "golden e2e harness failed",
                "errors": bounded_reasons,
            }
        )
        _write_stderr_line(
            json.dumps(stderr_payload, ensure_ascii=True, allow_nan=False)
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
