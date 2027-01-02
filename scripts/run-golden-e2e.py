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
import unicodedata
from dataclasses import dataclass
from json.encoder import encode_basestring, encode_basestring_ascii
from pathlib import Path
from typing import Any


EXPECTED_DIAGNOSTICS_SCHEMA = "afl/diagnostics@1"
EXPECTED_COMPILATION_SCHEMA = "afl/compilation@8"
EXPECTED_IR_SCHEMA = "afl/ir@7"
EXPECTED_TOOL_CONTRACT = "afl.tools/1"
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

DIAGNOSTICS_TOP_KEYS = frozenset(
    {"schema", "source_digest", "error_count", "warning_count", "diagnostics"}
)
SCAFFOLD_MOCKS_ITEM_KEYS = frozenset({"source", "ir_digest", "mocks"})
SUITE_FIXTURE_TOP_KEYS = frozenset(
    {"schema", "scenario", "mocks_mode", "policy", "trust", "cases"}
)
SUITE_FIXTURE_TRUST_REQ_KEYS = frozenset({"owners"})
SUITE_FIXTURE_TRUST_OPT_KEYS = frozenset(
    {"identity_directory", "payee_directory", "grant_delegations"}
)
SUITE_FIXTURE_CASE_REQ_KEYS = frozenset({"name", "run_meta", "inputs", "mocks", "expect"})
SUITE_FIXTURE_CASE_OPT_KEYS = frozenset({"bytestore_fixtures", "cumulative_diff_proofs"})
SUITE_FIXTURE_EXPECT_REQ_KEYS = frozenset({"status"})
SUITE_FIXTURE_EXPECT_OPT_KEYS = frozenset(
    {
        "reason",
        "error_code",
        "outputs",
        "audited_dropped_signers",
        "valid_quorum_count",
        "events_observed",
        "derived_for_batch",
        "within_grant_limit",
    }
)
SUITE_FIXTURE_DELEGATION_KEYS = frozenset(
    {"authority_group", "allowed_ops", "max_sends", "scope_keys"}
)
SUITE_FIXTURE_RUN_META_REQ_KEYS = frozenset({"started_by", "start_time"})
SUITE_FIXTURE_RUN_META_OPT_KEYS = frozenset({"requested_by", "requester_attestation"})
SUITE_FIXTURE_ATTESTATION_REQ_KEYS = frozenset({"nonce", "verified"})
SUITE_FIXTURE_ATTESTATION_OPT_KEYS = frozenset({"status"})
VALID_ATTESTATION_STATUSES = frozenset({"ok", "missing", "stale", "replayed"})
SUITE_FIXTURE_DECISION_PROOF_KEYS = frozenset({"schema", "signatures"})
EXPECTED_DECISION_PROOF_SCHEMA = "afl/sim-decision-proof@2"
SUITE_FIXTURE_CUMULATIVE_DIFF_KEYS = frozenset(
    {"schema", "repo", "base_sha", "head_sha", "objects"}
)
EXPECTED_CUMULATIVE_DIFF_SCHEMA = "afl/sim-cumulative-diff@2"
SUITE_FIXTURE_GIT_OBJECT_KEYS = frozenset({"kind", "data"})
VALID_GIT_OBJECT_KINDS = frozenset({"commit", "tree", "blob"})
MAX_CUMULATIVE_DIFF_OBJECTS = 10_000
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
IR_OPT_KEYS = frozenset({"tool_contract"})
WORKSPACE_READ_TOOLS = frozenset(
    {
        "@af/workspace@1.list_files@1",
        "@af/workspace@1.read_file@1",
        "@af/workspace@1.search@1",
    }
)
WRITE_TOOLS = frozenset(
    {
        "@af/git@1.apply_patch@1",
        "@std/exec@1.run@1",
        "@af/media@1.generate_art@1",
    }
)
PURE_TOOLS = frozenset({"@af/podcast@1.script_outline@1"})
AGENT_TOOL_IDS = WORKSPACE_READ_TOOLS | WRITE_TOOLS | PURE_TOOLS
WORKSPACE_TOOL_BINDING_KEYS = frozenset({"operation", "path"})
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
    r"\A(?P<year>[0-9]{4})-(?P<month>[0-9]{2})-(?P<day>[0-9]{2})"
    r"[Tt ]"
    r"(?P<hour>[0-9]{2}):(?P<minute>[0-9]{2}):(?P<second>[0-9]{2})"
    r"(?:\.(?P<frac>[0-9]+))?"
    r"(?P<tz>[Zz]|[+\-\u2212][0-9]{2}:[0-9]{2})\Z"
)
GIT_OBJECT_ID_RE = re.compile(r"\A(?:sha1:[0-9a-f]{40}|sha256:[0-9a-f]{64})\Z")
URLSAFE_B64_CHARS_RE = re.compile(r"\A[A-Za-z0-9_-]*\Z")
MOCK_SELECTOR_RE = re.compile(
    r"\A[A-Za-z_][A-Za-z_0-9]*(?:#poll@(?:0|[1-9][0-9]*|\*)|(?:@(?:0|[1-9][0-9]*|\*))?(?:#[A-Za-z_][A-Za-z_0-9]*)?)"
    r"(?:/[A-Za-z_][A-Za-z_0-9]*(?:#poll@(?:0|[1-9][0-9]*|\*)|(?:@(?:0|[1-9][0-9]*|\*))?(?:#[A-Za-z_][A-Za-z_0-9]*)?))*\Z"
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
    audited_dropped_signers: dict[str, list[str]] | None = None
    valid_quorum_count: int | None = None
    events_observed_count: int | None = None
    events_observed_names: tuple[str, ...] | None = None
    derived_for_batch_present: bool = False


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
    expected_tool_contract: str | None = None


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
    """Iteratively compare JSON values with strict type distinction (bool != int/float).

    Uses iterator frames so auxiliary stack memory is strictly O(nesting depth).
    """

    def _push_or_compare(a: Any, b: Any, frames: list[Any]) -> bool:
        if type(a) is bool or type(b) is bool:
            return type(a) is type(b) and a == b
        if type(a) is dict and type(b) is dict:
            if len(a) != len(b):
                return False
            frames.append((True, a, iter(b.items())))
            return True
        if type(a) is list and type(b) is list:
            if len(a) != len(b):
                return False
            frames.append((False, None, zip(a, b)))
            return True
        return type(a) is type(b) and a == b

    frames: list[Any] = []
    if not _push_or_compare(actual, expected, frames):
        return False
    while frames:
        is_dict, a_dict, it = frames[-1]
        try:
            item = next(it)
        except StopIteration:
            frames.pop()
            continue
        if is_dict:
            k, b_val = item
            if k not in a_dict:
                return False
            if not _push_or_compare(a_dict[k], b_val, frames):
                return False
        else:
            a_val, b_val = item
            if not _push_or_compare(a_val, b_val, frames):
                return False
    return True


MAX_DIAGNOSTIC_SAMPLES = 5
MAX_DIAG_VALUE_CHARS = 120
MAX_DIAG_KEY_CHARS = 64
MAX_DIAG_ITEMS = 5
MAX_DIAG_DEPTH = 2
MAX_JSON_DEPTH = 128
MAX_REPORT_SCALAR_CHARS = 128
MAX_ERROR_CHARS = 500


def _bound_error_text(text: str, *, max_chars: int = MAX_ERROR_CHARS) -> str:
    """Ensure a single diagnostic error string is strictly bounded in length."""
    if len(text) <= max_chars:
        return text
    keep = max(16, max_chars - 24)
    return f"{text[:keep]}... (len={len(text)})"


def _bounded_report_scalar(
    value: Any, *, max_chars: int = MAX_REPORT_SCALAR_CHARS
) -> Any:
    """Preserve valid short scalar metadata in reports; bound oversized or non-scalar values."""
    if value is None or type(value) is bool:
        return value
    if _is_strict_int(value) and I64_MIN <= value <= U64_MAX:
        return value
    if isinstance(value, str) and len(value) <= max_chars:
        return value
    return _format_bounded_value(value, max_chars=max_chars)


def _format_bounded_scalar(value: Any, max_chars: int) -> str:
    if value is None or isinstance(value, bool):
        return repr(value)
    if isinstance(value, int):
        if value.bit_length() > 256:
            sign = "-" if value < 0 else ""
            return f"<{sign}int bits={value.bit_length()}>"
        text = str(value)
        if len(text) > max_chars:
            return text[: max(1, max_chars - 3)] + "..."
        return text
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, str):
        if len(value) <= max_chars:
            r = repr(value)
            if len(r) <= max_chars:
                return r
        snippet_limit = max(8, max_chars - 24)
        snippet = repr(value[:snippet_limit])
        if len(snippet) > snippet_limit + 2:
            snippet = snippet[:snippet_limit] + "..."
        return f"{snippet} (len={len(value)})"
    return f"<{type(value).__name__}>"


def _format_bounded_value(
    value: Any,
    *,
    max_chars: int = MAX_DIAG_VALUE_CHARS,
    max_items: int = MAX_DIAG_ITEMS,
    max_depth: int = MAX_DIAG_DEPTH,
) -> str:
    """Iteratively format an untrusted value within strictly bounded time and string size.

    Never calls repr() or str() on an entire container or giant string/int before bounding it.
    """

    def _make_frame(
        container: Any, cur_chars: int, cur_items: int, cur_depth: int
    ) -> dict[str, Any]:
        total = len(container)
        shown = min(total, cur_items)
        if isinstance(container, dict):
            kind = "dict"
            it: Any = iter(container.items())
        elif isinstance(container, list):
            kind = "list"
            it = iter(container)
        else:
            kind = "tuple"
            it = iter(container)
        return {
            "kind": kind,
            "total": total,
            "shown": shown,
            "index": 0,
            "max_chars": cur_chars,
            "item_budget": max(16, cur_chars // max(1, shown)),
            "next_items": max(2, cur_items // 2),
            "next_depth": cur_depth - 1,
            "it": it,
            "parts": [],
            "pending_key": None,
        }

    def _finish_frame(frame: dict[str, Any]) -> str:
        parts = frame["parts"]
        total = frame["total"]
        shown = frame["shown"]
        cur_chars = frame["max_chars"]
        if total > shown:
            parts.append(f"... (+{total - shown} more, len={total})")
        kind = frame["kind"]
        if kind == "list":
            open_ch, close_ch = "[", "]"
        elif kind == "tuple":
            open_ch, close_ch = "(", ")"
        else:
            open_ch, close_ch = "{", "}"
        out = open_ch + ", ".join(parts) + close_ch
        if len(out) > cur_chars + 32:
            out = out[:cur_chars] + f"... (len={total}){close_ch}"
        return out

    if not isinstance(value, (list, tuple, dict)):
        return _format_bounded_scalar(value, max_chars)
    if max_depth <= 0:
        return f"<{type(value).__name__} len={len(value)}>"

    frames: list[dict[str, Any]] = [_make_frame(value, max_chars, max_items, max_depth)]
    while frames:
        frame = frames[-1]
        if frame["index"] >= frame["shown"]:
            rendered = _finish_frame(frame)
            frames.pop()
            if not frames:
                return rendered
            parent = frames[-1]
            if parent["kind"] == "dict":
                parent["parts"].append(f"{parent['pending_key']}: {rendered}")
                parent["pending_key"] = None
            else:
                parent["parts"].append(rendered)
            continue

        frame["index"] += 1
        if frame["kind"] == "dict":
            k, child = next(frame["it"])
            if isinstance(k, (list, tuple, dict)):
                kf = f"<{type(k).__name__} len={len(k)}>"
            else:
                kf = _format_bounded_scalar(k, MAX_DIAG_KEY_CHARS)
            if isinstance(child, (list, tuple, dict)):
                if frame["next_depth"] <= 0:
                    frame["parts"].append(f"{kf}: <{type(child).__name__} len={len(child)}>")
                else:
                    frame["pending_key"] = kf
                    frames.append(
                        _make_frame(
                            child,
                            frame["item_budget"],
                            frame["next_items"],
                            frame["next_depth"],
                        )
                    )
            else:
                vf = _format_bounded_scalar(child, frame["item_budget"])
                frame["parts"].append(f"{kf}: {vf}")
        else:
            child = next(frame["it"])
            if isinstance(child, (list, tuple, dict)):
                if frame["next_depth"] <= 0:
                    frame["parts"].append(f"<{type(child).__name__} len={len(child)}>")
                else:
                    frames.append(
                        _make_frame(
                            child,
                            frame["item_budget"],
                            frame["next_items"],
                            frame["next_depth"],
                        )
                    )
            else:
                frame["parts"].append(_format_bounded_scalar(child, frame["item_budget"]))
    return ""


def _keys_match_exact(obj: dict[Any, Any], expected: set[str] | frozenset[str]) -> bool:
    """Check obj.keys() == expected in O(|expected|) time and O(1) memory without copying keys."""
    return len(obj) == len(expected) and all(k in obj for k in expected)


def _keys_match_allowed(
    obj: dict[Any, Any],
    required: set[str] | frozenset[str],
    allowed: set[str] | frozenset[str],
) -> bool:
    """Check required <= obj.keys() <= allowed in O(|allowed|) time and O(1) memory."""
    if len(obj) < len(required) or len(obj) > len(allowed):
        return False
    return all(k in obj for k in required) and all(k in allowed for k in obj)


def _format_bounded_keys(
    keys: Any,
    *,
    exclude: set[str] | frozenset[str] | None = None,
    max_items: int = MAX_DIAGNOSTIC_SAMPLES,
) -> str:
    """Select and format up to max_items keys in one linear pass with O(1) extra memory."""
    total = 0
    sample: list[str] = []
    for k in keys:
        if exclude is not None and k in exclude:
            continue
        total += 1
        rendered = _format_bounded_value(k, max_chars=MAX_DIAG_KEY_CHARS, max_depth=0)
        if len(sample) < max_items:
            sample.append(rendered)
            sample.sort()
        elif rendered < sample[-1]:
            sample[-1] = rendered
            sample.sort()
    if total == 0:
        return "[]"
    if total > max_items:
        return f"[{', '.join(sample)}, ... (+{total - max_items} more, total={total})]"
    return f"[{', '.join(sample)}]"


def _format_key_mismatch(
    obj: dict[Any, Any],
    required_keys: set[str] | frozenset[str],
    allowed_keys: set[str] | frozenset[str] | None = None,
) -> str:
    allowed = required_keys if allowed_keys is None else allowed_keys
    missing = sorted(k for k in required_keys if k not in obj)
    return f"(missing={missing}, extra={_format_bounded_keys(obj, exclude=allowed)})"


def _format_bounded_pair(pair: tuple[str, str, int]) -> str:
    f, c, s = pair
    f_s = f if len(f) <= MAX_DIAG_KEY_CHARS else f"{f[:MAX_DIAG_KEY_CHARS]}...(len={len(f)})"
    c_s = c if len(c) <= MAX_DIAG_KEY_CHARS else f"{c[:MAX_DIAG_KEY_CHARS]}...(len={len(c)})"
    s_s = _format_bounded_value(s, max_chars=32, max_depth=0)
    return f"{f_s}:{c_s}@{s_s}"


def _find_rust_int_range_violations(
    root: Any, label: str, max_samples: int = MAX_DIAGNOSTIC_SAMPLES
) -> tuple[int, list[str]]:
    """Iteratively check all JSON integers (excluding bool) against Rust [i64::MIN, u64::MAX].

    Uses iterator frames on an explicit stack so auxiliary traversal memory is strictly
    O(nesting depth) regardless of container width.
    """
    total = 0
    samples: list[str] = []

    if isinstance(root, dict):
        frames: list[tuple[str, bool, Any]] = [("$", True, iter(root.items()))]
    elif isinstance(root, list):
        frames = [("$", False, iter(enumerate(root)))]
    else:
        if _is_strict_int(root) and (root < I64_MIN or root > U64_MAX):
            total = 1
            if max_samples > 0:
                samples.append(
                    f"{label}: integer at $ out of Rust [i64::MIN, u64::MAX] range: "
                    f"{_format_bounded_value(root, max_chars=48)}"
                )
        return total, samples

    while frames:
        parent_path, is_dict, it = frames[-1]
        try:
            key_or_idx, child = next(it)
        except StopIteration:
            frames.pop()
            continue
        if isinstance(child, dict):
            if len(samples) < max_samples:
                if len(parent_path) < 120:
                    seg = (
                        _format_bounded_value(key_or_idx, max_chars=32, max_depth=0)
                        if is_dict
                        else str(key_or_idx)
                    )
                    child_path = f"{parent_path}[{seg}]"
                else:
                    child_path = (
                        parent_path if parent_path.endswith("[...]") else parent_path + "[...]"
                    )
            else:
                child_path = ""
            frames.append((child_path, True, iter(child.items())))
        elif isinstance(child, list):
            if len(samples) < max_samples:
                if len(parent_path) < 120:
                    seg = (
                        _format_bounded_value(key_or_idx, max_chars=32, max_depth=0)
                        if is_dict
                        else str(key_or_idx)
                    )
                    child_path = f"{parent_path}[{seg}]"
                else:
                    child_path = (
                        parent_path if parent_path.endswith("[...]") else parent_path + "[...]"
                    )
            else:
                child_path = ""
            frames.append((child_path, False, iter(enumerate(child))))
        elif _is_strict_int(child) and (child < I64_MIN or child > U64_MAX):
            total += 1
            if len(samples) < max_samples:
                if len(parent_path) < 120:
                    seg = (
                        _format_bounded_value(key_or_idx, max_chars=32, max_depth=0)
                        if is_dict
                        else str(key_or_idx)
                    )
                    child_path = f"{parent_path}[{seg}]"
                else:
                    child_path = (
                        parent_path if parent_path.endswith("[...]") else parent_path + "[...]"
                    )
                samples.append(
                    f"{label}: integer at {child_path} out of Rust [i64::MIN, u64::MAX] range: "
                    f"{_format_bounded_value(child, max_chars=48)}"
                )
    return total, samples


def _raise_if_rust_int_range_violations(root: Any, label: str) -> None:
    vio_count, vio_samples = _find_rust_int_range_violations(root, label)
    if vio_count > 0:
        raise ValueError(
            f"{label}: {vio_count} integer(s) outside Rust [i64::MIN, u64::MAX] range "
            f"(e.g. {'; '.join(vio_samples)})"
        )


def _format_serde_json_float(value: float) -> str:
    """Format a finite IEEE-754 f64 byte-for-byte identically to Rust serde_json 1.0.151 (zmij 1.0.23)."""
    if not math.isfinite(value):
        raise ValueError(f"non-finite float cannot be serialized to JSON: {value!r}")
    if value == 0.0:
        return "-0.0" if math.copysign(1.0, value) < 0.0 else "0.0"
    neg = value < 0.0
    s = repr(-value if neg else value)
    if "e" in s or "E" in s:
        mant_s, exp_s = s.lower().split("e", 1)
        exp_val = int(exp_s)
    else:
        mant_s = s
        exp_val = 0
    if "." in mant_s:
        int_part, frac_part = mant_s.split(".", 1)
        digits = int_part + frac_part
        exp_val -= len(frac_part)
    else:
        digits = mant_s
    digits = digits.lstrip("0")
    stripped = digits.rstrip("0")
    exp_val += len(digits) - len(stripped)
    digits = stripped
    length = len(digits)
    dec_exp = exp_val + length - 1
    prefix = "-" if neg else ""
    # zmij 1.0.23 FloatTraits for f64: FIXED_DEC_EXP = -5..=15
    if -5 <= dec_exp <= 15:
        if length - 1 <= dec_exp:
            return f"{prefix}{digits}{'0' * (dec_exp - length + 1)}.0"
        if dec_exp >= 0:
            return f"{prefix}{digits[: dec_exp + 1]}.{digits[dec_exp + 1 :]}"
        return f"{prefix}0.{'0' * (-1 - dec_exp)}{digits}"
    exp_sign = "+" if dec_exp >= 0 else "-"
    exp_str = f"e{exp_sign}{abs(dec_exp)}"
    if length == 1:
        return f"{prefix}{digits}{exp_str}"
    return f"{prefix}{digits[0]}.{digits[1:]}{exp_str}"


def _dumps_serde_json(value: Any, *, max_depth: int = MAX_JSON_DEPTH) -> str:
    """Iteratively serialize a JSON value identically to Rust serde_json 1.0.151 (preserve_order).

    Uses explicit iterator frames (strictly O(depth) auxiliary memory, zero Python recursion),
    enforces [i64::MIN, u64::MAX] integer bounds, rejects unpaired surrogates and non-finite floats,
    and formats f64 values byte-for-byte identically to zmij 1.0.23.
    """
    out: list[str] = []

    def _emit_scalar_or_push(v: Any, frames: list[list[Any]]) -> None:
        if v is None:
            out.append("null")
        elif type(v) is bool:
            out.append("true" if v else "false")
        elif isinstance(v, int):
            if v < I64_MIN or v > U64_MAX:
                raise ValueError(
                    f"JSON integer out of Rust [i64::MIN, u64::MAX] range: "
                    f"{_format_bounded_value(v, max_chars=48)}"
                )
            out.append(str(v))
        elif isinstance(v, float):
            out.append(_format_serde_json_float(v))
        elif isinstance(v, str):
            if SURROGATE_RE.search(v):
                raise ValueError("JSON string contains unpaired UTF-16 surrogate")
            out.append(encode_basestring(v))
        elif isinstance(v, list):
            if len(frames) + 1 > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum ({max_depth})")
            out.append("[")
            frames.append(["list", iter(v), True])
        elif isinstance(v, dict):
            if len(frames) + 1 > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum ({max_depth})")
            out.append("{")
            frames.append(["dict", iter(v.items()), True])
        else:
            raise ValueError(f"unsupported JSON value type: {type(v).__name__}")

    frames: list[list[Any]] = []
    _emit_scalar_or_push(value, frames)
    while frames:
        frame = frames[-1]
        kind, it, first = frame
        if kind == "list":
            try:
                child = next(it)
            except StopIteration:
                out.append("]")
                frames.pop()
                continue
            if not first:
                out.append(",")
            else:
                frame[2] = False
            _emit_scalar_or_push(child, frames)
        else:
            try:
                k, child = next(it)
            except StopIteration:
                out.append("}")
                frames.pop()
                continue
            if not isinstance(k, str) or SURROGATE_RE.search(k):
                raise ValueError("JSON object key must be valid UTF-8 string without surrogates")
            if not first:
                out.append(",")
            else:
                frame[2] = False
            out.append(encode_basestring(k))
            out.append(":")
            _emit_scalar_or_push(child, frames)
    return "".join(out)


def _dumps_ascii_json(
    value: Any,
    *,
    indent: int | None = None,
    max_depth: int = MAX_JSON_DEPTH,
) -> str:
    """Iteratively serialize a JSON value as pure-ASCII RFC 8259 JSON (allow_nan=False).

    Uses explicit iterator frames (zero Python recursion) and enforces max_depth before
    entering every array or object, including empty containers `[]` / `{}`.
    """
    out: list[str] = []
    item_sep = "," if indent is not None else ", "

    def _emit_or_push(v: Any, frames: list[list[Any]]) -> None:
        if v is None:
            out.append("null")
        elif type(v) is bool:
            out.append("true" if v else "false")
        elif isinstance(v, int):
            out.append(str(v))
        elif isinstance(v, float):
            if not math.isfinite(v):
                raise ValueError(f"non-finite float cannot be serialized to JSON: {v!r}")
            out.append(repr(v))
        elif isinstance(v, str):
            out.append(encode_basestring_ascii(v))
        elif isinstance(v, list):
            if len(frames) + 1 > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum ({max_depth})")
            if not v:
                out.append("[]")
            else:
                out.append("[")
                frames.append(["list", iter(v), True])
        elif isinstance(v, dict):
            if len(frames) + 1 > max_depth:
                raise ValueError(f"JSON nesting depth exceeds maximum ({max_depth})")
            if not v:
                out.append("{")
                out.append("}")
            else:
                out.append("{")
                frames.append(["dict", iter(v.items()), True])
        else:
            raise ValueError(f"unsupported JSON value type: {type(v).__name__}")

    frames: list[list[Any]] = []
    _emit_or_push(value, frames)
    while frames:
        frame = frames[-1]
        kind, it, first = frame
        if kind == "list":
            try:
                child = next(it)
            except StopIteration:
                frames.pop()
                if indent is not None:
                    out.append("\n" + (" " * (indent * len(frames))))
                out.append("]")
                continue
            if not first:
                out.append(item_sep)
            else:
                frame[2] = False
            if indent is not None:
                out.append("\n" + (" " * (indent * len(frames))))
            _emit_or_push(child, frames)
        else:
            try:
                k, child = next(it)
            except StopIteration:
                frames.pop()
                if indent is not None:
                    out.append("\n" + (" " * (indent * len(frames))))
                out.append("}")
                continue
            if not isinstance(k, str):
                raise ValueError(f"JSON object key must be string, got {type(k).__name__}")
            if not first:
                out.append(item_sep)
            else:
                frame[2] = False
            if indent is not None:
                out.append("\n" + (" " * (indent * len(frames))))
            out.append(encode_basestring_ascii(k))
            out.append(": ")
            _emit_or_push(child, frames)
    return "".join(out)


_JSON_WS_RE = re.compile(r"[ \t\r\n]*")
_JSON_STR_CHUNK_RE = re.compile(r'[^"\\\x00-\x1f\ud800-\udfff]*')
_JSON_HEX4_RE = re.compile(r"[0-9A-Fa-f]{4}")
_JSON_NUMBER_RE = re.compile(r"-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?")
_JSON_ESCAPES = {
    '"': '"',
    "\\": "\\",
    "/": "/",
    "b": "\b",
    "f": "\f",
    "n": "\n",
    "r": "\r",
    "t": "\t",
}


def _parse_json_string(raw: str, pos: int, label: str) -> tuple[str, int]:
    """Parse an RFC 8259 JSON string at raw[pos] == '\"', rejecting lone surrogates and raw controls."""
    n = len(raw)
    pos += 1
    parts: list[str] = []
    while True:
        m = _JSON_STR_CHUNK_RE.match(raw, pos)
        assert m is not None
        end = m.end()
        if end > pos:
            parts.append(raw[pos:end])
            pos = end
        if pos >= n:
            raise ValueError(f"{label}: malformed JSON: unterminated string")
        ch = raw[pos]
        if ch == '"':
            return ("".join(parts) if len(parts) > 1 else (parts[0] if parts else "")), pos + 1
        if ch == "\\":
            pos += 1
            if pos >= n:
                raise ValueError(f"{label}: malformed JSON: unterminated escape sequence")
            esc = raw[pos]
            pos += 1
            mapped = _JSON_ESCAPES.get(esc)
            if mapped is not None:
                parts.append(mapped)
                continue
            if esc == "u":
                hex4 = raw[pos : pos + 4]
                if len(hex4) != 4 or _JSON_HEX4_RE.fullmatch(hex4) is None:
                    raise ValueError(f"{label}: malformed JSON: invalid \\uXXXX escape")
                code = int(hex4, 16)
                pos += 4
                if 0xD800 <= code <= 0xDBFF:
                    if raw[pos : pos + 2] == "\\u":
                        low_hex = raw[pos + 2 : pos + 6]
                        if len(low_hex) == 4 and _JSON_HEX4_RE.fullmatch(low_hex) is not None:
                            low = int(low_hex, 16)
                            if 0xDC00 <= low <= 0xDFFF:
                                pos += 6
                                cp = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
                                parts.append(chr(cp))
                                continue
                    raise ValueError(
                        f"{label}: unpaired UTF-16 surrogate code point in JSON string"
                    )
                if 0xDC00 <= code <= 0xDFFF:
                    raise ValueError(
                        f"{label}: unpaired UTF-16 surrogate code point in JSON string"
                    )
                parts.append(chr(code))
                continue
            raise ValueError(f"{label}: malformed JSON: invalid escape sequence")
        code_pt = ord(ch)
        if 0xD800 <= code_pt <= 0xDFFF:
            raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON string")
        raise ValueError(f"{label}: malformed JSON: unescaped control character in string")


def _parse_json_number(raw: str, pos: int, label: str) -> tuple[int | float, int]:
    """Parse an RFC 8259 JSON number, mapping `-0` to IEEE-754 `-0.0` matching serde_json 1.0.151."""
    if raw.startswith("-Infinity", pos):
        raise ValueError(f"{label}: malformed JSON: non-finite JSON constant '-Infinity'")
    m = _JSON_NUMBER_RE.match(raw, pos)
    if m is None:
        raise ValueError(f"{label}: malformed JSON: invalid number at offset {pos}")
    token = m.group(0)
    end = m.end()
    if "." in token or "e" in token or "E" in token:
        val = float(token)
        if not math.isfinite(val):
            raise ValueError(
                f"{label}: malformed JSON: non-finite JSON float literal "
                f"{_format_bounded_value(token, max_chars=48)}"
            )
        return val, end
    if token == "-0":
        return -0.0, end
    try:
        return int(token), end
    except ValueError as exc:
        raise ValueError(
            f"{label}: malformed JSON: invalid integer literal: "
            f"{_bound_error_text(str(exc), max_chars=200)}"
        ) from exc


def _parse_json_iterative(raw: str, label: str, *, max_depth: int = MAX_JSON_DEPTH) -> Any:
    """Strictly iterative RFC 8259 JSON parser (zero recursion, pre-entry depth cap, no dup keys).

    Matches serde_json 1.0.151 `-0` -> `-0.0` decoding and rejects unpaired surrogates,
    non-finite constants/floats, duplicate keys, and nesting > max_depth (including empty containers).
    """
    n = len(raw)
    pos = _JSON_WS_RE.match(raw, 0).end()  # type: ignore[union-attr]
    if pos >= n:
        raise ValueError(f"{label}: empty JSON output")

    frames: list[list[Any]] = []
    root: Any = None
    has_root = False

    def _parse_value_into(
        cur_pos: int, parent: list[Any] | None, key: str | None = None
    ) -> int:
        nonlocal root, has_root
        ch = raw[cur_pos]
        if ch == "[":
            if len(frames) + 1 > max_depth:
                raise ValueError(
                    f"{label}: JSON nesting depth exceeds maximum ({max_depth})"
                )
            new_list: list[Any] = []
            if parent is None:
                root = new_list
                has_root = True
            elif parent[0] == "list":
                parent[1].append(new_list)
            else:
                parent[1][key] = new_list
            frames.append(["list", new_list, 0])
            return cur_pos + 1
        if ch == "{":
            if len(frames) + 1 > max_depth:
                raise ValueError(
                    f"{label}: JSON nesting depth exceeds maximum ({max_depth})"
                )
            new_dict: dict[str, Any] = {}
            if parent is None:
                root = new_dict
                has_root = True
            elif parent[0] == "list":
                parent[1].append(new_dict)
            else:
                parent[1][key] = new_dict
            frames.append(["dict", new_dict, 0])
            return cur_pos + 1
        if ch == '"':
            val: Any
            val, next_pos = _parse_json_string(raw, cur_pos, label)
        elif ch == "t" and raw.startswith("true", cur_pos):
            val, next_pos = True, cur_pos + 4
        elif ch == "f" and raw.startswith("false", cur_pos):
            val, next_pos = False, cur_pos + 5
        elif ch == "n" and raw.startswith("null", cur_pos):
            val, next_pos = None, cur_pos + 4
        elif ch == "N" and raw.startswith("NaN", cur_pos):
            raise ValueError(f"{label}: malformed JSON: non-finite JSON constant 'NaN'")
        elif ch == "I" and raw.startswith("Infinity", cur_pos):
            raise ValueError(f"{label}: malformed JSON: non-finite JSON constant 'Infinity'")
        elif ch == "-" or ("0" <= ch <= "9"):
            val, next_pos = _parse_json_number(raw, cur_pos, label)
        else:
            raise ValueError(f"{label}: malformed JSON: unexpected token at offset {cur_pos}")

        if parent is None:
            root = val
            has_root = True
        elif parent[0] == "list":
            parent[1].append(val)
        else:
            parent[1][key] = val
        return next_pos

    pos = _parse_value_into(pos, None)
    while frames:
        pos = _JSON_WS_RE.match(raw, pos).end()  # type: ignore[union-attr]
        if pos >= n:
            raise ValueError(f"{label}: malformed JSON: unexpected end of input")
        frame = frames[-1]
        ch = raw[pos]
        if frame[0] == "list":
            state = frame[2]
            if state == 0 and ch == "]":
                pos += 1
                frames.pop()
                continue
            if state == 1:
                if ch == "]":
                    pos += 1
                    frames.pop()
                    continue
                if ch == ",":
                    pos += 1
                    frame[2] = 2
                    continue
                raise ValueError(
                    f"{label}: malformed JSON: expected ',' or ']' in array at offset {pos}"
                )
            frame[2] = 1
            pos = _parse_value_into(pos, frame)
        else:
            state = frame[2]
            if state == 0 and ch == "}":
                pos += 1
                frames.pop()
                continue
            if state == 1:
                if ch == "}":
                    pos += 1
                    frames.pop()
                    continue
                if ch == ",":
                    pos += 1
                    frame[2] = 2
                    continue
                raise ValueError(
                    f"{label}: malformed JSON: expected ',' or '}}' in object at offset {pos}"
                )
            if ch != '"':
                raise ValueError(
                    f"{label}: malformed JSON: expected string key in object at offset {pos}"
                )
            key, pos = _parse_json_string(raw, pos, label)
            if key in frame[1]:
                raise ValueError(
                    f"{label}: malformed JSON: duplicate JSON object key "
                    f"{_format_bounded_value(key, max_chars=MAX_DIAG_KEY_CHARS)}"
                )
            pos = _JSON_WS_RE.match(raw, pos).end()  # type: ignore[union-attr]
            if pos >= n or raw[pos] != ":":
                raise ValueError(
                    f"{label}: malformed JSON: expected ':' after object key at offset {pos}"
                )
            pos += 1
            pos = _JSON_WS_RE.match(raw, pos).end()  # type: ignore[union-attr]
            if pos >= n:
                raise ValueError(f"{label}: malformed JSON: unexpected end of input after ':'")
            frame[2] = 1
            pos = _parse_value_into(pos, frame, key=key)

    pos = _JSON_WS_RE.match(raw, pos).end()  # type: ignore[union-attr]
    if pos != n or not has_root:
        raise ValueError(f"{label}: malformed JSON: unexpected trailing data at offset {pos}")
    return root


SURROGATE_RE = re.compile(r"[\ud800-\udfff]")


def _reject_surrogates(value: Any, label: str, max_depth: int = MAX_JSON_DEPTH) -> None:
    """Iteratively reject unpaired UTF-16 surrogates and excessive nesting depth (> max_depth).

    Uses iterator frames so auxiliary stack memory is strictly O(nesting depth), and checks
    container nesting depth BEFORE pushing each container (including empty `{}` / `[]`).
    """
    if isinstance(value, str):
        if SURROGATE_RE.search(value):
            raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON string")
        return
    if isinstance(value, (dict, list)):
        if 1 > max_depth:
            raise ValueError(
                f"{label}: JSON nesting depth exceeds maximum ({max_depth})"
            )
        if isinstance(value, dict):
            frames: list[tuple[bool, Any, int]] = [(True, iter(value.items()), 1)]
        else:
            frames = [(False, iter(value), 1)]
    else:
        return

    while frames:
        is_dict, it, container_depth = frames[-1]
        try:
            entry = next(it)
        except StopIteration:
            frames.pop()
            continue
        if is_dict:
            k, child = entry
            if isinstance(k, str) and SURROGATE_RE.search(k):
                raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON key")
        else:
            child = entry
        if isinstance(child, str):
            if SURROGATE_RE.search(child):
                raise ValueError(f"{label}: unpaired UTF-16 surrogate code point in JSON string")
        elif isinstance(child, dict):
            next_depth = container_depth + 1
            if next_depth > max_depth:
                raise ValueError(
                    f"{label}: JSON nesting depth exceeds maximum ({max_depth})"
                )
            frames.append((True, iter(child.items()), next_depth))
        elif isinstance(child, list):
            next_depth = container_depth + 1
            if next_depth > max_depth:
                raise ValueError(
                    f"{label}: JSON nesting depth exceeds maximum ({max_depth})"
                )
            frames.append((False, iter(child), next_depth))


def _sanitize_surrogate_str(text: str) -> str:
    if not SURROGATE_RE.search(text):
        return text
    return SURROGATE_RE.sub(lambda m: f"\\u{ord(m.group(0)):04x}", text)


def _sanitize_report_value(value: Any, *, max_depth: int = MAX_JSON_DEPTH) -> Any:
    """Iteratively sanitize unpaired surrogates, non-finite floats, and deep structures for pure-ASCII JSON."""

    def _sanitize_scalar(v: Any) -> Any:
        if isinstance(v, str):
            return _sanitize_surrogate_str(v)
        if type(v) is float and not math.isfinite(v):
            return f"<non-finite-float:{v!r}>"
        return v

    if not isinstance(value, (list, dict)):
        return _sanitize_scalar(value)
    if max_depth <= 0:
        return "<max-depth-exceeded>"

    if isinstance(value, list):
        root_out: Any = []
        frames: list[tuple[bool, Any, Any]] = [(False, root_out, iter(value))]
    else:
        root_out = {}
        frames = [(True, root_out, iter(value.items()))]

    while frames:
        is_dict, target, it = frames[-1]
        try:
            entry = next(it)
        except StopIteration:
            frames.pop()
            continue
        if is_dict:
            raw_k, child = entry
            clean_k = _sanitize_surrogate_str(raw_k) if isinstance(raw_k, str) else raw_k
            if isinstance(child, list):
                if len(frames) + 1 > max_depth:
                    target[clean_k] = "<max-depth-exceeded>"
                else:
                    child_out: Any = []
                    target[clean_k] = child_out
                    frames.append((False, child_out, iter(child)))
            elif isinstance(child, dict):
                if len(frames) + 1 > max_depth:
                    target[clean_k] = "<max-depth-exceeded>"
                else:
                    child_out = {}
                    target[clean_k] = child_out
                    frames.append((True, child_out, iter(child.items())))
            else:
                target[clean_k] = _sanitize_scalar(child)
        else:
            child = entry
            if isinstance(child, list):
                if len(frames) + 1 > max_depth:
                    target.append("<max-depth-exceeded>")
                else:
                    child_out = []
                    target.append(child_out)
                    frames.append((False, child_out, iter(child)))
            elif isinstance(child, dict):
                if len(frames) + 1 > max_depth:
                    target.append("<max-depth-exceeded>")
                else:
                    child_out = {}
                    target.append(child_out)
                    frames.append((True, child_out, iter(child.items())))
            else:
                target.append(_sanitize_scalar(child))
    return root_out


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
    return _parse_json_iterative(raw, label, max_depth=MAX_JSON_DEPTH)


def _parse_chrono_rfc3339(text: Any, label: str) -> int:
    """Parse an RFC 3339 timestamp matching Rust `chrono::DateTime::parse_from_rfc3339` exactly.

    Accepts `T`/`t`/` ` date-time separator, `Z`/`z` or `(+|-|\u2212)HH:MM` offset (`-23:59..=+23:59`),
    any positive count of ASCII fractional digits, and leap second `:60`, returning UTC epoch millis.
    """
    if not isinstance(text, str):
        raise ValueError(
            f"{label}: must be RFC 3339 timestamp string, got {_format_bounded_value(text)}"
        )
    m = RFC3339_RE.fullmatch(text)
    if m is None:
        raise ValueError(
            f"{label}: must be RFC 3339 timestamp string, got {_format_bounded_value(text)}"
        )
    year = int(m.group("year"))
    month = int(m.group("month"))
    day = int(m.group("day"))
    hour = int(m.group("hour"))
    minute = int(m.group("minute"))
    second = int(m.group("second"))
    if month < 1 or month > 12:
        raise ValueError(f"{label}: invalid RFC 3339 month in {_format_bounded_value(text)}")
    is_leap = (year % 4 == 0 and year % 100 != 0) or (year % 400 == 0)
    max_day = (
        31,
        29 if is_leap else 28,
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    )[month - 1]
    if day < 1 or day > max_day:
        raise ValueError(f"{label}: invalid RFC 3339 date in {_format_bounded_value(text)}")
    if hour > 23 or minute > 59 or second > 60:
        raise ValueError(f"{label}: invalid RFC 3339 time in {_format_bounded_value(text)}")
    frac = m.group("frac")
    nanos = int(frac[:9].ljust(9, "0")) if frac else 0
    tz = m.group("tz")
    if tz in ("Z", "z"):
        offset_sec = 0
    else:
        sign = -1 if tz[0] in ("-", "\u2212") else 1
        tz_hour = int(tz[1:3])
        tz_min = int(tz[4:6])
        if tz_hour > 23 or tz_min > 59:
            raise ValueError(
                f"{label}: invalid RFC 3339 timezone offset in {_format_bounded_value(text)}"
            )
        offset_sec = sign * (tz_hour * 3600 + tz_min * 60)

    y = year - (1 if month <= 2 else 0)
    era = y // 400
    yoe = y - era * 400
    doy = (153 * (month + (9 if month <= 2 else -3)) + 2) // 5 + day - 1
    doe = yoe * 365 + yoe // 4 - yoe // 100 + doy
    days_since_epoch = era * 146097 + doe - 719468
    eff_sec = 59 if second == 60 else second
    utc_sec = days_since_epoch * 86400 + hour * 3600 + minute * 60 + eff_sec - offset_sec
    total_nanos = nanos + (1_000_000_000 if second == 60 else 0)
    return utc_sec * 1000 + (total_nanos // 1_000_000)


def sha256_bytes(data: bytes) -> str:
    return f"sha256:{hashlib.sha256(data).hexdigest()}"


def _read_regular_bytes(path: Path) -> bytes:
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"expected regular file: {path}")
    return path.read_bytes()


def _lex_afl_header_token(source: str, pos: int) -> tuple[str, str, int]:
    """Lex one AFL 1 token at `pos` mirroring `crates/afl-lang/src/lexer.rs`."""
    n = len(source)
    while pos < n:
        ch = source[pos]
        if ch in (" ", "\t"):
            pos += 1
            continue
        if ch == "/" and pos + 1 < n and source[pos + 1] == "/":
            pos += 2
            while pos < n and source[pos] not in ("\r", "\n"):
                pos += 1
            continue
        break
    if pos >= n:
        return "Eof", "", n
    ch = source[pos]
    if ch == "\r" and pos + 1 < n and source[pos + 1] == "\n":
        return "Newline", "\r\n", pos + 2
    if ch == "\n":
        return "Newline", "\n", pos + 1
    if ch == '"':
        start = pos
        pos += 1
        while pos < n:
            c = source[pos]
            if c == '"':
                return "StringLiteral", source[start : pos + 1], pos + 1
            if c in ("\r", "\n"):
                raise ValueError("workflow source has newline in string literal")
            if c == "\\":
                pos += 1
                if pos >= n:
                    raise ValueError("workflow source has incomplete string escape")
                esc = source[pos]
                pos += 1
                if esc in ('"', "\\", "/", "b", "f", "n", "r", "t"):
                    continue
                if esc == "u":
                    hex4 = source[pos : pos + 4]
                    if len(hex4) != 4 or _JSON_HEX4_RE.fullmatch(hex4) is None:
                        raise ValueError("workflow source has invalid Unicode escape in string")
                    pos += 4
                    continue
                raise ValueError("workflow source has invalid string escape")
            pos += 1
        raise ValueError("workflow source has unterminated string literal")
    if "0" <= ch <= "9":
        start = pos
        while pos < n and "0" <= source[pos] <= "9":
            pos += 1
        suffix_start = pos
        while pos < n and (source[pos].isascii() and (source[pos].isalnum() or source[pos] == "_")):
            pos += 1
        suffix = source[suffix_start:pos]
        if suffix == "":
            return "Int", source[start:pos], pos
        if suffix in ("ms", "s", "m", "h", "d"):
            return "Duration", source[start:pos], pos
        if suffix in ("KiB", "MiB", "GiB", "TiB"):
            return "Size", source[start:pos], pos
        raise ValueError(
            f"workflow source has invalid numeric suffix {_format_bounded_value(suffix)}"
        )
    if ch.isascii() and (ch.isalpha() or ch == "_"):
        start = pos
        while pos < n and (source[pos].isascii() and (source[pos].isalnum() or source[pos] == "_")):
            pos += 1
        word = source[start:pos]
        if word in ("true", "false"):
            return "Bool", word, pos
        if word == "none":
            return "NoneLiteral", word, pos
        return "Word", word, pos
    return "Other", ch, pos + 1


def _extract_source_tool_contract(workflow_source: str) -> str | None:
    """Extract optional header `tool_contract` immediately after `afl 1` per afl-lang lexer/parser."""
    pos = 0
    kind, text, pos = _lex_afl_header_token(workflow_source, pos)
    while kind == "Newline":
        kind, text, pos = _lex_afl_header_token(workflow_source, pos)

    if kind != "Word" or text != "afl":
        raise ValueError("workflow source must begin with 'afl 1'")
    kind, text, pos = _lex_afl_header_token(workflow_source, pos)
    if kind != "Int" or text != "1":
        raise ValueError("workflow source must begin with 'afl 1'")

    kind, text, pos = _lex_afl_header_token(workflow_source, pos)
    if kind == "Eof":
        return None
    if kind != "Newline":
        raise ValueError("workflow source must have a newline after 'afl 1'")
    while kind == "Newline":
        kind, text, pos = _lex_afl_header_token(workflow_source, pos)

    if kind == "Word" and text == "tool_contract":
        kind, text, pos = _lex_afl_header_token(workflow_source, pos)
        expected_lit = f'"{EXPECTED_TOOL_CONTRACT}"'
        if kind != "StringLiteral" or text != expected_lit:
            raise ValueError(
                f"invalid or unsupported tool_contract declaration in workflow source: "
                f"{_format_bounded_value(text)}; expected {EXPECTED_TOOL_CONTRACT!r}"
            )
        kind, text, pos = _lex_afl_header_token(workflow_source, pos)
        if kind not in ("Newline", "Eof"):
            raise ValueError("workflow source must have a newline after tool_contract declaration")
        return EXPECTED_TOOL_CONTRACT
    return None


def _validate_fixture_policy(policy: Any, label: str) -> None:
    if not isinstance(policy, dict):
        raise ValueError(f"{label}: missing or non-object policy")
    for pk, pv in policy.items():
        pk_disp = _format_bounded_value(pk, max_chars=MAX_DIAG_KEY_CHARS)
        if not isinstance(pk, str):
            raise ValueError(f"{label}: policy key must be string")
        if pk in ("max_dev_rounds", "max_research_experiments"):
            if not _is_i64(pv):
                raise ValueError(
                    f"{label}: policy.{pk_disp} must be i64 integer, got {_format_bounded_value(pv)}"
                )
        elif pk == "allowed_repos":
            if not isinstance(pv, list) or not all(isinstance(r, str) for r in pv):
                raise ValueError(
                    f"{label}: policy.allowed_repos must be list of strings, got {_format_bounded_value(pv)}"
                )
        else:
            is_str_list = isinstance(pv, list) and all(isinstance(item, str) for item in pv)
            if not (_is_i64(pv) or isinstance(pv, str) or is_str_list):
                raise ValueError(
                    f"{label}: invalid simulated policy bound {pk_disp}: {_format_bounded_value(pv)}"
                )


def _validate_fixture_trust(trust_obj: Any, label: str) -> None:
    if not isinstance(trust_obj, dict):
        raise ValueError(f"{label}: missing or non-object trust")
    if not _keys_match_allowed(
        trust_obj,
        SUITE_FIXTURE_TRUST_REQ_KEYS,
        SUITE_FIXTURE_TRUST_REQ_KEYS | SUITE_FIXTURE_TRUST_OPT_KEYS,
    ):
        raise ValueError(
            f"{label}: trust keys mismatch "
            f"{_format_key_mismatch(trust_obj, SUITE_FIXTURE_TRUST_REQ_KEYS, SUITE_FIXTURE_TRUST_REQ_KEYS | SUITE_FIXTURE_TRUST_OPT_KEYS)}"
        )
    owners = trust_obj["owners"]
    if not isinstance(owners, dict):
        raise ValueError(
            f"{label}: trust.owners must be an object, got {_format_bounded_value(owners)}"
        )
    for gname, members in owners.items():
        g_disp = _format_bounded_value(gname, max_chars=MAX_DIAG_KEY_CHARS)
        if not isinstance(gname, str) or not isinstance(members, list):
            raise ValueError(f"{label}: trust.owners[{g_disp}] must be a list of principals")
        for member in members:
            if not isinstance(member, str) or not PRINCIPAL_RE.fullmatch(member):
                raise ValueError(
                    f"{label}: trust.owners[{g_disp}] invalid principal {_format_bounded_value(member)}"
                )

    for dir_name in ("identity_directory", "payee_directory"):
        if dir_name in trust_obj:
            dir_map = trust_obj[dir_name]
            if not isinstance(dir_map, dict):
                raise ValueError(
                    f"{label}: trust.{dir_name} must be an object, got {_format_bounded_value(dir_map)}"
                )
            for alias, princ in dir_map.items():
                a_disp = _format_bounded_value(alias, max_chars=MAX_DIAG_KEY_CHARS)
                if not isinstance(alias, str) or not isinstance(princ, str) or not PRINCIPAL_RE.fullmatch(princ):
                    raise ValueError(
                        f"{label}: trust.{dir_name}[{a_disp}] invalid principal {_format_bounded_value(princ)}"
                    )

    if "grant_delegations" in trust_obj:
        delegations = trust_obj["grant_delegations"]
        if not isinstance(delegations, dict):
            raise ValueError(
                f"{label}: trust.grant_delegations must be an object, got {_format_bounded_value(delegations)}"
            )
        for dname, deleg in delegations.items():
            d_disp = _format_bounded_value(dname, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(dname, str) or not dname:
                raise ValueError(f"{label}: trust.grant_delegations key must be non-empty string")
            if not isinstance(deleg, dict):
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}] must be an object"
                )
            if not _keys_match_exact(deleg, SUITE_FIXTURE_DELEGATION_KEYS):
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}] keys mismatch "
                    f"{_format_key_mismatch(deleg, SUITE_FIXTURE_DELEGATION_KEYS)}"
                )
            if not isinstance(deleg["authority_group"], str) or not deleg["authority_group"]:
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}].authority_group must be non-empty string"
                )
            allowed_ops = deleg["allowed_ops"]
            if not isinstance(allowed_ops, list) or not allowed_ops or not all(
                isinstance(op, str) for op in allowed_ops
            ):
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}].allowed_ops must be non-empty string list"
                )
            if not _is_pos_u64(deleg["max_sends"]):
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}].max_sends must be positive u64, "
                    f"got {_format_bounded_value(deleg['max_sends'])}"
                )
            scope_keys = deleg["scope_keys"]
            if not isinstance(scope_keys, list) or not all(
                isinstance(sk, str) for sk in scope_keys
            ):
                raise ValueError(
                    f"{label}: trust.grant_delegations[{d_disp}].scope_keys must be list of strings"
                )


def _validate_fixture_run_meta(run_meta: Any, label: str) -> None:
    if not isinstance(run_meta, dict):
        raise ValueError(
            f"{label}: run_meta must be an object, got {_format_bounded_value(run_meta)}"
        )
    if not _keys_match_allowed(
        run_meta,
        SUITE_FIXTURE_RUN_META_REQ_KEYS,
        SUITE_FIXTURE_RUN_META_REQ_KEYS | SUITE_FIXTURE_RUN_META_OPT_KEYS,
    ):
        raise ValueError(
            f"{label}: run_meta keys mismatch "
            f"{_format_key_mismatch(run_meta, SUITE_FIXTURE_RUN_META_REQ_KEYS, SUITE_FIXTURE_RUN_META_REQ_KEYS | SUITE_FIXTURE_RUN_META_OPT_KEYS)}"
        )
    started_by = run_meta["started_by"]
    if not isinstance(started_by, str) or not PRINCIPAL_RE.fullmatch(started_by):
        raise ValueError(
            f"{label}: run_meta.started_by must be a valid principal, got {_format_bounded_value(started_by)}"
        )
    _parse_chrono_rfc3339(run_meta["start_time"], f"{label}: run_meta.start_time")
    if (
        "requested_by" in run_meta
        and run_meta["requested_by"] is not None
        and not isinstance(run_meta["requested_by"], str)
    ):
        raise ValueError(
            f"{label}: run_meta.requested_by must be a string or null, got {_format_bounded_value(run_meta['requested_by'])}"
        )
    if "requester_attestation" in run_meta and run_meta["requester_attestation"] is not None:
        att = run_meta["requester_attestation"]
        if not isinstance(att, dict):
            raise ValueError(
                f"{label}: run_meta.requester_attestation must be an object or null, got {_format_bounded_value(att)}"
            )
        if not _keys_match_allowed(
            att,
            SUITE_FIXTURE_ATTESTATION_REQ_KEYS,
            SUITE_FIXTURE_ATTESTATION_REQ_KEYS | SUITE_FIXTURE_ATTESTATION_OPT_KEYS,
        ):
            raise ValueError(
                f"{label}: run_meta.requester_attestation keys mismatch "
                f"{_format_key_mismatch(att, SUITE_FIXTURE_ATTESTATION_REQ_KEYS, SUITE_FIXTURE_ATTESTATION_REQ_KEYS | SUITE_FIXTURE_ATTESTATION_OPT_KEYS)}"
            )
        if not isinstance(att["nonce"], str):
            raise ValueError(
                f"{label}: run_meta.requester_attestation.nonce must be a string"
            )
        if type(att["verified"]) is not bool:
            raise ValueError(
                f"{label}: run_meta.requester_attestation.verified must be boolean, "
                f"got {_format_bounded_value(att['verified'])}"
            )
        if (
            "status" in att
            and att["status"] is not None
            and (
                not isinstance(att["status"], str)
                or att["status"] not in VALID_ATTESTATION_STATUSES
            )
        ):
            raise ValueError(
                f"{label}: run_meta.requester_attestation.status invalid: "
                f"{_format_bounded_value(att['status'])}"
            )


def _is_valid_mock_selector(selector: Any) -> bool:
    """Mirror `crates/afl-sim/src/engine/selectors.rs::valid` including 64-bit usize epoch bounds."""
    if not isinstance(selector, str) or not MOCK_SELECTOR_RE.fullmatch(selector):
        return False
    for segment in selector.split("/"):
        if "#poll@" in segment:
            epoch: str | None = segment.split("#poll@", 1)[1]
        else:
            head = segment.split("#", 1)[0]
            epoch = head.split("@", 1)[1] if "@" in head else None
        if epoch is not None and epoch != "*" and (len(epoch) > 20 or int(epoch) > U64_MAX):
            return False
    return True


def _validate_fixture_mocks(mocks: Any, label: str) -> None:
    if not isinstance(mocks, dict):
        raise ValueError(f"{label}: mocks must be an object, got {_format_bounded_value(mocks)}")
    for mk, mv in mocks.items():
        mk_disp = _format_bounded_value(mk, max_chars=MAX_DIAG_KEY_CHARS)
        if not _is_valid_mock_selector(mk):
            raise ValueError(f"{label}: invalid mock selector {mk_disp}")
        if not isinstance(mv, dict):
            raise ValueError(f"{label}: mocks[{mk_disp}] must be an object")
        for obj_field in ("expect_input", "expect_mounts", "expect_filesystem"):
            if (
                obj_field in mv
                and mv[obj_field] is not None
                and not isinstance(mv[obj_field], dict)
            ):
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].{obj_field} must be an object or null, "
                    f"got {_format_bounded_value(mv[obj_field])}"
                )
        if (
            "latency_ms" in mv
            and mv["latency_ms"] is not None
            and not _is_u64(mv["latency_ms"])
        ):
            raise ValueError(
                f"{label}: mocks[{mk_disp}].latency_ms must be u64 or null, "
                f"got {_format_bounded_value(mv['latency_ms'])}"
            )
        if (
            "present" in mv
            and mv["present"] is not None
            and type(mv["present"]) is not bool
        ):
            raise ValueError(
                f"{label}: mocks[{mk_disp}].present must be boolean or null, "
                f"got {_format_bounded_value(mv['present'])}"
            )
        for str_field in ("decision", "bound_payload_digest", "error"):
            if (
                str_field in mv
                and mv[str_field] is not None
                and not isinstance(mv[str_field], str)
            ):
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].{str_field} must be string or null, "
                    f"got {_format_bounded_value(mv[str_field])}"
                )
        if (
            "signers" in mv
            and mv["signers"] is not None
            and (
                not isinstance(mv["signers"], list)
                or not all(isinstance(s, str) for s in mv["signers"])
            )
        ):
            raise ValueError(f"{label}: mocks[{mk_disp}].signers must be list of strings or null")
        if "settled_observations" in mv and mv["settled_observations"] is not None:
            so = mv["settled_observations"]
            if not isinstance(so, dict) or not all(
                isinstance(k, str) and type(v) is bool for k, v in so.items()
            ):
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].settled_observations must map strings to booleans"
                )
        if "decision_proof" in mv and mv["decision_proof"] is not None:
            dp = mv["decision_proof"]
            if not isinstance(dp, dict):
                raise ValueError(f"{label}: mocks[{mk_disp}].decision_proof must be an object or null")
            if not _keys_match_exact(dp, SUITE_FIXTURE_DECISION_PROOF_KEYS):
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].decision_proof keys mismatch "
                    f"{_format_key_mismatch(dp, SUITE_FIXTURE_DECISION_PROOF_KEYS)}"
                )
            if dp["schema"] != EXPECTED_DECISION_PROOF_SCHEMA:
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].decision_proof.schema expected "
                    f"{EXPECTED_DECISION_PROOF_SCHEMA!r}, got {_format_bounded_value(dp['schema'])}"
                )
            sigs = dp["signatures"]
            if not isinstance(sigs, dict) or not all(
                isinstance(k, str) and isinstance(v, str) for k, v in sigs.items()
            ):
                raise ValueError(
                    f"{label}: mocks[{mk_disp}].decision_proof.signatures must map strings to strings"
                )


def _validate_fixture_cumulative_diff_proofs(proofs: Any, label: str) -> None:
    if not isinstance(proofs, dict):
        raise ValueError(
            f"{label}: cumulative_diff_proofs must be an object, got {_format_bounded_value(proofs)}"
        )
    for digest_key, diff_obj in proofs.items():
        dk_disp = _format_bounded_value(digest_key, max_chars=MAX_DIAG_KEY_CHARS)
        if not _is_sha256_digest(digest_key):
            raise ValueError(f"{label}: invalid cumulative_diff_proofs key {dk_disp}")
        if not isinstance(diff_obj, dict):
            raise ValueError(f"{label}: cumulative_diff_proofs[{dk_disp}] must be an object")
        if not _keys_match_exact(diff_obj, SUITE_FIXTURE_CUMULATIVE_DIFF_KEYS):
            raise ValueError(
                f"{label}: cumulative_diff_proofs[{dk_disp}] keys mismatch "
                f"{_format_key_mismatch(diff_obj, SUITE_FIXTURE_CUMULATIVE_DIFF_KEYS)}"
            )
        if diff_obj["schema"] != EXPECTED_CUMULATIVE_DIFF_SCHEMA:
            raise ValueError(
                f"{label}: cumulative_diff_proofs[{dk_disp}].schema expected "
                f"{EXPECTED_CUMULATIVE_DIFF_SCHEMA!r}, got {_format_bounded_value(diff_obj['schema'])}"
            )
        if not isinstance(diff_obj["repo"], str):
            raise ValueError(f"{label}: cumulative_diff_proofs[{dk_disp}].repo must be string")
        for sha_field in ("base_sha", "head_sha"):
            sv = diff_obj[sha_field]
            if not isinstance(sv, str) or not GIT_OBJECT_ID_RE.fullmatch(sv):
                raise ValueError(
                    f"{label}: cumulative_diff_proofs[{dk_disp}].{sha_field} invalid: "
                    f"{_format_bounded_value(sv)}"
                )
        objs = diff_obj["objects"]
        if not isinstance(objs, dict) or len(objs) > MAX_CUMULATIVE_DIFF_OBJECTS:
            raise ValueError(
                f"{label}: cumulative_diff_proofs[{dk_disp}].objects must be object with "
                f"<= {MAX_CUMULATIVE_DIFF_OBJECTS} entries"
            )
        for oid, git_obj in objs.items():
            oid_disp = _format_bounded_value(oid, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(oid, str) or not GIT_OBJECT_ID_RE.fullmatch(oid):
                raise ValueError(
                    f"{label}: cumulative_diff_proofs[{dk_disp}].objects invalid key {oid_disp}"
                )
            if not isinstance(git_obj, dict) or not _keys_match_exact(
                git_obj, SUITE_FIXTURE_GIT_OBJECT_KEYS
            ):
                raise ValueError(
                    f"{label}: cumulative_diff_proofs[{dk_disp}].objects[{oid_disp}] must have exact kind and data"
                )
            if (
                not isinstance(git_obj["kind"], str)
                or git_obj["kind"] not in VALID_GIT_OBJECT_KINDS
            ):
                raise ValueError(
                    f"{label}: cumulative_diff_proofs[{dk_disp}].objects[{oid_disp}].kind invalid: "
                    f"{_format_bounded_value(git_obj['kind'])}"
                )
            if not isinstance(git_obj["data"], str) or not URLSAFE_B64_CHARS_RE.fullmatch(
                git_obj["data"]
            ):
                raise ValueError(
                    f"{label}: cumulative_diff_proofs[{dk_disp}].objects[{oid_disp}].data invalid"
                )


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
        expected_tool_contract = _extract_source_tool_contract(workflow_source)
        sim_bytes = _read_regular_bytes(suite_dir / sc.sim)
        _read_regular_bytes(suite_dir / sc.policy)
        _read_regular_bytes(suite_dir / "afl.env.toml")
        workflow_sha256 = sha256_bytes(afl_bytes)
        fixture_sha256 = sha256_bytes(sim_bytes)
        summary["workflow_sha256"] = workflow_sha256
        summary["fixture_sha256"] = fixture_sha256

        fixture_label = f"fixture {sc.sim}"
        payload = parse_json_strict(sim_bytes.decode("utf-8"), fixture_label)
        if not isinstance(payload, dict):
            raise ValueError(f"{fixture_label}: top-level JSON must be an object")

        schema = payload.get("schema")
        mocks_mode = payload.get("mocks_mode")
        scenario_file = payload.get("scenario")
        summary["schema"] = _bounded_report_scalar(schema)
        summary["mocks_mode"] = _bounded_report_scalar(mocks_mode)
        summary["scenario"] = _bounded_report_scalar(scenario_file)

        if not _keys_match_exact(payload, SUITE_FIXTURE_TOP_KEYS):
            raise ValueError(
                f"{fixture_label}: top-level keys mismatch "
                f"{_format_key_mismatch(payload, SUITE_FIXTURE_TOP_KEYS)}"
            )

        if schema != EXPECTED_SUITE_SCHEMA:
            raise ValueError(
                f"{fixture_label}: expected schema {EXPECTED_SUITE_SCHEMA!r}, "
                f"got {_format_bounded_value(schema)}"
            )
        if scenario_file != sc.afl:
            raise ValueError(
                f"{fixture_label}: expected scenario {sc.afl!r}, "
                f"got {_format_bounded_value(scenario_file)}"
            )
        if mocks_mode != EXPECTED_MOCKS_MODE:
            raise ValueError(
                f"{fixture_label}: expected mocks_mode {EXPECTED_MOCKS_MODE!r}, "
                f"got {_format_bounded_value(mocks_mode)}"
            )

        _raise_if_rust_int_range_violations(payload, fixture_label)
        _validate_fixture_policy(payload.get("policy"), fixture_label)
        _validate_fixture_trust(payload.get("trust"), fixture_label)

        raw_cases = payload.get("cases")
        if not isinstance(raw_cases, list) or not raw_cases:
            raise ValueError(f"{fixture_label}: cases must be a non-empty array")

        expected_cases: list[ExpectedCase] = []
        seen_names: set[str] = set()
        for idx, item in enumerate(raw_cases):
            if not isinstance(item, dict):
                raise ValueError(f"{fixture_label}: cases[{idx}] must be an object")
            if not _keys_match_allowed(
                item,
                SUITE_FIXTURE_CASE_REQ_KEYS,
                SUITE_FIXTURE_CASE_REQ_KEYS | SUITE_FIXTURE_CASE_OPT_KEYS,
            ):
                raise ValueError(
                    f"{fixture_label}: cases[{idx}] keys mismatch "
                    f"{_format_key_mismatch(item, SUITE_FIXTURE_CASE_REQ_KEYS, SUITE_FIXTURE_CASE_REQ_KEYS | SUITE_FIXTURE_CASE_OPT_KEYS)}"
                )
            name = item.get("name")
            if not isinstance(name, str) or not name:
                raise ValueError(f"{fixture_label}: cases[{idx}].name must be a non-empty string")
            name_disp = _format_bounded_value(name, max_chars=MAX_DIAG_KEY_CHARS)
            if name in seen_names:
                raise ValueError(f"{fixture_label}: duplicate fixture case name {name_disp}")
            seen_names.add(name)

            case_label = f"{fixture_label}: case {name_disp}"
            _validate_fixture_run_meta(item.get("run_meta"), case_label)
            if not isinstance(item.get("inputs"), dict):
                raise ValueError(
                    f"{case_label}: inputs must be an object, got {_format_bounded_value(item.get('inputs'))}"
                )
            _validate_fixture_mocks(item.get("mocks"), case_label)
            if "bytestore_fixtures" in item and not isinstance(item["bytestore_fixtures"], dict):
                raise ValueError(
                    f"{case_label}: bytestore_fixtures must be an object, "
                    f"got {_format_bounded_value(item['bytestore_fixtures'])}"
                )
            if "cumulative_diff_proofs" in item:
                _validate_fixture_cumulative_diff_proofs(
                    item["cumulative_diff_proofs"], case_label
                )

            expect = item.get("expect")
            if not isinstance(expect, dict):
                raise ValueError(f"{case_label}: missing expect object")
            if not _keys_match_allowed(
                expect,
                SUITE_FIXTURE_EXPECT_REQ_KEYS,
                SUITE_FIXTURE_EXPECT_REQ_KEYS | SUITE_FIXTURE_EXPECT_OPT_KEYS,
            ):
                raise ValueError(
                    f"{case_label}: expect keys mismatch "
                    f"{_format_key_mismatch(expect, SUITE_FIXTURE_EXPECT_REQ_KEYS, SUITE_FIXTURE_EXPECT_REQ_KEYS | SUITE_FIXTURE_EXPECT_OPT_KEYS)}"
                )
            status = expect.get("status")
            if not isinstance(status, str) or status not in VALID_STATUSES:
                raise ValueError(
                    f"{case_label}: invalid expect.status {_format_bounded_value(status)}"
                )
            reason: str | None = None
            if "reason" in expect and expect["reason"] is not None:
                raw_reason = expect["reason"]
                if not isinstance(raw_reason, str) or raw_reason not in VALID_REASONS:
                    raise ValueError(
                        f"{case_label}: invalid expect.reason {_format_bounded_value(raw_reason)}"
                    )
                reason = raw_reason
            error_code: str | None = None
            if "error_code" in expect and expect["error_code"] is not None:
                raw_ec = expect["error_code"]
                if not isinstance(raw_ec, str):
                    raise ValueError(
                        f"{case_label}: invalid expect.error_code {_format_bounded_value(raw_ec)}"
                    )
                error_code = raw_ec
            outputs: dict[str, Any] = {}
            if "outputs" in expect and expect["outputs"] is not None:
                raw_outputs = expect["outputs"]
                if not isinstance(raw_outputs, dict):
                    raise ValueError(
                        f"{case_label}: expect.outputs must be an object or null, "
                        f"got {_format_bounded_value(raw_outputs)}"
                    )
                outputs = raw_outputs
            audited_dropped_signers: dict[str, list[str]] | None = None
            if "audited_dropped_signers" in expect and expect["audited_dropped_signers"] is not None:
                ads = expect["audited_dropped_signers"]
                if not isinstance(ads, dict) or not all(
                    isinstance(k, str)
                    and isinstance(v, list)
                    and all(isinstance(s, str) for s in v)
                    for k, v in ads.items()
                ):
                    raise ValueError(
                        f"{case_label}: invalid expect.audited_dropped_signers "
                        f"{_format_bounded_value(ads)}"
                    )
                audited_dropped_signers = ads
            valid_quorum_count: int | None = None
            if "valid_quorum_count" in expect and expect["valid_quorum_count"] is not None:
                raw_vqc = expect["valid_quorum_count"]
                if not _is_u64(raw_vqc):
                    raise ValueError(
                        f"{case_label}: expect.valid_quorum_count must be u64 or null, "
                        f"got {_format_bounded_value(raw_vqc)}"
                    )
                valid_quorum_count = raw_vqc
            events_observed_count: int | None = None
            events_observed_names: tuple[str, ...] | None = None
            if "events_observed" in expect and expect["events_observed"] is not None:
                eo = expect["events_observed"]
                if _is_u64(eo):
                    events_observed_count = eo
                elif isinstance(eo, list) and all(isinstance(item_s, str) for item_s in eo):
                    events_observed_names = tuple(eo)
                else:
                    raise ValueError(
                        f"{case_label}: expect.events_observed must be u64, list of strings, or null, "
                        f"got {_format_bounded_value(eo)}"
                    )
            derived_for_batch_present = False
            if "derived_for_batch" in expect and expect["derived_for_batch"] is not None:
                if not isinstance(expect["derived_for_batch"], dict):
                    raise ValueError(
                        f"{case_label}: expect.derived_for_batch must be an object or null, "
                        f"got {_format_bounded_value(expect['derived_for_batch'])}"
                    )
                derived_for_batch_present = True
            if "within_grant_limit" in expect and expect["within_grant_limit"] is not None:
                wgl = expect["within_grant_limit"]
                if not (type(wgl) is bool or _is_u64(wgl)):
                    raise ValueError(
                        f"{case_label}: expect.within_grant_limit must be bool, u64, or null, "
                        f"got {_format_bounded_value(wgl)}"
                    )
            expected_cases.append(
                ExpectedCase(
                    name=name,
                    status=status,
                    reason=reason,
                    error_code=error_code,
                    outputs=outputs,
                    audited_dropped_signers=audited_dropped_signers,
                    valid_quorum_count=valid_quorum_count,
                    events_observed_count=events_observed_count,
                    events_observed_names=events_observed_names,
                    derived_for_batch_present=derived_for_batch_present,
                )
            )

        summary["expected_case_count"] = len(expected_cases)
        summary["expected_unique_passes"] = len(expected_cases) * seeds

        if len(expected_cases) != sc.expected_cases:
            raise ValueError(
                f"{fixture_label}: expected {sc.expected_cases} cases, found {len(expected_cases)}"
            )

        summary["expected_cases"] = [_bounded_report_scalar(c.name) for c in expected_cases]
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
                expected_tool_contract=expected_tool_contract,
                cases=tuple(expected_cases),
            ),
            summary,
        )
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        summary["error"] = _bound_error_text(str(exc))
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
    except OSError as exc:
        return {
            "cmd": cmd,
            "exit_code": 127 if isinstance(exc, FileNotFoundError) else 126,
            "duration_ms": int((time.monotonic() - t0) * 1000),
            "stdout": "",
            "stderr": _bound_error_text(f"failed to launch subprocess: {exc}", max_chars=300),
        }


def validate_version(cmd_res: dict[str, Any]) -> tuple[bool, str, str | None]:
    exit_code = cmd_res.get("exit_code")
    stdout = (cmd_res.get("stdout") or "").strip()
    if exit_code != 0:
        detail = (cmd_res.get("stderr") or stdout or "nonzero exit").strip()[:300]
        return (
            False,
            _bound_error_text(stdout, max_chars=MAX_REPORT_SCALAR_CHARS),
            f"af --version exited {exit_code}: {detail}",
        )
    if not stdout:
        return False, "", "af --version returned empty stdout"
    first_line = stdout.splitlines()[0].strip()
    bounded_line = _bound_error_text(first_line, max_chars=MAX_REPORT_SCALAR_CHARS)
    if not AF_VERSION_RE.match(first_line):
        return (
            False,
            bounded_line,
            f"af --version returned unexpected output: {_format_bounded_value(first_line)}",
        )
    return True, bounded_line, None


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
        entry["schema"] = _bounded_report_scalar(schema)
        entry["source_digest"] = _bounded_report_scalar(source_digest)
        entry["error_count"] = _bounded_report_scalar(error_count)
        entry["warning_count"] = _bounded_report_scalar(warning_count)

        if not _keys_match_exact(payload, DIAGNOSTICS_TOP_KEYS):
            raise ValueError(
                f"check: top-level keys mismatch "
                f"{_format_key_mismatch(payload, DIAGNOSTICS_TOP_KEYS)}"
            )
        _raise_if_rust_int_range_violations(payload, "check")

        if schema != EXPECTED_DIAGNOSTICS_SCHEMA:
            raise ValueError(
                f"check: expected schema {EXPECTED_DIAGNOSTICS_SCHEMA!r}, "
                f"got {_format_bounded_value(schema)}"
            )
        if not _is_sha256_digest(source_digest):
            raise ValueError(
                f"check: invalid source_digest {_format_bounded_value(source_digest)}"
            )
        if expected_suite is not None and source_digest != expected_suite.workflow_sha256:
            raise ValueError(
                f"check: source_digest {source_digest} does not match fixture workflow "
                f"{expected_suite.workflow_sha256}"
            )
        if not _is_strict_int(error_count) or error_count != 0:
            raise ValueError(
                f"check: expected error_count == 0, got {_format_bounded_value(error_count)}"
            )
        if not _is_strict_int(warning_count) or warning_count != 0:
            raise ValueError(
                f"check: expected warning_count == 0, got {_format_bounded_value(warning_count)}"
            )
        if not isinstance(diagnostics, list) or diagnostics:
            raise ValueError(
                f"check: expected empty diagnostics array, got "
                f"{len(diagnostics) if isinstance(diagnostics, list) else type(diagnostics).__name__}"
            )
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = _bound_error_text(str(exc))
    return entry


def _validate_monitor_operands(operands: Any, label: str) -> None:
    if not isinstance(operands, dict):
        raise ValueError(f"{label}: monitor operands must be an object")
    has_grant = "grant" in operands
    expected = MONITOR_OPERAND_REQ_KEYS | ({"grant"} if has_grant else set())
    if not _keys_match_exact(operands, expected):
        raise ValueError(
            f"{label}: monitor operands keys mismatch {_format_key_mismatch(operands, expected)}"
        )
    if not isinstance(operands["name"], str):
        raise ValueError(f"{label}: monitor name must be a string")
    if operands["mode"] not in ("on_diff", "on_tick"):
        raise ValueError(f"{label}: invalid monitor mode {_format_bounded_value(operands['mode'])}")
    if not _is_pos_u64(operands["every_ms"]):
        raise ValueError(
            f"{label}: invalid monitor every_ms {_format_bounded_value(operands['every_ms'])} (must be 1..={U64_MAX})"
        )
    if has_grant:
        grant = operands["grant"]
        if not isinstance(grant, dict) or not _keys_match_exact(grant, MONITOR_GRANT_KEYS):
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
                f"{label}: invalid monitor grant max_sends {_format_bounded_value(grant['max_sends'])} (must be 1..={U64_MAX})"
            )
        if not _is_pos_u64(grant["expires_ms"]):
            raise ValueError(
                f"{label}: invalid monitor grant expires_ms {_format_bounded_value(grant['expires_ms'])} (must be 1..={U64_MAX})"
            )


def _is_restricted_workspace_path(path: Any) -> bool:
    """Mirror `crates/afl-ir/src/tools.rs::restricted_path`."""
    if not isinstance(path, str) or SURROGATE_RE.search(path):
        return False
    if len(path.encode("utf-8")) > 4096:
        return False
    if path.strip() != path:
        return False
    if "\\" in path or ":" in path:
        return False
    if any(unicodedata.category(ch) == "Cc" for ch in path):
        return False
    return all(part not in ("", ".", "..") for part in path.split("/"))


def _validate_call_operands(
    operands: Any, label: str, tool_contract: str | None = None
) -> None:
    """Mirror `crates/afl-ir/src/model.rs::call_operands` and `tools::validate_ir_call`."""
    if not isinstance(operands, dict):
        raise ValueError(f"{label}: call operands must be an object")

    if operands.get("operation") == "@std/agent@1.run@1":
        raw_accepts = operands.get("accepts")
        raw_tools = operands.get("tools")
        read_only = operands.get("read_only")
        if not isinstance(raw_accepts, list):
            raise ValueError(f"{label}: agent.run accepts must be a list")
        accepts_ids: set[str] = set()
        for entry in raw_accepts:
            if not isinstance(entry, str) or entry not in AGENT_TOOL_IDS:
                raise ValueError(
                    f"{label}: invalid agent.run accepts entry {_format_bounded_value(entry)}"
                )
            if entry in accepts_ids:
                raise ValueError(
                    f"{label}: duplicate agent.run accepts entry {_format_bounded_value(entry)}"
                )
            accepts_ids.add(entry)

        if not isinstance(raw_tools, list):
            raise ValueError(f"{label}: agent.run tools must be a list")
        tools_ids: set[str] = set()
        for entry in raw_tools:
            if isinstance(entry, dict):
                if not _keys_match_exact(entry, WORKSPACE_TOOL_BINDING_KEYS):
                    raise ValueError(
                        f"{label}: invalid workspace tool binding keys "
                        f"{_format_key_mismatch(entry, WORKSPACE_TOOL_BINDING_KEYS)}"
                    )
                op_id = entry["operation"]
                bind_path = entry["path"]
                if not isinstance(op_id, str) or op_id not in WORKSPACE_READ_TOOLS:
                    raise ValueError(
                        f"{label}: invalid workspace tool binding operation "
                        f"{_format_bounded_value(op_id)}"
                    )
                if not _is_restricted_workspace_path(bind_path):
                    raise ValueError(
                        f"{label}: invalid workspace tool binding path "
                        f"{_format_bounded_value(bind_path)}"
                    )
                tool_id = op_id
            elif isinstance(entry, str):
                if entry not in AGENT_TOOL_IDS or entry in WORKSPACE_READ_TOOLS:
                    raise ValueError(
                        f"{label}: invalid agent.run tools entry {_format_bounded_value(entry)}"
                    )
                tool_id = entry
            else:
                raise ValueError(
                    f"{label}: invalid agent.run tools entry {_format_bounded_value(entry)}"
                )
            if tool_id in tools_ids:
                raise ValueError(
                    f"{label}: duplicate agent.run tools entry {_format_bounded_value(tool_id)}"
                )
            tools_ids.add(tool_id)

        if type(read_only) is not bool:
            raise ValueError(
                f"{label}: agent.run read_only must be boolean, got {_format_bounded_value(read_only)}"
            )
        if tool_contract != EXPECTED_TOOL_CONTRACT and (accepts_ids or tools_ids):
            raise ValueError(
                f"{label}: tools.contract_required: tool authority in IR requires "
                f"{EXPECTED_TOOL_CONTRACT!r}"
            )
        if not tools_ids.issubset(accepts_ids):
            raise ValueError(f"{label}: agent.run tools must be a subset of accepts")

        workspace = (
            operands.get("workspace_access")
            if isinstance(operands.get("workspace_access"), str)
            else None
        )
        for tool_id in tools_ids:
            if tool_id in PURE_TOOLS:
                continue
            if tool_id in WORKSPACE_READ_TOOLS:
                if not (read_only is True and workspace == "readonly"):
                    raise ValueError(
                        f"{label}: workspace read tool {_format_bounded_value(tool_id)} "
                        f"requires read_only=true and workspace_access='readonly'"
                    )
            elif tool_id in WRITE_TOOLS:
                if not (read_only is False and workspace != "readonly"):
                    raise ValueError(
                        f"{label}: write tool {_format_bounded_value(tool_id)} "
                        f"requires read_only=false and workspace_access!='readonly'"
                    )
            else:
                raise ValueError(
                    f"{label}: unsupported agent tool {_format_bounded_value(tool_id)}"
                )
        if accepts_ids and "memory" in operands:
            raise ValueError(
                f"{label}: agent.run cannot declare memory alongside non-empty accepts"
            )
    elif "accepts" in operands or "tools" in operands:
        raise ValueError(
            f"{label}: accepts/tools are only valid on @std/agent@1.run@1"
        )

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
            raise ValueError(f"{label}: invalid workspace_access {_format_bounded_value(ws)}")


_UNSET_TOOL_CONTRACT = object()


def validate_and_hash_identity_ir(
    ir: Any, label: str, *, expected_tool_contract: Any = _UNSET_TOOL_CONTRACT
) -> str:
    """Validate `afl/ir@7` identity IR matching `crates/afl-ir/src/model.rs::Ir::check_identity`
    and recompute `ir_digest` with an empty digest slot via `Ir::compute_digest`.
    """
    if not isinstance(ir, dict):
        raise ValueError(f"{label}: missing or non-object ir")
    if not _keys_match_allowed(ir, IR_TOP_KEYS, IR_TOP_KEYS | IR_OPT_KEYS):
        raise ValueError(
            f"{label}: ir keys mismatch "
            f"{_format_key_mismatch(ir, IR_TOP_KEYS, IR_TOP_KEYS | IR_OPT_KEYS)}"
        )
    if (
        ir["schema"] != EXPECTED_IR_SCHEMA
        or not _is_strict_int(ir["afl_version"])
        or ir["afl_version"] != EXPECTED_IR_AFL_VERSION
        or ir["opt_mode"] != EXPECTED_IR_OPT_MODE
    ):
        raise ValueError(
            f"{label}: expected {EXPECTED_IR_SCHEMA!r} (afl_version=1, opt_mode='none'), "
            f"got schema={_format_bounded_value(ir['schema'])}, "
            f"afl_version={_format_bounded_value(ir['afl_version'])}, "
            f"opt_mode={_format_bounded_value(ir['opt_mode'])}"
        )
    tool_contract: str | None = None
    if "tool_contract" in ir:
        tc = ir["tool_contract"]
        if not isinstance(tc, str) or tc != EXPECTED_TOOL_CONTRACT:
            raise ValueError(
                f"{label}: tools.contract_mismatch: expected {EXPECTED_TOOL_CONTRACT!r}, "
                f"got {_format_bounded_value(tc)}"
            )
        tool_contract = tc
    if expected_tool_contract is not _UNSET_TOOL_CONTRACT:
        if expected_tool_contract is not None and tool_contract != expected_tool_contract:
            raise ValueError(
                f"{label}: ir.tool_contract {_format_bounded_value(tool_contract)} does not match "
                f"workflow source tool_contract {expected_tool_contract!r}"
            )
        if expected_tool_contract is None and tool_contract is not None:
            raise ValueError(
                f"{label}: unexpected ir.tool_contract {_format_bounded_value(tool_contract)} "
                f"(workflow source does not declare tool_contract)"
            )
    workflow_id = ir["workflow_id"]
    if not isinstance(workflow_id, str) or not IDENTIFIER_RE.fullmatch(workflow_id):
        raise ValueError(f"{label}: invalid ir.workflow_id {_format_bounded_value(workflow_id)}")
    claimed_digest = ir["ir_digest"]
    if not _is_sha256_digest(claimed_digest):
        raise ValueError(f"{label}: invalid ir.ir_digest {_format_bounded_value(claimed_digest)}")

    inputs = ir["inputs"]
    if not isinstance(inputs, list):
        raise ValueError(f"{label}: ir.inputs must be a list")
    for idx, field in enumerate(inputs):
        if (
            not isinstance(field, dict)
            or not _keys_match_exact(field, IR_INPUT_KEYS)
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
            or not _keys_match_exact(field, IR_OUTPUT_KEYS)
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
            or not _keys_match_exact(opcode, IR_OPCODE_KEYS)
            or not isinstance(opcode["path"], str)
            or not isinstance(opcode["op"], str)
            or opcode["op"] not in IDENTITY_OPCODES
            or not isinstance(opcode["operands"], (dict, list))
        ):
            raise ValueError(f"{label}: invalid ir.opcodes[{idx}]")
        if opcode["op"] == "monitor":
            _validate_monitor_operands(opcode["operands"], f"{label}: ir.opcodes[{idx}]")
        elif opcode["op"] == "call":
            _validate_call_operands(
                opcode["operands"], f"{label}: ir.opcodes[{idx}]", tool_contract
            )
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
            or not _keys_match_exact(edge, IR_EDGE_KEYS)
            or not isinstance(edge["from"], str)
            or not isinstance(edge["to"], str)
        ):
            raise ValueError(f"{label}: invalid ir.edges[{idx}]")
        ordered_edges.append({"from": edge["from"], "to": edge["to"]})

    _raise_if_rust_int_range_violations(ir, label)

    # Recompute Ir::compute_digest: serialize in exact Rust struct declaration order with
    # ir_digest == "" and preserved key order inside serde_json::Value fields (preserve_order).
    rebuilt_ir: dict[str, Any] = {
        "schema": ir["schema"],
        "afl_version": ir["afl_version"],
    }
    if tool_contract is not None:
        rebuilt_ir["tool_contract"] = tool_contract
    rebuilt_ir.update(
        {
            "workflow_id": workflow_id,
            "ir_digest": "",
            "inputs": inputs,
            "outputs": outputs,
            "opcodes": ordered_opcodes,
            "edges": ordered_edges,
            "opt_mode": ir["opt_mode"],
        }
    )
    try:
        encoded = _dumps_serde_json(rebuilt_ir).encode("utf-8")
    except UnicodeEncodeError as exc:
        raise ValueError(f"{label}: ir contains non-UTF-8-encodable surrogate code point") from exc
    except RecursionError as exc:
        raise ValueError(f"{label}: ir nesting depth exceeds serialization limit") from exc
    recomputed = sha256_bytes(encoded)
    if claimed_digest != recomputed:
        raise ValueError(
            f"{label}: ir.ir_digest {_format_bounded_value(claimed_digest)} does not match "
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
            f"compile: retired or unsupported compile_schema "
            f"{_format_bounded_value(compile_schema)}; "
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
        if not _keys_match_exact(payload, COMPILATION_TOP_KEYS):
            raise ValueError(
                f"compile: top-level keys mismatch "
                f"{_format_key_mismatch(payload, COMPILATION_TOP_KEYS)}"
            )
        schema = payload.get("schema")
        entry["schema"] = _bounded_report_scalar(schema)
        if schema != EXPECTED_COMPILATION_SCHEMA:
            raise ValueError(
                f"compile: expected schema {EXPECTED_COMPILATION_SCHEMA!r}, got {_format_bounded_value(schema)}"
            )

        if expected_suite is not None:
            expected_tc: Any = expected_suite.expected_tool_contract
        else:
            raw_src = payload.get("source")
            expected_tc = (
                _extract_source_tool_contract(raw_src)
                if isinstance(raw_src, str) and raw_src
                else _UNSET_TOOL_CONTRACT
            )
        ir_digest = validate_and_hash_identity_ir(
            payload.get("ir"), "compile", expected_tool_contract=expected_tc
        )
        entry["ir_digest"] = ir_digest

        source_map = payload.get("source_map")
        if not isinstance(source_map, dict):
            raise ValueError("compile: missing or non-object source_map")
        if not _keys_match_exact(source_map, SOURCEMAP_KEYS):
            raise ValueError(
                f"compile: source_map keys mismatch "
                f"{_format_key_mismatch(source_map, SOURCEMAP_KEYS)}"
            )
        spans = source_map.get("spans")
        if not isinstance(spans, dict):
            raise ValueError("compile: source_map.spans must be an object")
        for span_key, loc in spans.items():
            if (
                not isinstance(span_key, str)
                or not isinstance(loc, dict)
                or not _keys_match_exact(loc, SOURCEMAP_LOCATION_KEYS)
                or not isinstance(loc["file"], str)
                or not loc["file"]
                or not _is_pos_u64(loc["line"])
                or not _is_pos_u64(loc["col"])
                or not _is_u64(loc["byte_start"])
                or not _is_u64(loc["byte_end"])
                or loc["byte_start"] > loc["byte_end"]
            ):
                raise ValueError(
                    f"compile: invalid source_map.spans["
                    f"{_format_bounded_value(span_key, max_chars=MAX_DIAG_KEY_CHARS, max_depth=0)}"
                    f"] location"
                )
        if source_map.get("schema") != EXPECTED_SOURCEMAP_SCHEMA:
            raise ValueError(
                f"compile: expected source_map.schema {EXPECTED_SOURCEMAP_SCHEMA!r}, "
                f"got {_format_bounded_value(source_map.get('schema'))}"
            )
        if source_map.get("ir_digest") != ir_digest:
            raise ValueError(
                f"compile: source_map.ir_digest "
                f"{_format_bounded_value(source_map.get('ir_digest'))} != ir.ir_digest {ir_digest!r}"
            )
        sm_source_digest = source_map.get("source_digest")
        if not _is_sha256_digest(sm_source_digest):
            raise ValueError(
                f"compile: invalid source_map.source_digest "
                f"{_format_bounded_value(sm_source_digest)}"
            )
        if expected_suite is not None and sm_source_digest != expected_suite.workflow_sha256:
            raise ValueError(
                f"compile: source_map.source_digest {sm_source_digest} does not match "
                f"fixture workflow {expected_suite.workflow_sha256}"
            )

        closure_digest = payload.get("closure_digest")
        if not _is_sha256_digest(closure_digest):
            raise ValueError(
                f"compile: invalid closure_digest {_format_bounded_value(closure_digest)}"
            )
        entry["closure_digest"] = closure_digest

        recomputed_closure_digest = validate_and_hash_lock_closure(
            payload.get("closure"), sm_source_digest, "compile"
        )
        if closure_digest != recomputed_closure_digest:
            raise ValueError(
                f"compile: closure_digest {_format_bounded_value(closure_digest)} does not match "
                f"recomputed closure digest {recomputed_closure_digest!r}"
            )

        package_files = payload.get("package_files")
        if not isinstance(package_files, dict) or not all(
            isinstance(pk, str) and isinstance(pv, str) for pk, pv in package_files.items()
        ):
            raise ValueError("compile: package_files must be an object mapping strings to strings")

        embedded_source = payload.get("source")
        if not isinstance(embedded_source, str) or not embedded_source:
            raise ValueError("compile: missing or empty embedded source")
        embedded_source_bytes = embedded_source.encode("utf-8")
        embedded_digest = sha256_bytes(embedded_source_bytes)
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

        # Validate every source_map span directly against its referenced source bytes
        # matching crates/afl-ir/src/lib.rs::Location::new (UTF-8 char boundaries + 1-based line/col).
        pkg_bytes_cache: dict[str, bytes] = {}
        expected_afl_file = expected_suite.afl_file if expected_suite is not None else None
        for span_key, loc in spans.items():
            k_disp = _format_bounded_value(span_key, max_chars=MAX_DIAG_KEY_CHARS, max_depth=0)
            span_file = loc["file"]
            if expected_afl_file is not None:
                if span_file == expected_afl_file:
                    src_bytes = embedded_source_bytes
                elif span_file in package_files:
                    src_bytes = pkg_bytes_cache.get(span_file)
                    if src_bytes is None:
                        src_bytes = package_files[span_file].encode("utf-8")
                        pkg_bytes_cache[span_file] = src_bytes
                else:
                    raise ValueError(
                        f"compile: invalid source_map.spans[{k_disp}] unknown file "
                        f"{_format_bounded_value(span_file)}"
                    )
            else:
                if span_file in package_files:
                    src_bytes = pkg_bytes_cache.get(span_file)
                    if src_bytes is None:
                        src_bytes = package_files[span_file].encode("utf-8")
                        pkg_bytes_cache[span_file] = src_bytes
                else:
                    src_bytes = embedded_source_bytes
            b_start = loc["byte_start"]
            b_end = loc["byte_end"]
            src_len = len(src_bytes)
            if b_end > src_len:
                raise ValueError(
                    f"compile: invalid source_map.spans[{k_disp}] byte range "
                    f"{b_start}..{b_end} exceeds source length {src_len}"
                )
            if (b_start < src_len and (src_bytes[b_start] & 0xC0) == 0x80) or (
                b_end < src_len and (src_bytes[b_end] & 0xC0) == 0x80
            ):
                raise ValueError(
                    f"compile: invalid source_map.spans[{k_disp}] byte offset "
                    f"{b_start}..{b_end} is not on a UTF-8 character boundary"
                )
            before_bytes = src_bytes[:b_start]
            expected_line = before_bytes.count(b"\n") + 1
            last_nl = before_bytes.rfind(b"\n")
            line_prefix_bytes = before_bytes if last_nl == -1 else before_bytes[last_nl + 1 :]
            expected_col = len(line_prefix_bytes.decode("utf-8")) + 1
            if loc["line"] != expected_line or loc["col"] != expected_col:
                raise ValueError(
                    f"compile: invalid source_map.spans[{k_disp}] coordinates "
                    f"line={loc['line']}, col={loc['col']} != expected "
                    f"line={expected_line}, col={expected_col} at byte_start={b_start}"
                )

        _raise_if_rust_int_range_violations(payload, "compile")
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = _bound_error_text(str(exc))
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
        entry["source"] = _bounded_report_scalar(source)
        entry["ir_digest"] = _bounded_report_scalar(ir_digest)
        if not _keys_match_exact(item, SCAFFOLD_MOCKS_ITEM_KEYS):
            raise ValueError(
                f"scaffold-mocks: entry[0] keys mismatch "
                f"{_format_key_mismatch(item, SCAFFOLD_MOCKS_ITEM_KEYS)}"
            )
        _raise_if_rust_int_range_violations(payload, "scaffold-mocks")

        if source != sc.afl:
            raise ValueError(
                f"scaffold-mocks: expected source {sc.afl!r}, got {_format_bounded_value(source)}"
            )
        if not _is_sha256_digest(ir_digest):
            raise ValueError(
                f"scaffold-mocks: invalid ir_digest {_format_bounded_value(ir_digest)}"
            )
        if expected_ir_digest is not None and ir_digest != expected_ir_digest:
            raise ValueError(
                f"scaffold-mocks: ir_digest {ir_digest} != compiled ir_digest {expected_ir_digest}"
            )
        _validate_fixture_mocks(mocks, "scaffold-mocks")
        entry["passed"] = True
    except ValueError as exc:
        entry["error"] = _bound_error_text(str(exc))
    return entry


def _validate_case_events(
    events: Any,
    counts: dict[str, int],
    ctx: str,
    *,
    max_samples: int = MAX_DIAGNOSTIC_SAMPLES,
) -> tuple[int, list[str]]:
    """Validate event list invariants with in-place bounded diagnostics: (error_count, samples)."""
    error_count = 0
    samples: list[str] = []

    def _record(msg_fn: Any) -> None:
        nonlocal error_count
        error_count += 1
        if len(samples) < max_samples:
            samples.append(msg_fn() if callable(msg_fn) else msg_fn)

    if not isinstance(events, list):
        _record(f"{ctx}: events must be an array")
        return error_count, samples
    if not events:
        _record(f"{ctx}: events must be non-empty")
        return error_count, samples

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
    had_structural_event_error = False

    for idx, ev in enumerate(events):
        if not isinstance(ev, dict):
            had_structural_event_error = True
            _record(lambda i=idx: f"{ctx}: events[{i}] must be an object")
            continue
        if not _keys_match_exact(ev, EVENT_KEYS):
            had_structural_event_error = True
            _record(
                lambda i=idx, e=ev: (
                    f"{ctx}: events[{i}] keys mismatch: "
                    f"missing={sorted(k for k in EVENT_KEYS if k not in e)}, "
                    f"extra={_format_bounded_keys(e, exclude=EVENT_KEYS)}"
                )
            )
            continue
        seq = ev["sequence"]
        boot = ev["boot_ms"]
        step = ev["step"]
        kind = ev["kind"]
        if not _is_u64(seq):
            had_structural_event_error = True
            _record(
                lambda i=idx, s=seq: f"{ctx}: events[{i}].sequence invalid: {_format_bounded_value(s)}"
            )
            continue
        if not _is_u64(boot):
            had_structural_event_error = True
            _record(
                lambda i=idx, b=boot: f"{ctx}: events[{i}].boot_ms invalid: {_format_bounded_value(b)}"
            )
            continue
        if not isinstance(step, str) or not isinstance(kind, str):
            had_structural_event_error = True
            _record(lambda i=idx: f"{ctx}: events[{i}] step/kind must be strings")
            continue
        if idx == 0 and seq != 0:
            _record(lambda s=seq: f"{ctx}: events[0].sequence must be 0, got {s}")
        elif prev_seq is not None and seq != prev_seq + 1:
            _record(
                lambda ps=prev_seq, s=seq: f"{ctx}: non-consecutive event sequence {ps} -> {s}"
            )
        if prev_boot is not None and boot < prev_boot:
            _record(
                lambda pb=prev_boot, b=boot: f"{ctx}: non-monotonic event boot_ms {pb} -> {b}"
            )
        prev_seq = seq
        prev_boot = boot
        if kind in kind_counts:
            kind_counts[kind] += 1
            first_by_kind.setdefault(kind, ev)

    if not had_structural_event_error:
        if kind_counts["remote_committed"] != counts["remote_mutations"]:
            _record(
                lambda: (
                    f"{ctx}: remote_committed events ({kind_counts['remote_committed']}) != "
                    f"counts.remote_mutations ({counts['remote_mutations']})"
                )
            )
        if kind_counts["receipt_consumed"] != counts["receipts_consumed"]:
            _record(
                lambda: (
                    f"{ctx}: receipt_consumed events ({kind_counts['receipt_consumed']}) != "
                    f"counts.receipts_consumed ({counts['receipts_consumed']})"
                )
            )
        if kind_counts["remote_reconciled"] != counts["fault_reconciliations"]:
            _record(
                lambda: (
                    f"{ctx}: remote_reconciled events ({kind_counts['remote_reconciled']}) != "
                    f"counts.fault_reconciliations ({counts['fault_reconciliations']})"
                )
            )
        if kind_counts["completion_lost"] != kind_counts["remote_reconciled"]:
            _record(
                lambda: (
                    f"{ctx}: completion_lost events ({kind_counts['completion_lost']}) != "
                    f"remote_reconciled events ({kind_counts['remote_reconciled']})"
                )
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
                _record(lambda m=missing: f"{ctx}: reconciliation missing events {m}")
            else:
                ordered = [first_by_kind[k] for k in needed]
                steps = {e["step"] for e in ordered}
                if len(steps) != 1:
                    _record(
                        lambda st=steps: (
                            f"{ctx}: reconciliation events span multiple steps "
                            f"{_format_bounded_value(sorted(st))}"
                        )
                    )
                seqs = [e["sequence"] for e in ordered]
                if seqs != sorted(seqs) or len(set(seqs)) != len(seqs):
                    _record(lambda sq=seqs: f"{ctx}: reconciliation events out of order: {sq}")
    return error_count, samples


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
            f"simulation: invalid expected seed range "
            f"{_format_bounded_value(expected_seed_start)}..={_format_bounded_value(expected_seed_end)} "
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

    if not _keys_match_exact(parsed, REPORT_TOP_KEYS):
        errors.append(
            f"simulation: top-level keys mismatch {_format_key_mismatch(parsed, REPORT_TOP_KEYS)}"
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

    summary["schema"] = (
        schema if isinstance(schema, str) and len(schema) <= 128 else _format_bounded_value(schema)
    )
    summary["cost_mode"] = (
        cost_mode
        if isinstance(cost_mode, str) and len(cost_mode) <= 128
        else _format_bounded_value(cost_mode)
    )
    summary["paid_budget_verified"] = (
        paid_budget_verified
        if type(paid_budget_verified) is bool
        else _format_bounded_value(paid_budget_verified)
    )
    summary["faults"] = faults if type(faults) is bool else _format_bounded_value(faults)
    summary["seed_start"] = (
        seed_start if _is_strict_int(seed_start) and I64_MIN <= seed_start <= U64_MAX else _format_bounded_value(seed_start)
    )
    summary["seed_end"] = (
        seed_end if _is_strict_int(seed_end) and I64_MIN <= seed_end <= U64_MAX else _format_bounded_value(seed_end)
    )
    summary["cases_passed"] = (
        reported_passed if _is_strict_int(reported_passed) and I64_MIN <= reported_passed <= U64_MAX else _format_bounded_value(reported_passed)
    )
    summary["cases_failed"] = (
        reported_failed if _is_strict_int(reported_failed) and I64_MIN <= reported_failed <= U64_MAX else _format_bounded_value(reported_failed)
    )

    if schema != EXPECTED_SIM_REPORT_SCHEMA:
        errors.append(
            f"simulation: expected schema {EXPECTED_SIM_REPORT_SCHEMA!r}, got {_format_bounded_value(schema)}"
        )
    if cost_mode != EXPECTED_COST_MODE:
        errors.append(
            f"simulation: expected cost_mode {EXPECTED_COST_MODE!r}, got {_format_bounded_value(cost_mode)}"
        )
    if type(paid_budget_verified) is not bool:
        errors.append(
            f"simulation: paid_budget_verified must be boolean, got {_format_bounded_value(paid_budget_verified)}"
        )
    if faults is not True:
        errors.append(f"simulation: expected faults=true, got {_format_bounded_value(faults)}")
    if not _is_strict_int(seed_start) or seed_start != expected_seed_start:
        errors.append(
            f"simulation: expected seed_start={expected_seed_start}, got {_format_bounded_value(seed_start)}"
        )
    if not _is_strict_int(seed_end) or seed_end != expected_seed_end:
        errors.append(
            f"simulation: expected seed_end={expected_seed_end}, got {_format_bounded_value(seed_end)}"
        )
    if not _is_strict_int(reported_failed) or reported_failed != 0:
        errors.append(f"simulation: expected failed=0, got {_format_bounded_value(reported_failed)}")
    if not _is_strict_int(reported_passed) or reported_passed != expected_unique:
        errors.append(
            f"simulation: expected passed={expected_unique}, got {_format_bounded_value(reported_passed)}"
        )

    if not isinstance(suites, list) or len(suites) != 1:
        errors.append(
            f"simulation: expected suites array of length 1, got "
            f"{len(suites) if isinstance(suites, list) else type(suites).__name__}"
        )
        int_vio_count, int_vio_samples = _find_rust_int_range_violations(parsed, "simulation")
        if int_vio_count > 0:
            errors.append(
                f"simulation: {int_vio_count} integer(s) outside Rust [i64::MIN, u64::MAX] range "
                f"(e.g. {'; '.join(int_vio_samples)})"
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

    if not _keys_match_exact(suite, SUITE_REPORT_KEYS):
        errors.append(
            f"simulation: suites[0] keys mismatch {_format_key_mismatch(suite, SUITE_REPORT_KEYS)}"
        )

    suite_file = suite.get("file")
    suite_ir_digest = suite.get("ir_digest")
    suite_error = suite.get("error")
    cases = suite.get("cases")

    summary["file"] = (
        suite_file
        if isinstance(suite_file, str) and len(suite_file) <= 256
        else _format_bounded_value(suite_file)
    )
    summary["ir_digest"] = (
        suite_ir_digest
        if isinstance(suite_ir_digest, str) and len(suite_ir_digest) <= 128
        else _format_bounded_value(suite_ir_digest)
    )

    suite_file_is_str = isinstance(suite_file, str)
    if suite_error is not None:
        errors.append(f"simulation: suite error: {_format_bounded_value(suite_error)}")
    if not suite_file_is_str:
        errors.append(
            f"simulation: suite file identity must be string {sc.sim!r}, got "
            f"{type(suite_file).__name__} ({_format_bounded_value(suite_file)})"
        )
    elif suite_file != sc.sim:
        errors.append(
            f"simulation: suite file identity mismatch: expected {sc.sim!r}, got {_format_bounded_value(suite_file)}"
        )
    if not _is_sha256_digest(suite_ir_digest):
        errors.append(f"simulation: invalid suite ir_digest {_format_bounded_value(suite_ir_digest)}")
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
    max_diag_sample = MAX_DIAGNOSTIC_SAMPLES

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

        keys_match = _keys_match_exact(case, CASE_REPORT_KEYS)
        if not keys_match:
            if len(per_case_error_samples) < max_diag_sample:
                _record_case_error(
                    f"simulation: cases[{idx}] keys mismatch "
                    f"{_format_key_mismatch(case, CASE_REPORT_KEYS)}"
                )
            else:
                per_case_error_count += 1

        has_name = "name" in case
        has_seed = "seed" in case
        name = case.get("name")
        seed = case.get("seed")
        ctx_name = (
            name
            if isinstance(name, str) and len(name) <= MAX_DIAG_KEY_CHARS
            else _format_bounded_value(name, max_chars=MAX_DIAG_KEY_CHARS, max_depth=0)
        )
        ctx_seed = _format_bounded_value(seed, max_chars=32, max_depth=0)
        ctx = f"{sc.id}/{ctx_name}@seed={ctx_seed}"

        name_is_str = has_name and isinstance(name, str)
        seed_is_int = has_seed and _is_strict_int(seed)
        seed_in_range = seed_is_int and (expected_seed_start <= seed <= expected_seed_end)

        # Always run expected/unexpected pair and duplicate tracking whenever the case dict
        # carries a well-typed (name, seed), even if the case dict also has extra/missing keys
        # or an unexpected case name / out-of-range integer seed.
        pair: tuple[str, str, int] | None = None
        is_expected_pair = False
        if name_is_str and seed_is_int:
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

        if not name_is_str:
            if has_name:
                _record_case_error(
                    f"simulation: cases[{idx}] unexpected case name {_format_bounded_value(name)}"
                )
            continue
        if not seed_is_int:
            if name not in expected_by_name:
                _record_case_error(
                    f"simulation: cases[{idx}] unexpected case name {_format_bounded_value(name)}"
                )
            if has_seed:
                _record_case_error(
                    f"{ctx}: seed {_format_bounded_value(seed)} out of expected range "
                    f"{expected_seed_start}..={expected_seed_end}"
                )
            continue
        if name not in expected_by_name:
            _record_case_error(
                f"simulation: cases[{idx}] unexpected case name {_format_bounded_value(name)}"
            )
            if not seed_in_range:
                _record_case_error(
                    f"{ctx}: seed {_format_bounded_value(seed)} out of expected range "
                    f"{expected_seed_start}..={expected_seed_end}"
                )
            continue
        if not seed_in_range:
            _record_case_error(
                f"{ctx}: seed {_format_bounded_value(seed)} out of expected range "
                f"{expected_seed_start}..={expected_seed_end}"
            )
            continue
        if not keys_match:
            # Pair & duplicate accounting already completed above; do not admit schema-invalid rows.
            continue

        case_failed = False

        def _case_err(msg_or_fn: Any) -> None:
            nonlocal case_failed, per_case_error_count
            case_failed = True
            per_case_error_count += 1
            if len(per_case_error_samples) < max_diag_sample:
                per_case_error_samples.append(msg_or_fn() if callable(msg_or_fn) else msg_or_fn)

        def _case_err_batch(count: int, batch_samples: list[str]) -> None:
            nonlocal case_failed, per_case_error_count
            if count <= 0:
                return
            case_failed = True
            per_case_error_count += count
            remaining = max_diag_sample - len(per_case_error_samples)
            if remaining > 0:
                per_case_error_samples.extend(batch_samples[:remaining])

        if case["passed"] is not True:
            _case_err(
                lambda: f"{ctx}: passed is {_format_bounded_value(case['passed'])}, expected True"
            )

        failures = case["failures"]
        if not isinstance(failures, list) or failures:
            _case_err(
                lambda: f"{ctx}: expected empty failures list, got {_format_bounded_value(failures)}"
            )

        exp = expected_by_name[name]
        status = case["status"]
        if not isinstance(status, str) or status != exp.status:
            _case_err(
                lambda: (
                    f"{ctx}: outcome status mismatch: expected {_format_bounded_value(exp.status)}, "
                    f"got {_format_bounded_value(status)}"
                )
            )

        reason = case["reason"]
        if reason is not None and (not isinstance(reason, str) or reason not in VALID_REASONS):
            _case_err(lambda: f"{ctx}: invalid reason {_format_bounded_value(reason)}")
        if exp.reason is not None and reason != exp.reason:
            _case_err(
                lambda: (
                    f"{ctx}: outcome reason mismatch: expected {_format_bounded_value(exp.reason)}, "
                    f"got {_format_bounded_value(reason)}"
                )
            )
        if exp.reason is None and exp.status == "succeeded" and reason is not None:
            _case_err(
                lambda: f"{ctx}: unexpected non-null reason {_format_bounded_value(reason)} on succeeded case"
            )

        error_code = case["error_code"]
        if error_code is not None and not isinstance(error_code, str):
            _case_err(lambda: f"{ctx}: invalid error_code {_format_bounded_value(error_code)}")
        if exp.error_code is not None and error_code != exp.error_code:
            _case_err(
                lambda: (
                    f"{ctx}: error_code mismatch: expected {_format_bounded_value(exp.error_code)}, "
                    f"got {_format_bounded_value(error_code)}"
                )
            )
        if exp.error_code is None and exp.status == "succeeded" and error_code is not None:
            _case_err(
                lambda: f"{ctx}: unexpected non-null error_code {_format_bounded_value(error_code)} on succeeded case"
            )

        if case["detail"] is not None and not isinstance(case["detail"], str):
            _case_err(f"{ctx}: detail must be string or null")

        outputs = case["outputs"]
        if not isinstance(outputs, dict):
            _case_err(f"{ctx}: outputs must be an object")
        else:
            for out_k, out_v in exp.outputs.items():
                if out_k not in outputs or not _strict_json_equal(outputs[out_k], out_v):
                    actual_v = outputs.get(out_k)
                    _case_err(
                        lambda k=out_k, ev=out_v, av=actual_v: (
                            f"{ctx}: output {_format_bounded_value(k, max_chars=MAX_DIAG_KEY_CHARS)} "
                            f"mismatch: expected {_format_bounded_value(ev)} "
                            f"({type(ev).__name__}), got {_format_bounded_value(av)} "
                            f"({type(av).__name__})"
                        )
                    )
            out_budget = max(0, max_diag_sample - len(per_case_error_samples))
            out_int_vio_count, out_int_vio_samples = _find_rust_int_range_violations(
                outputs, f"{ctx}: outputs", max_samples=out_budget
            )
            _case_err_batch(out_int_vio_count, out_int_vio_samples)

        for field_name in ("boot_ms", "active_ms", "valid_quorum_count"):
            if not _is_u64(case[field_name]):
                _case_err(
                    lambda fn=field_name: f"{ctx}: invalid {fn}={_format_bounded_value(case[fn])}"
                )
        if (
            exp.valid_quorum_count is not None
            and _is_u64(case["valid_quorum_count"])
            and case["valid_quorum_count"] != exp.valid_quorum_count
        ):
            _case_err(
                lambda: (
                    f"{ctx}: valid_quorum_count mismatch: expected {exp.valid_quorum_count}, "
                    f"got {_format_bounded_value(case['valid_quorum_count'])}"
                )
            )
        if not _is_i64(case["utc_ms"]):
            _case_err(lambda: f"{ctx}: invalid utc_ms={_format_bounded_value(case['utc_ms'])}")
        valid_ads = isinstance(case["audited_dropped_signers"], dict) and all(
            isinstance(k, str)
            and isinstance(v, list)
            and all(isinstance(item, str) for item in v)
            for k, v in case["audited_dropped_signers"].items()
        )
        if not valid_ads:
            _case_err(f"{ctx}: invalid audited_dropped_signers")
        elif exp.audited_dropped_signers is not None and not _strict_json_equal(
            case["audited_dropped_signers"], exp.audited_dropped_signers
        ):
            _case_err(
                lambda: (
                    f"{ctx}: audited_dropped_signers mismatch: "
                    f"expected {_format_bounded_value(exp.audited_dropped_signers)}, "
                    f"got {_format_bounded_value(case['audited_dropped_signers'])}"
                )
            )
        if exp.events_observed_count is not None and isinstance(case["events"], list):
            monitor_event_count = sum(
                1
                for ev in case["events"]
                if isinstance(ev, dict) and ev.get("kind") == "monitor_event"
            )
            if monitor_event_count != exp.events_observed_count:
                _case_err(
                    lambda actual=monitor_event_count, expected=exp.events_observed_count: (
                        f"{ctx}: events_observed count mismatch: expected {expected} "
                        f"monitor_event entries, got {actual}"
                    )
                )
        if exp.events_observed_names is not None and isinstance(case["events"], list):
            observed_kinds = {
                ev.get("kind")
                for ev in case["events"]
                if isinstance(ev, dict) and isinstance(ev.get("kind"), str)
            }
            missing_ev_names = [
                ev_name
                for ev_name in exp.events_observed_names
                if ev_name not in observed_kinds
            ]
            if missing_ev_names:
                _case_err(
                    lambda mn=missing_ev_names: (
                        f"{ctx}: events_observed mismatch: missing "
                        f"{_format_bounded_value(mn)}"
                    )
                )
        if exp.derived_for_batch_present:
            _case_err(
                f"{ctx}: expect.derived_for_batch is non-null (unsupported beyond RC1), case cannot pass"
            )

        cost = case["cost"]
        if not isinstance(cost, dict) or not _keys_match_exact(cost, COST_KEYS):
            _case_err(f"{ctx}: invalid cost object")
        else:
            if type(cost["paid_budget_verified"]) is not bool:
                _case_err(f"{ctx}: cost.paid_budget_verified must be boolean")
            else:
                observed_cost_count += 1
                if not cost["paid_budget_verified"]:
                    observed_cost_all_true = False
            for usd_field in ("settled_ceiling_usd", "outstanding_ceiling_usd"):
                usd_val = cost[usd_field]
                if not isinstance(usd_val, str) or not DECIMAL_USD_RE.fullmatch(usd_val):
                    _case_err(
                        lambda uf=usd_field, uv=usd_val: (
                            f"{ctx}: invalid cost.{uf}={_format_bounded_value(uv)}"
                        )
                    )

        counts = case["counts"]
        valid_counts = (
            isinstance(counts, dict)
            and _keys_match_exact(counts, COUNT_KEYS)
            and all(_is_u64(counts[k]) for k in COUNT_FIELDS)
        )
        if not valid_counts:
            _case_err(lambda: f"{ctx}: invalid counts object {_format_bounded_value(counts)}")
        else:
            rm = counts["remote_mutations"]
            rc = counts["receipts_consumed"]
            fr = counts["fault_reconciliations"]
            reconciliations_total += fr

            ev_budget = max(0, max_diag_sample - len(per_case_error_samples))
            ev_err_count, ev_err_samples = _validate_case_events(
                case["events"], counts, ctx, max_samples=ev_budget
            )
            _case_err_batch(ev_err_count, ev_err_samples)

            if exp.status in DENIAL_OR_ESCALATION_STATUSES:
                denial_checked += 1
                denial_writes += rm
                if rm != 0:
                    _case_err(
                        f"{ctx}: denial/escalation case had unexpected write: remote_mutations={rm} (expected 0)"
                    )
                if rc != 0:
                    _case_err(
                        f"{ctx}: denial/escalation case consumed receipt: receipts_consumed={rc} (expected 0)"
                    )
                if fr != 0:
                    _case_err(
                        f"{ctx}: denial/escalation case had reconciliation: fault_reconciliations={fr} (expected 0)"
                    )
            else:
                exp_writes = sc.expected_remote_mutations_on_success
                if rm != exp_writes:
                    _case_err(
                        f"{ctx}: unexpected remote_mutations={rm} (expected {exp_writes})"
                    )
                if rc != exp_writes:
                    _case_err(
                        f"{ctx}: unexpected receipts_consumed={rc} (expected {exp_writes})"
                    )
                if exp_writes == 0 and fr != 0:
                    _case_err(
                        f"{ctx}: unexpected fault_reconciliations={fr} on zero-write workflow"
                    )
                if exp_writes > 0 and fr > exp_writes:
                    _case_err(
                        f"{ctx}: fault_reconciliations={fr} exceeds expected writes ({exp_writes})"
                    )

            if (
                sc.id == RECOVERY_SCENARIO_ID
                and name == RECOVERY_CASE_NAME
                and seed == RECOVERY_SEED
            ):
                recovery_seed_8 = {k: counts[k] for k in COUNT_FIELDS}
                if rm != 1:
                    _case_err(
                        f"{ctx}: seed 8 must have 1 simulated write (remote_mutations=1), got {rm}"
                    )
                if rc != 1:
                    _case_err(
                        f"{ctx}: seed 8 must have 1 consumed receipt (receipts_consumed=1), got {rc}"
                    )
                if fr != 1:
                    _case_err(
                        f"{ctx}: seed 8 must have 1 reconciliation (fault_reconciliations=1), got {fr}"
                    )

        if not case_failed and is_expected_pair and pair is not None:
            passed_unique_pairs.add(pair)

    # Aggregate completeness diagnostics: always emitted (never truncated by per-case or duplicate spam)
    # and computed in strictly O(|expected_cases| + |observed_cases|) time without full-set sorting.
    aggregate_errors: list[str] = []

    if duplicate_count > 0:
        sample = ", ".join(_format_bounded_pair(p) for p in duplicate_sample)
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
        sample = ", ".join(_format_bounded_pair(p) for p in missing_sample)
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
        sample = ", ".join(_format_bounded_pair(p) for p in extra_sample)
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
            f"simulation: top-level paid_budget_verified={_format_bounded_value(paid_budget_verified)} "
            f"disagrees with per-case cost.paid_budget_verified"
        )

    # Full recursive (iterative) Rust integer range validation across the entire parsed report,
    # catching any integer outside [i64::MIN, u64::MAX] even in extra/nested fields.
    int_vio_count, int_vio_samples = _find_rust_int_range_violations(parsed, "simulation")
    if int_vio_count > 0:
        aggregate_errors.append(
            f"simulation: {int_vio_count} integer(s) outside Rust [i64::MIN, u64::MAX] range "
            f"(e.g. {'; '.join(int_vio_samples)})"
        )

    all_errors: list[str] = list(errors)
    all_errors.extend(per_case_error_samples)
    if per_case_error_count > len(per_case_error_samples):
        omitted = per_case_error_count - len(per_case_error_samples)
        err_word = "error" if omitted == 1 else "errors"
        all_errors.append(f"simulation: {omitted} additional per-case {err_word} omitted")
    all_errors.extend(aggregate_errors)

    all_errors = [_bound_error_text(e) for e in all_errors]
    summary["unique_passes"] = len(passed_unique_pairs)
    summary["duplicate_pairs"] = duplicate_count
    summary["missing_pairs"] = missing_count
    summary["denial_escalation_cases_checked"] = denial_checked
    summary["denial_escalation_writes"] = denial_writes
    summary["reconciliations_total"] = reconciliations_total
    summary["recovery_seed_8"] = recovery_seed_8
    summary["errors"] = all_errors
    if all_errors:
        joined = "; ".join(all_errors[:5])
        if len(all_errors) > 5:
            joined += f" (+{len(all_errors) - 5} more)"
        summary["error"] = _bound_error_text(joined, max_chars=750)
    else:
        summary["passed"] = True

    return summary


USER_HOME_PREFIX_RE = re.compile(r"/(?:Users|home)/[^/\s:'\",;)\]]+")


def _redact_text(text: str) -> str:
    try:
        home = str(Path.home().resolve())
    except (OSError, RuntimeError):
        home = ""
    if len(home) > 1 and home not in ("/tmp", "/private/tmp", "/var"):
        text = re.sub(
            re.escape(home) + r"(?=/|\s|['\",;)\]]|$)",
            "$HOME",
            text,
        )
    return USER_HOME_PREFIX_RE.sub("$HOME", text)


def _redact_path(path_str: str) -> str:
    return _redact_text(path_str)


def redact_value(value: Any, *, max_depth: int = MAX_JSON_DEPTH) -> Any:
    """Iteratively scrub local home directory paths from all strings and JSON object keys."""
    if isinstance(value, str):
        return _redact_text(value)
    if not isinstance(value, (list, dict)):
        return value
    if max_depth <= 0:
        return "<max-depth-exceeded>"

    if isinstance(value, list):
        root_out: Any = []
        frames: list[tuple[bool, Any, Any]] = [(False, root_out, iter(value))]
    else:
        root_out = {}
        frames = [(True, root_out, iter(value.items()))]

    while frames:
        is_dict, target, it = frames[-1]
        try:
            entry = next(it)
        except StopIteration:
            frames.pop()
            continue
        if is_dict:
            raw_key, child = entry
            key = _redact_text(raw_key) if isinstance(raw_key, str) else raw_key
            if key in target:
                suffix = 2
                while f"{key} ({suffix})" in target:
                    suffix += 1
                key = f"{key} ({suffix})"
            if isinstance(child, list):
                if len(frames) + 1 > max_depth:
                    target[key] = "<max-depth-exceeded>"
                else:
                    child_out: Any = []
                    target[key] = child_out
                    frames.append((False, child_out, iter(child)))
            elif isinstance(child, dict):
                if len(frames) + 1 > max_depth:
                    target[key] = "<max-depth-exceeded>"
                else:
                    child_out = {}
                    target[key] = child_out
                    frames.append((True, child_out, iter(child.items())))
            else:
                target[key] = _redact_text(child) if isinstance(child, str) else child
        else:
            child = entry
            if isinstance(child, list):
                if len(frames) + 1 > max_depth:
                    target.append("<max-depth-exceeded>")
                else:
                    child_out = []
                    target.append(child_out)
                    frames.append((False, child_out, iter(child)))
            elif isinstance(child, dict):
                if len(frames) + 1 > max_depth:
                    target.append("<max-depth-exceeded>")
                else:
                    child_out = {}
                    target.append(child_out)
                    frames.append((True, child_out, iter(child.items())))
            else:
                target.append(_redact_text(child) if isinstance(child, str) else child)
    return root_out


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
    try:
        tmp_ctx = tempfile.TemporaryDirectory(prefix="af-golden-trust-")
    except OSError as exc:
        summary["error"] = _bound_error_text(f"trust verification tempdir setup failed: {exc}")
        return summary
    with tmp_ctx as tmp:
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
            summary["error"] = _bound_error_text(f"trust-preimage setup failed: {exc}")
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
        raise ValueError(
            f"seeds must be a positive u64 integer (1..={U64_MAX}), got {_format_bounded_value(seeds)}"
        )
    if compile_schema != EXPECTED_COMPILATION_SCHEMA:
        raise ValueError(
            f"retired or unsupported compile_schema {_format_bounded_value(compile_schema)}; "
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
    try:
        actual = Path(actual_raw)
        if not actual.is_absolute() and base_dir is not None:
            actual = base_dir / actual
        return actual.resolve() == expected_path.resolve()
    except (OSError, RuntimeError):
        return False


def _validate_target_entry(target: Any, label: str) -> dict[str, Any]:
    """Validate an afl-package/1 target entry and normalize it into Rust serde field order."""
    if not isinstance(target, dict):
        raise ValueError(f"{label}: target entry must be an object")
    kind = target.get("kind")
    if kind == "python":
        opt = {"libc"}
        if not _keys_match_allowed(target, TARGET_PYTHON_REQ_KEYS, TARGET_PYTHON_REQ_KEYS | opt):
            raise ValueError(
                f"{label}: python target keys mismatch "
                f"{_format_key_mismatch(target, TARGET_PYTHON_REQ_KEYS, TARGET_PYTHON_REQ_KEYS | opt)}"
            )
        os_name = target["os"]
        if os_name not in ("linux", "macos", "windows"):
            raise ValueError(f"{label}: invalid python target os {_format_bounded_value(os_name)}")
        if not isinstance(target["arch"], str) or not target["arch"]:
            raise ValueError(f"{label}: invalid python target arch")
        libc = target.get("libc")
        if os_name == "linux" and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: linux python target requires non-empty libc")
        if libc is not None and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: invalid python target libc {_format_bounded_value(libc)}")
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
        if not _keys_match_allowed(target, TARGET_RUST_REQ_KEYS, TARGET_RUST_REQ_KEYS | opt):
            raise ValueError(
                f"{label}: rust target keys mismatch "
                f"{_format_key_mismatch(target, TARGET_RUST_REQ_KEYS, TARGET_RUST_REQ_KEYS | opt)}"
            )
        os_name = target["os"]
        if os_name not in ("linux", "macos", "windows"):
            raise ValueError(f"{label}: invalid rust target os {_format_bounded_value(os_name)}")
        if not isinstance(target["arch"], str) or not target["arch"]:
            raise ValueError(f"{label}: invalid rust target arch")
        libc = target.get("libc")
        if os_name == "linux" and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: linux rust target requires non-empty libc")
        if libc is not None and (not isinstance(libc, str) or not libc):
            raise ValueError(f"{label}: invalid rust target libc {_format_bounded_value(libc)}")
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
        if not _keys_match_exact(target, TARGET_WASM_KEYS):
            raise ValueError(
                f"{label}: wasm target keys mismatch {_format_key_mismatch(target, TARGET_WASM_KEYS)}"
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
    raise ValueError(f"{label}: unknown target kind {_format_bounded_value(kind)}")


def validate_and_hash_lock_closure(
    closure: Any, expected_source_digest: str, label: str
) -> str:
    """Validate `afl-lock/1` closure structure and recompute canonical Rust closure_digest.

    Matches `crates/afl-ir/src/package.rs::Lock::new`:
    `sha256("afl-lock/1\\n" + serde_json::to_string(&closure))`.
    """
    if not isinstance(closure, dict):
        raise ValueError(f"{label}: closure must be an object")
    if not _keys_match_exact(closure, LOCK_CLOSURE_KEYS):
        raise ValueError(
            f"{label}: closure keys mismatch {_format_key_mismatch(closure, LOCK_CLOSURE_KEYS)}"
        )
    source_digest = closure["source_digest"]
    if not _is_sha256_digest(source_digest):
        raise ValueError(
            f"{label}: invalid closure.source_digest {_format_bounded_value(source_digest)}"
        )
    if source_digest != expected_source_digest:
        raise ValueError(
            f"{label}: closure.source_digest {_format_bounded_value(source_digest)} != "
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
                f"{label}: closure.imports[{_format_bounded_value(imp_key, max_chars=MAX_DIAG_KEY_CHARS)}] "
                f"invalid selector {_format_bounded_value(imp_val)}"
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
        if not _keys_match_exact(pkg, LOCK_PACKAGE_KEYS):
            raise ValueError(
                f"{pkg_ctx} keys mismatch {_format_key_mismatch(pkg, LOCK_PACKAGE_KEYS)}"
            )
        selector = pkg["selector"]
        if not isinstance(selector, str) or not PACKAGE_SELECTOR_RE.fullmatch(selector):
            raise ValueError(f"{pkg_ctx}.selector invalid: {_format_bounded_value(selector)}")
        if selector in seen_selectors:
            raise ValueError(f"{pkg_ctx}.selector duplicate: {_format_bounded_value(selector)}")
        seen_selectors.add(selector)

        pkg_path = pkg["path"]
        if pkg_path is not None and (not isinstance(pkg_path, str) or not pkg_path):
            raise ValueError(f"{pkg_ctx}.path must be null or non-empty string")
        pkg_src_digest = pkg["source_digest"]
        if not _is_sha256_digest(pkg_src_digest):
            raise ValueError(
                f"{pkg_ctx}.source_digest invalid: {_format_bounded_value(pkg_src_digest)}"
            )

        deps = pkg["dependencies"]
        if not isinstance(deps, list):
            raise ValueError(f"{pkg_ctx}.dependencies must be an array")
        seen_deps: set[str] = set()
        for dep in deps:
            if not isinstance(dep, str) or not PACKAGE_SELECTOR_RE.fullmatch(dep):
                raise ValueError(
                    f"{pkg_ctx}.dependencies invalid selector: {_format_bounded_value(dep)}"
                )
            if dep in seen_deps:
                raise ValueError(
                    f"{pkg_ctx}.dependencies duplicate selector: {_format_bounded_value(dep)}"
                )
            seen_deps.add(dep)
        sorted_deps = sorted(seen_deps)
        if deps != sorted_deps:
            raise ValueError(f"{pkg_ctx}.dependencies must be canonically sorted")

        artifacts = pkg["artifacts"]
        if not isinstance(artifacts, list):
            raise ValueError(f"{pkg_ctx}.artifacts must be an array")
        ordered_artifacts: list[dict[str, str]] = []
        for aidx, art in enumerate(artifacts):
            if not isinstance(art, dict) or not _keys_match_exact(art, LOCK_ARTIFACT_KEYS):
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
        encoded = _dumps_serde_json(canonical_closure)
        return sha256_bytes(f"{EXPECTED_LOCK_SCHEMA}\n{encoded}".encode("utf-8"))
    except UnicodeEncodeError as exc:
        raise ValueError(
            f"{label}: closure contains non-UTF-8-encodable surrogate code point"
        ) from exc
    except RecursionError as exc:
        raise ValueError(f"{label}: closure nesting depth exceeds serialization limit") from exc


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
        raise ValueError(f"{label}: invalid ed25519 pubkey {_format_bounded_value(encoded)}")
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


def _canonical_json_bytes(value: Any, *, max_depth: int = MAX_JSON_DEPTH) -> bytes:
    """Iteratively serialize RFC 8785 / af_contracts::canonical_json::canonicalize for trust Body preimage.

    Uses explicit iterator frames (zero Python recursion) and enforces max_depth before entering
    every array or object, including empty containers `{}` / `[]`.
    """
    out: list[bytes] = []

    def _emit_or_push(v: Any, frames: list[list[Any]]) -> None:
        if v is None:
            out.append(b"null")
        elif type(v) is bool:
            out.append(b"true" if v else b"false")
        elif _is_strict_int(v):
            if abs(v) > JCS_MAX_SAFE_INT:
                raise ValueError(
                    f"canonical JSON integer exceeds interoperable range: {_format_bounded_value(v)}"
                )
            out.append(str(v).encode("ascii"))
        elif isinstance(v, str):
            if SURROGATE_RE.search(v):
                raise ValueError("canonical JSON string contains unpaired UTF-16 surrogate")
            out.append(encode_basestring(v).encode("utf-8"))
        elif isinstance(v, list):
            if len(frames) + 1 > max_depth:
                raise ValueError(
                    f"canonical JSON nesting depth exceeds maximum ({max_depth})"
                )
            out.append(b"[")
            frames.append(["list", iter(v), True])
        elif isinstance(v, dict):
            if len(frames) + 1 > max_depth:
                raise ValueError(
                    f"canonical JSON nesting depth exceeds maximum ({max_depth})"
                )
            for k in v:
                if not isinstance(k, str) or SURROGATE_RE.search(k):
                    raise ValueError(
                        "canonical JSON key contains invalid or surrogate character"
                    )
            items = sorted(v.items(), key=lambda kv: kv[0].encode("utf-16-be"))
            out.append(b"{")
            frames.append(["dict", iter(items), True])
        else:
            raise ValueError(f"unsupported canonical JSON value type: {type(v).__name__}")

    frames: list[list[Any]] = []
    _emit_or_push(value, frames)
    while frames:
        frame = frames[-1]
        kind, it, first = frame
        if kind == "list":
            try:
                child = next(it)
            except StopIteration:
                out.append(b"]")
                frames.pop()
                continue
            if not first:
                out.append(b",")
            else:
                frame[2] = False
            _emit_or_push(child, frames)
        else:
            try:
                k, child = next(it)
            except StopIteration:
                out.append(b"}")
                frames.pop()
                continue
            if not first:
                out.append(b",")
            else:
                frame[2] = False
            out.append(encode_basestring(k).encode("utf-8"))
            out.append(b":")
            _emit_or_push(child, frames)
    return b"".join(out)


def _validate_glob_pattern(pattern: Any, label: str) -> str:
    """Validate a protected-path glob faithfully mirroring `globset 0.4.18`
    (`GlobBuilder::new(pat).literal_separator(true).backslash_escape(false).build()`).
    """
    if not isinstance(pattern, str) or SURROGATE_RE.search(pattern):
        raise ValueError(
            f"{label}: invalid protected path pattern {_format_bounded_value(pattern)}"
        )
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
                                f"in glob pattern {_format_bounded_value(pattern)}"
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
                                f"in glob pattern {_format_bounded_value(pattern)}"
                            )
                        ranges[-1][1] = c
                    else:
                        ranges.append([c, c])
                    in_range = False
                first = False
            if not closed:
                raise ValueError(
                    f"{label}: unclosed character class in glob pattern "
                    f"{_format_bounded_value(pattern)}"
                )
        elif ch == "{":
            brace_depth += 1
        elif ch == "}":
            if brace_depth == 0:
                raise ValueError(
                    f"{label}: unmatched '}}' in glob pattern {_format_bounded_value(pattern)}"
                )
            brace_depth -= 1
    if brace_depth != 0:
        raise ValueError(
            f"{label}: unclosed brace alternation in glob pattern {_format_bounded_value(pattern)}"
        )
    return pattern


def _validate_key_quorum(quorum: Any, label: str) -> dict[str, Any]:
    if not isinstance(quorum, dict):
        raise ValueError(f"{label}: expected quorum table")
    if not _keys_match_exact(quorum, KEY_QUORUM_KEYS):
        raise ValueError(
            f"{label}: quorum keys mismatch {_format_key_mismatch(quorum, KEY_QUORUM_KEYS)}"
        )
    threshold = quorum["threshold"]
    if not _is_strict_int(threshold) or threshold < 1:
        raise ValueError(
            f"{label}: threshold must be positive integer, got {_format_bounded_value(threshold)}"
        )
    key_map = quorum["keys"]
    if not isinstance(key_map, dict) or not key_map:
        raise ValueError(f"{label}: keys must be a non-empty table")
    distinct_raw: set[bytes] = set()
    for signer, pubkey in key_map.items():
        if not isinstance(signer, str) or not signer:
            raise ValueError(f"{label}: signer key must be non-empty string")
        signer_disp = _format_bounded_value(signer, max_chars=MAX_DIAG_KEY_CHARS)
        raw, _ = _ed_decode_pubkey(pubkey, f"{label}.keys[{signer_disp}]")
        if raw in distinct_raw:
            raise ValueError(f"{label}: duplicate public key in quorum for {signer_disp}")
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
        if not isinstance(proof, dict) or not _keys_match_exact(proof, TRUST_PROOF_KEYS):
            raise ValueError(f"{label}[{idx}]: proof must have signer and signature")
        signer = proof["signer"]
        sig = proof["signature"]
        signer_disp = _format_bounded_value(signer, max_chars=MAX_DIAG_KEY_CHARS)
        if not isinstance(signer, str) or signer not in quorum["keys"]:
            raise ValueError(f"{label}[{idx}]: signer {signer_disp} not in anchor quorum keys")
        if signer in valid_signers:
            raise ValueError(f"{label}[{idx}]: duplicate signature for signer {signer_disp}")
        if not isinstance(sig, str) or not ED25519_SIG_RE.fullmatch(sig):
            raise ValueError(f"{label}[{idx}]: invalid ed25519 signature format")
        if not _ed_verify_strict(quorum["keys"][signer], sig, message):
            raise ValueError(
                f"{label}[{idx}]: ed25519 signature verification failed for signer {signer_disp}"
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
        _raise_if_rust_int_range_violations(parsed, "trust-dev-init")
        if not _keys_match_exact(parsed, TRUST_INIT_OUT_KEYS):
            raise ValueError(
                f"trust-dev-init: keys mismatch {_format_key_mismatch(parsed, TRUST_INIT_OUT_KEYS)}"
            )
        trust_out = parsed["trust"]
        if not isinstance(trust_out, str) or not trust_out:
            raise ValueError("trust-dev-init: trust path must be a non-empty string")
        if not _paths_match(trust_out, trust_file):
            raise ValueError(
                f"trust-dev-init: trust path {_format_bounded_value(trust_out)} "
                f"does not match expected {str(trust_file)!r}"
            )
        trust_bytes = _read_regular_bytes(trust_file)
        if not trust_bytes:
            raise ValueError("trust-dev-init: generated trust file is empty")
        try:
            doc = tomllib.loads(trust_bytes.decode("utf-8"))
        except (UnicodeDecodeError, tomllib.TOMLDecodeError, RecursionError) as exc:
            raise ValueError(
                f"trust-dev-init: invalid TOML in trust file: {_bound_error_text(str(exc), max_chars=250)}"
            ) from exc

        if not _keys_match_exact(doc, DEV_TRUST_TOP_KEYS):
            raise ValueError(
                f"trust-dev-init: DevTrust keys mismatch "
                f"{_format_key_mismatch(doc, DEV_TRUST_TOP_KEYS)}"
            )
        if doc["schema"] != EXPECTED_UNSAFE_LOCAL_TRUST_SCHEMA:
            raise ValueError(
                f"trust-dev-init: expected trust file schema {EXPECTED_UNSAFE_LOCAL_TRUST_SCHEMA!r}, "
                f"got {_format_bounded_value(doc['schema'])}"
            )

        anchor = doc["anchor"]
        if not isinstance(anchor, dict):
            raise ValueError("trust-dev-init: trust file missing anchor table")
        if not _keys_match_exact(anchor, TRUST_ANCHOR_KEYS):
            raise ValueError(
                f"trust-dev-init: anchor keys mismatch "
                f"{_format_key_mismatch(anchor, TRUST_ANCHOR_KEYS)}"
            )
        min_serial = anchor["minimum_serial"]
        if not _is_strict_int(min_serial) or min_serial < 1 or min_serial > JCS_MAX_SAFE_INT:
            raise ValueError(
                f"trust-dev-init: anchor.minimum_serial must be >= 1, got {_format_bounded_value(min_serial)}"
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
        except (tomllib.TOMLDecodeError, RecursionError) as exc:
            raise ValueError(
                f"trust-dev-init: invalid embedded trust TOML: {_bound_error_text(str(exc), max_chars=250)}"
            ) from exc

        if not _keys_match_allowed(
            inner, TRUST_BODY_REQ_KEYS, TRUST_BODY_REQ_KEYS | TRUST_BODY_OPT_KEYS
        ):
            raise ValueError(
                f"trust-dev-init: embedded afl-trust/1 keys mismatch "
                f"{_format_key_mismatch(inner, TRUST_BODY_REQ_KEYS, TRUST_BODY_REQ_KEYS | TRUST_BODY_OPT_KEYS)}"
            )
        if inner["schema"] != EXPECTED_TRUST_SCHEMA:
            raise ValueError(
                f"trust-dev-init: expected embedded trust schema {EXPECTED_TRUST_SCHEMA!r}, "
                f"got {_format_bounded_value(inner['schema'])}"
            )
        serial = inner["serial"]
        if not _is_strict_int(serial) or serial < 1 or serial < min_serial or serial > JCS_MAX_SAFE_INT:
            raise ValueError(
                f"trust-dev-init: embedded serial {_format_bounded_value(serial)} must be >= {min_serial}"
            )
        expires_at = inner["expires_at"]
        expiry_ms = _parse_chrono_rfc3339(expires_at, "trust-dev-init: embedded expires_at")
        if expiry_ms <= int(time.time() * 1000):
            raise ValueError(
                f"trust-dev-init: embedded trust document expired at {_format_bounded_value(expires_at)}"
            )

        principals = inner["principals"]
        if not isinstance(principals, dict) or not principals:
            raise ValueError("trust-dev-init: embedded principals must be a non-empty table")
        seen_pubkeys: set[bytes] = set()
        normalized_principals: dict[str, dict[str, str]] = {}
        for pname, pentry in principals.items():
            pname_disp = _format_bounded_value(pname, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(pname, str) or not PRINCIPAL_RE.fullmatch(pname):
                raise ValueError(f"trust-dev-init: invalid principal name {pname_disp}")
            if not isinstance(pentry, dict) or not _keys_match_exact(pentry, TRUST_PRINCIPAL_KEYS):
                raise ValueError(f"trust-dev-init: principal {pname_disp} must declare only pubkey")
            pk = pentry["pubkey"]
            pk_raw, _ = _ed_decode_pubkey(pk, f"trust-dev-init: principal {pname_disp}")
            if pk_raw in seen_pubkeys:
                raise ValueError(f"trust-dev-init: duplicate principal pubkey on {pname_disp}")
            seen_pubkeys.add(pk_raw)
            normalized_principals[pname] = {"pubkey": pk}

        owners = inner["owners"]
        if not isinstance(owners, dict) or not owners:
            raise ValueError("trust-dev-init: embedded owners must be a non-empty table")
        normalized_owners: dict[str, list[str]] = {}
        for gname, members in owners.items():
            gname_disp = _format_bounded_value(gname, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(gname, str) or not IDENTIFIER_RE.fullmatch(gname):
                raise ValueError(f"trust-dev-init: invalid owner group {gname_disp}")
            if not isinstance(members, list) or not members:
                raise ValueError(f"trust-dev-init: owner group {gname_disp} must be non-empty list")
            for member in members:
                if not isinstance(member, str) or member not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: owner group {gname_disp} references unknown principal "
                        f"{_format_bounded_value(member, max_chars=MAX_DIAG_KEY_CHARS)}"
                    )
            normalized_owners[gname] = sorted(set(members))

        workflows = inner["workflows"]
        if not isinstance(workflows, dict) or not workflows:
            raise ValueError("trust-dev-init: embedded workflows must be a non-empty table")
        normalized_workflows: dict[str, dict[str, Any]] = {}
        for wname, wpol in workflows.items():
            wname_disp = _format_bounded_value(wname, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(wname, str) or not IDENTIFIER_RE.fullmatch(wname):
                raise ValueError(f"trust-dev-init: invalid workflow identifier {wname_disp}")
            if not isinstance(wpol, dict):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} must be a table")
            if not _keys_match_allowed(
                wpol, TRUST_WORKFLOW_REQ_KEYS, TRUST_WORKFLOW_REQ_KEYS | TRUST_WORKFLOW_OPT_KEYS
            ):
                raise ValueError(
                    f"trust-dev-init: workflow {wname_disp} keys mismatch "
                    f"{_format_key_mismatch(wpol, TRUST_WORKFLOW_REQ_KEYS, TRUST_WORKFLOW_REQ_KEYS | TRUST_WORKFLOW_OPT_KEYS)}"
                )
            if not isinstance(wpol["repositories"], list) or not wpol["repositories"] or not all(
                isinstance(r, str) and bool(r) for r in wpol["repositories"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} repositories must be non-empty string list")
            if not isinstance(wpol["allowed_ops"], list) or not wpol["allowed_ops"] or not all(
                isinstance(op, str) and bool(op) for op in wpol["allowed_ops"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} allowed_ops must be non-empty string list")
            if type(wpol["allow_self_approval"]) is not bool:
                raise ValueError(f"trust-dev-init: workflow {wname_disp} allow_self_approval must be bool")
            if not isinstance(wpol["quorum_group"], str) or wpol["quorum_group"] not in normalized_owners:
                raise ValueError(f"trust-dev-init: workflow {wname_disp} quorum_group must reference owners")
            if (
                not _is_strict_int(wpol["minimum_quorum"])
                or wpol["minimum_quorum"] < 1
                or wpol["minimum_quorum"] > JCS_MAX_SAFE_INT
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} minimum_quorum must be >= 1")
            if not isinstance(wpol["required_groups"], list) or not all(
                isinstance(g, str) and g in normalized_owners for g in wpol["required_groups"]
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} invalid required_groups")
            if not isinstance(wpol["protected_paths"], list):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} protected_paths must be list")
            for pp in wpol["protected_paths"]:
                _validate_glob_pattern(pp, f"trust-dev-init: workflow {wname_disp} protected_paths")
            if "sole_operator" in wpol and (
                not isinstance(wpol["sole_operator"], str)
                or wpol["sole_operator"] not in normalized_principals
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} sole_operator must reference principals")
            if "all_of_groups" in wpol and (
                not isinstance(wpol["all_of_groups"], list)
                or not all(isinstance(g, str) and g in normalized_owners for g in wpol["all_of_groups"])
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} invalid all_of_groups")
            if "protected_group" in wpol and (
                not isinstance(wpol["protected_group"], str)
                or wpol["protected_group"] not in normalized_owners
            ):
                raise ValueError(f"trust-dev-init: workflow {wname_disp} invalid protected_group")
            if wpol["protected_paths"] and "protected_group" not in wpol:
                raise ValueError(f"trust-dev-init: workflow {wname_disp} protected_paths requires protected_group")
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
            pkg_disp = _format_bounded_value(pkg_name, max_chars=MAX_DIAG_KEY_CHARS)
            if not isinstance(pkg_name, str) or not pkg_name or not isinstance(pkg_pol, dict):
                raise ValueError(f"trust-dev-init: invalid package policy entry {pkg_disp}")
            if not _keys_match_allowed(
                pkg_pol, TRUST_PACKAGE_REQ_KEYS, TRUST_PACKAGE_REQ_KEYS | TRUST_PACKAGE_OPT_KEYS
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} keys mismatch "
                    f"{_format_key_mismatch(pkg_pol, TRUST_PACKAGE_REQ_KEYS, TRUST_PACKAGE_REQ_KEYS | TRUST_PACKAGE_OPT_KEYS)}"
                )
            p_ops = pkg_pol["allowed_ops"]
            if not isinstance(p_ops, list) or not all(isinstance(op, str) and bool(op) for op in p_ops):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} allowed_ops must be list of non-empty strings"
                )
            p_effects = pkg_pol["allowed_effect_classes"]
            if not isinstance(p_effects, list) or not all(
                isinstance(ec, str) and ec in EFFECT_CLASS_INDEX for ec in p_effects
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} allowed_effect_classes must be list of "
                    f"valid EffectClass values {list(EFFECT_CLASS_ORDER)}"
                )
            p_paths = pkg_pol.get("protected_paths", [])
            if not isinstance(p_paths, list):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} protected_paths must be list of strings"
                )
            for pp in p_paths:
                _validate_glob_pattern(pp, f"trust-dev-init: package {pkg_disp} protected_paths")
            p_max_trust = pkg_pol.get("max_output_trust")
            if "max_output_trust" in pkg_pol and (
                not isinstance(p_max_trust, str) or p_max_trust not in TRUST_LEVEL_VALUES
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} max_output_trust must be one of "
                    f"{sorted(TRUST_LEVEL_VALUES)}, got {_format_bounded_value(p_max_trust)}"
                )
            p_attest = pkg_pol.get("allowed_attestations", [])
            if not isinstance(p_attest, list) or not all(
                isinstance(att, str) and bool(att) for att in p_attest
            ):
                raise ValueError(
                    f"trust-dev-init: package {pkg_disp} allowed_attestations must be list of non-empty strings"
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
                alias_disp = _format_bounded_value(alias, max_chars=MAX_DIAG_KEY_CHARS)
                if not isinstance(alias, str) or not alias:
                    raise ValueError(
                        f"trust-dev-init: embedded identity_directory key must be non-empty string, got {alias_disp}"
                    )
                if not isinstance(princ, str) or princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded identity_directory[{alias_disp}] must reference a declared principal, "
                        f"got {_format_bounded_value(princ)}"
                    )
                normalized_identity_dir[alias] = princ

        normalized_payee_dir: dict[str, str] = {}
        if "payee_directory" in inner:
            payee_dir = inner["payee_directory"]
            if not isinstance(payee_dir, dict):
                raise ValueError("trust-dev-init: embedded payee_directory must be a table")
            for payee, princ in payee_dir.items():
                payee_disp = _format_bounded_value(payee, max_chars=MAX_DIAG_KEY_CHARS)
                if not isinstance(payee, str) or not payee:
                    raise ValueError(
                        f"trust-dev-init: embedded payee_directory key must be non-empty string, got {payee_disp}"
                    )
                if not isinstance(princ, str) or princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded payee_directory[{payee_disp}] must reference a declared principal, "
                        f"got {_format_bounded_value(princ)}"
                    )
                normalized_payee_dir[payee] = princ

        normalized_delegates: dict[str, list[str]] = {}
        if "requester_delegates" in inner:
            req_del = inner["requester_delegates"]
            if not isinstance(req_del, dict):
                raise ValueError("trust-dev-init: embedded requester_delegates must be a table")
            for req_princ, delegates in req_del.items():
                req_disp = _format_bounded_value(req_princ, max_chars=MAX_DIAG_KEY_CHARS)
                if not isinstance(req_princ, str) or req_princ not in normalized_principals:
                    raise ValueError(
                        f"trust-dev-init: embedded requester_delegates key {req_disp} must reference a declared principal"
                    )
                if not isinstance(delegates, list) or not delegates:
                    raise ValueError(
                        f"trust-dev-init: embedded requester_delegates[{req_disp}] must be non-empty list of principals"
                    )
                for dprinc in delegates:
                    if not isinstance(dprinc, str) or dprinc not in normalized_principals:
                        raise ValueError(
                            f"trust-dev-init: embedded requester_delegates[{req_disp}] references unknown principal "
                            f"{_format_bounded_value(dprinc, max_chars=MAX_DIAG_KEY_CHARS)}"
                        )
                normalized_delegates[req_princ] = sorted(set(delegates))

        normalized_grants: dict[str, dict[str, dict[str, Any]]] = {}
        if "grants" in inner:
            grants_map = inner["grants"]
            if not isinstance(grants_map, dict):
                raise ValueError("trust-dev-init: embedded grants must be a table")
            for gw_name, wf_grants in grants_map.items():
                gw_disp = _format_bounded_value(gw_name, max_chars=MAX_DIAG_KEY_CHARS)
                if not isinstance(gw_name, str) or not gw_name or not isinstance(wf_grants, dict):
                    raise ValueError(
                        f"trust-dev-init: embedded grants[{gw_disp}] must be a table of grants"
                    )
                norm_wf_grants: dict[str, dict[str, Any]] = {}
                for g_name, g_entry in wf_grants.items():
                    g_disp = _format_bounded_value(g_name, max_chars=MAX_DIAG_KEY_CHARS)
                    if not isinstance(g_name, str) or not g_name or not isinstance(g_entry, dict):
                        raise ValueError(
                            f"trust-dev-init: embedded grants[{gw_disp}][{g_disp}] must be a table"
                        )
                    if not _keys_match_allowed(
                        g_entry, TRUST_GRANT_REQ_KEYS, TRUST_GRANT_REQ_KEYS | TRUST_GRANT_OPT_KEYS
                    ):
                        raise ValueError(
                            f"trust-dev-init: grant {gw_disp}.{g_disp} keys mismatch "
                            f"{_format_key_mismatch(g_entry, TRUST_GRANT_REQ_KEYS, TRUST_GRANT_REQ_KEYS | TRUST_GRANT_OPT_KEYS)}"
                        )
                    if not isinstance(g_entry["authority_group"], str) or not g_entry["authority_group"]:
                        raise ValueError(
                            f"trust-dev-init: grant {gw_disp}.{g_disp} authority_group must be non-empty string"
                        )
                    if not isinstance(g_entry["allowed_ops"], list) or not all(
                        isinstance(op, str) and bool(op) for op in g_entry["allowed_ops"]
                    ):
                        raise ValueError(
                            f"trust-dev-init: grant {gw_disp}.{g_disp} allowed_ops must be list of non-empty strings"
                        )
                    max_sends = g_entry["max_sends"]
                    if not _is_strict_int(max_sends) or max_sends < 0 or max_sends > JCS_MAX_SAFE_INT:
                        raise ValueError(
                            f"trust-dev-init: grant {gw_disp}.{g_disp} max_sends must be non-negative integer, "
                            f"got {_format_bounded_value(max_sends)}"
                        )
                    scope_keys = g_entry.get("scope_keys", [])
                    if not isinstance(scope_keys, list) or not all(
                        isinstance(sk, str) and bool(sk) for sk in scope_keys
                    ):
                        raise ValueError(
                            f"trust-dev-init: grant {gw_disp}.{g_disp} scope_keys must be list of non-empty strings"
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
        return False, _bound_error_text(str(exc)), None, None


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
        _raise_if_rust_int_range_violations(parsed, "pkg lock")
        if not _keys_match_exact(parsed, PKG_LOCK_OUT_KEYS):
            raise ValueError(
                f"pkg lock: keys mismatch {_format_key_mismatch(parsed, PKG_LOCK_OUT_KEYS)}"
            )
        lock_out = parsed["lock"]
        closure_digest = parsed["closure_digest"]
        if not isinstance(lock_out, str) or not lock_out:
            raise ValueError("pkg lock: lock path must be a non-empty string")
        expected_lock_path = work_dir / "afl.lock"
        if not _paths_match(lock_out, expected_lock_path, base_dir=work_dir):
            raise ValueError(
                f"pkg lock: lock path {_format_bounded_value(lock_out)} "
                f"does not resolve to {str(expected_lock_path)!r}"
            )
        if not _is_sha256_digest(closure_digest):
            raise ValueError(
                f"pkg lock: invalid closure_digest {_format_bounded_value(closure_digest)}"
            )

        lock_bytes = _read_regular_bytes(expected_lock_path)
        lock_doc = parse_json_strict(lock_bytes.decode("utf-8"), "afl.lock")
        if not isinstance(lock_doc, dict):
            raise ValueError("pkg lock: afl.lock must be a JSON object")
        _raise_if_rust_int_range_violations(lock_doc, "pkg lock: afl.lock")
        if not _keys_match_exact(lock_doc, LOCK_TOP_KEYS):
            raise ValueError(
                f"pkg lock: afl.lock keys mismatch {_format_key_mismatch(lock_doc, LOCK_TOP_KEYS)}"
            )
        if lock_doc["schema"] != EXPECTED_LOCK_SCHEMA:
            raise ValueError(
                f"pkg lock: expected afl.lock schema {EXPECTED_LOCK_SCHEMA!r}, "
                f"got {_format_bounded_value(lock_doc['schema'])}"
            )
        recomputed_digest = validate_and_hash_lock_closure(
            lock_doc["closure"], expected_source_digest, "pkg lock: afl.lock"
        )
        if lock_doc["closure_digest"] != recomputed_digest:
            raise ValueError(
                f"pkg lock: afl.lock closure_digest "
                f"{_format_bounded_value(lock_doc['closure_digest'])} != "
                f"recomputed closure digest {recomputed_digest!r}"
            )
        if closure_digest != recomputed_digest:
            raise ValueError(
                f"pkg lock: stdout closure_digest {_format_bounded_value(closure_digest)} != "
                f"recomputed closure digest {recomputed_digest!r}"
            )
        return True, None, recomputed_digest
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        return False, _bound_error_text(str(exc)), None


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
        _raise_if_rust_int_range_violations(parsed, "pin")
        if not _keys_match_exact(parsed, PIN_OUT_KEYS):
            raise ValueError(
                f"pin: unexpected top-level keys {_format_bounded_keys(parsed)}; expected exact "
                f"{sorted(PIN_OUT_KEYS)} (publication_pin is invalid for unsafe-local probe)"
            )
        pin_digest = parsed["pin_digest"]
        if not _is_sha256_digest(pin_digest):
            raise ValueError(f"pin: invalid pin_digest {_format_bounded_value(pin_digest)}")

        pin_obj = parsed["pin"]
        if not isinstance(pin_obj, dict):
            raise ValueError("pin: pin field must be a JSON object")
        if not _keys_match_exact(pin_obj, PIN_OBJECT_KEYS):
            raise ValueError(
                f"pin: afl/pin@1 keys mismatch {_format_key_mismatch(pin_obj, PIN_OBJECT_KEYS)}"
            )
        if pin_obj["schema"] != EXPECTED_PIN_SCHEMA:
            raise ValueError(
                f"pin: expected pin.schema {EXPECTED_PIN_SCHEMA!r}, "
                f"got {_format_bounded_value(pin_obj['schema'])}"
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
                    f"pin: pin.{field_name} {_format_bounded_value(val)} "
                    f"does not match expected {str(expected_path)!r}"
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
                    f"pin: pin.{digest_field} {_format_bounded_value(val)} "
                    f"!= expected {expected_val!r}"
                )

        if not _is_sha256_digest(pin_obj["ir_digest"]):
            raise ValueError(
                f"pin: invalid pin.ir_digest {_format_bounded_value(pin_obj['ir_digest'])}"
            )

        pin_hex = pin_digest.removeprefix("sha256:")
        persisted_path = state_dir / "afl" / f"pin-{pin_hex}"
        persisted_bytes = _read_regular_bytes(persisted_path)
        actual_persisted_digest = sha256_bytes(persisted_bytes)
        if actual_persisted_digest != pin_digest:
            raise ValueError(
                f"pin: persisted state digest {actual_persisted_digest} != pin_digest {pin_digest}"
            )
        persisted_doc = parse_json_strict(persisted_bytes.decode("utf-8"), "persisted pin")
        _raise_if_rust_int_range_violations(persisted_doc, "persisted pin")
        if not _strict_json_equal(persisted_doc, pin_obj):
            raise ValueError("pin: persisted pin object does not match emitted pin")
        return True, None, pin_digest
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        return False, _bound_error_text(str(exc)), None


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
    try:
        tmp_ctx = tempfile.TemporaryDirectory(prefix="af-golden-probe-")
    except OSError as exc:
        err_msg = _bound_error_text(f"probe tempdir setup failed: {exc}", max_chars=300)
        report["errors"].append(err_msg)
        report["trust_dev_init"] = {
            "exit_code": None,
            "ok": False,
            "trust_document_digest": None,
            "trust_digest": None,
            "error": err_msg,
        }
        if redact:
            report = redact_value(report)
            report["host"] = "<redacted>"
        return report
    with tmp_ctx as tmp:
        tmp_path = Path(tmp)
        work_dir = tmp_path / "suite"
        try:
            _copy_writable_tree(suite_dir, work_dir)
            env_digest = sha256_bytes(_read_regular_bytes(work_dir / "afl.env.toml"))
            scenario_digests: list[tuple[GoldenScenario, str, str]] = []
            for sc in SCENARIOS[:2]:
                source_digest = sha256_bytes(_read_regular_bytes(work_dir / sc.afl))
                policy_digest = sha256_bytes(_read_regular_bytes(work_dir / sc.policy))
                scenario_digests.append((sc, source_digest, policy_digest))
        except (OSError, ValueError) as exc:
            err_msg = _bound_error_text(f"suite setup failed: {exc}", max_chars=300)
            report["errors"].append(err_msg)
            report["trust_dev_init"] = {
                "exit_code": None,
                "ok": False,
                "trust_document_digest": None,
                "trust_digest": None,
                "error": err_msg,
            }
            if redact:
                report = redact_value(report)
                report["host"] = "<redacted>"
            return report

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
        for sc, source_digest, policy_digest in scenario_digests:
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


class _CliError(Exception):
    def __init__(self, message: str, exit_code: int = 2) -> None:
        super().__init__(message)
        self.message = message
        self.exit_code = exit_code


class _JsonArgumentParser(argparse.ArgumentParser):
    """ArgumentParser that routes parse/validation errors through JSON reporting."""

    def error(self, message: str) -> None:  # type: ignore[override]
        raise _CliError(message, exit_code=2)


_KNOWN_CLI_OPTIONS = frozenset(
    {
        "-h",
        "--help",
        "--af-bin",
        "--suite-dir",
        "--mode",
        "--seeds",
        "--compile-schema",
        "--redact",
        "--out",
    }
)


def _is_option_token(tok: str) -> bool:
    if tok in _KNOWN_CLI_OPTIONS or tok == "--":
        return True
    for opt in _KNOWN_CLI_OPTIONS:
        if opt.startswith("--") and tok.startswith(opt + "="):
            return True
    return False


def _extract_cli_hints(raw_argv: list[str]) -> tuple[str | None, bool, str]:
    """Best-effort extraction of --out, --redact, and --mode from raw argv before parsing.

    Never consumes a subsequent option token (e.g. `--mode --out report.json` or
    `--af-bin --out report.json`) as the value of a preceding option.
    """
    out_hint: str | None = None
    redact_hint = False
    mode_hint = "offline"
    i = 0
    while i < len(raw_argv):
        tok = raw_argv[i]
        if tok == "--":
            break
        if tok == "--redact":
            redact_hint = True
        elif tok == "--out":
            if i + 1 < len(raw_argv):
                cand = raw_argv[i + 1]
                if cand and not _is_option_token(cand):
                    out_hint = cand
                    i += 1
        elif tok.startswith("--out="):
            cand = tok[len("--out=") :]
            if cand:
                out_hint = cand
        elif tok == "--mode":
            if i + 1 < len(raw_argv):
                cand = raw_argv[i + 1]
                if cand in ("offline", "live-admission-probe"):
                    mode_hint = cand
                    i += 1
        elif tok.startswith("--mode="):
            cand = tok[len("--mode=") :]
            if cand in ("offline", "live-admission-probe"):
                mode_hint = cand
        elif tok in ("--af-bin", "--suite-dir", "--seeds", "--compile-schema"):
            if i + 1 < len(raw_argv) and not _is_option_token(raw_argv[i + 1]):
                i += 1
        i += 1
    return out_hint, redact_hint, mode_hint


def resolve_af_bin(explicit: str | None, redact: bool = False) -> str:
    """Resolve the af binary under test portably without machine-specific paths."""
    if explicit:
        shown = _redact_text(explicit) if redact else explicit
        try:
            candidate = Path(explicit).expanduser()
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return str(candidate.resolve())
        except (OSError, RuntimeError) as exc:
            err_detail = _redact_text(str(exc)) if redact else str(exc)
            raise _CliError(
                f"--af-bin path invalid ({shown}): {err_detail}", exit_code=1
            ) from exc
        found = shutil.which(explicit)
        if found:
            try:
                return str(Path(found).resolve())
            except (OSError, RuntimeError) as exc:
                err_detail = _redact_text(str(exc)) if redact else str(exc)
                raise _CliError(
                    f"--af-bin resolution failed ({shown}): {err_detail}", exit_code=1
                ) from exc
        raise _CliError(f"--af-bin not found or not executable: {shown}", exit_code=1)

    repo_root = Path(__file__).resolve().parent.parent
    for rel in ("target/debug/af", "target/release/af"):
        candidate = repo_root / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate.resolve())
    found = shutil.which("af")
    if found:
        return str(Path(found).resolve())
    raise _CliError(
        "no af binary found (checked target/debug/af, target/release/af, and PATH); "
        "build af or pass --af-bin <path>",
        exit_code=1,
    )


def _emit_report_and_stderr(
    result: dict[str, Any],
    *,
    out_path_str: str | None,
    redact: bool,
    failure_exit_code: int = 1,
) -> int:
    """Emit pure-ASCII RFC 8259 JSON to --out (when writable), stdout, and (on failure) stderr."""
    if out_path_str:
        safe_pre = _sanitize_report_value(result)
        encoded_pre = _dumps_ascii_json(safe_pre, indent=2)
        try:
            out_path = Path(out_path_str)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(encoded_pre + "\n", encoding="utf-8")
        except (OSError, RuntimeError) as exc:
            write_err = _bound_error_text(f"failed to write --out report: {exc}", max_chars=300)
            if redact:
                write_err = _redact_text(write_err)
            result["passed"] = False
            errs = result.get("errors")
            if isinstance(errs, list):
                errs.append(write_err)
            else:
                result["errors"] = [write_err]

    safe_result = _sanitize_report_value(result)
    encoded = _dumps_ascii_json(safe_result, indent=2)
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
        bounded_reasons = [
            (
                str(r)
                if len(str(r)) <= 500
                else str(r)[:480] + f"... (len={len(str(r))})"
            )
            for r in failure_reasons[:6]
        ] or ["golden suite validation failed"]
        if redact:
            bounded_reasons = [_redact_text(r) for r in bounded_reasons]
        stderr_payload = _sanitize_report_value(
            {
                "error": "golden e2e harness failed",
                "errors": bounded_reasons,
            }
        )
        _write_stderr_line(_dumps_ascii_json(stderr_payload))
        return failure_exit_code
    return 0


def _default_suite_dir() -> Path:
    return Path(__file__).resolve().parent.parent / "examples" / "golden-e2e"


def main(argv: list[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    out_hint, redact_hint, mode_hint = _extract_cli_hints(raw_argv)

    parser = _JsonArgumentParser(
        description="AFL Golden E2E Test Harness", allow_abbrev=False
    )
    parser.add_argument(
        "--af-bin",
        default=None,
        help="Path to the af binary under test (defaults to target/debug/af, target/release/af, or af on PATH)",
    )
    parser.add_argument(
        "--suite-dir",
        default=None,
        help="Directory containing golden .afl and .afl.sim.json files (defaults to examples/golden-e2e)",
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

    try:
        args = parser.parse_args(raw_argv)
        out_hint = args.out or out_hint
        redact_hint = bool(args.redact)
        mode_hint = args.mode

        if args.seeds < 1:
            parser.error("--seeds must be >= 1")
        if args.seeds > U64_MAX:
            parser.error(f"--seeds must be <= {U64_MAX}")
        if args.compile_schema != EXPECTED_COMPILATION_SCHEMA:
            parser.error(
                f"--compile-schema must be {EXPECTED_COMPILATION_SCHEMA!r}; "
                f"retired or non-current schemas ({_format_bounded_value(args.compile_schema)}) are refused"
            )

        af_bin = resolve_af_bin(args.af_bin, redact=args.redact)
        raw_suite_dir = _default_suite_dir() if args.suite_dir is None else Path(args.suite_dir)
        suite_dir = raw_suite_dir.expanduser().resolve()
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
    except _CliError as exc:
        err_text = (
            exc.message
            if len(exc.message) <= 400
            else exc.message[:380] + f"... (len={len(exc.message)})"
        )
        cli_result: dict[str, Any] = {
            "mode": mode_hint,
            "passed": False,
            "host": "<redacted>" if redact_hint else platform.node(),
            "os": platform.platform(),
            "af_bin": None,
            "af_version": "",
            "af_version_ok": False,
            "errors": [err_text],
        }
        if redact_hint:
            cli_result = redact_value(cli_result)
            cli_result["host"] = "<redacted>"
        return _emit_report_and_stderr(
            cli_result,
            out_path_str=out_hint,
            redact=redact_hint,
            failure_exit_code=exc.exit_code,
        )
    except Exception as exc:
        raw_err = f"{type(exc).__name__}: {exc}"
        err_text = (
            raw_err if len(raw_err) <= 400 else raw_err[:380] + f"... (len={len(raw_err)})"
        )
        err_result: dict[str, Any] = {
            "mode": mode_hint,
            "passed": False,
            "host": "<redacted>" if redact_hint else platform.node(),
            "os": platform.platform(),
            "af_bin": None,
            "af_version": "",
            "af_version_ok": False,
            "errors": [err_text],
        }
        if redact_hint:
            err_result = redact_value(err_result)
            err_result["host"] = "<redacted>"
        return _emit_report_and_stderr(
            err_result,
            out_path_str=out_hint,
            redact=redact_hint,
            failure_exit_code=1,
        )

    return _emit_report_and_stderr(
        result,
        out_path_str=out_hint,
        redact=redact_hint,
        failure_exit_code=1,
    )


if __name__ == "__main__":
    sys.exit(main())
