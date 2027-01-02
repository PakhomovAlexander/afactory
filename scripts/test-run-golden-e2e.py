#!/usr/bin/env python3
"""Focused unit tests for `scripts/run-golden-e2e.py` (GA 02).

Exercises dynamic fixture derivation from `examples/golden-e2e/`, full positive
validation across all 5 suites at seeds 1..100, and fail-closed negative controls
(empty output, `/usr/bin/true`, malformed JSON, retired schemas, wrong mock mode,
nonzero exit codes, suite errors, wrong file/digest identity, missing/duplicate
pairs, wrong outcomes, unexpected writes on denial/escalation/read-only cases,
and seed-8 reconciliation invariants).
"""

from __future__ import annotations

import base64
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import math
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest
from unittest import mock
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "run-golden-e2e.py"
GOLDEN_DIR = ROOT / "examples" / "golden-e2e"

SPEC = importlib.util.spec_from_file_location("run_golden_e2e", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
HARNESS = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = HARNESS
SPEC.loader.exec_module(HARNESS)


def _copy_writable_tree(src: Path, dst: Path) -> None:
    """Copy a fixture directory into a temp tree and ensure dirs/files are writable.

    Inside read-only check sandboxes (e.g., `af` task checks), source fixtures
    have `0o555`/`0o444` modes that `shutil.copytree` preserves via `copystat`.
    """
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


_UNSET_TC = object()


def _make_valid_identity_ir(
    afl_name: str, *, tool_contract: Any = _UNSET_TC
) -> tuple[dict[str, Any], str]:
    workflow_id = "golden_" + afl_name.removesuffix(".afl").replace("-", "_")
    if tool_contract is _UNSET_TC:
        fixture_path = GOLDEN_DIR / afl_name
        if fixture_path.is_file():
            tool_contract = HARNESS._extract_source_tool_contract(
                fixture_path.read_text(encoding="utf-8")
            )
        else:
            tool_contract = None
    ir: dict[str, Any] = {
        "schema": "afl/ir@7",
        "afl_version": 1,
    }
    if tool_contract is not None:
        ir["tool_contract"] = tool_contract
    ir.update(
        {
            "workflow_id": workflow_id,
            "ir_digest": "",
            "inputs": [],
            "outputs": [],
            "opcodes": [
                {
                    "path": "outputs",
                    "op": "outputs",
                    "operands": [],
                }
            ],
            "edges": [],
            "opt_mode": "none",
        }
    )
    encoded = json.dumps(ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    digest = HARNESS.sha256_bytes(encoded)
    ir["ir_digest"] = digest
    return ir, digest


def _fake_ir_digest(name: str) -> str:
    _, digest = _make_valid_identity_ir(name)
    return digest


FAKE_BUILTIN_SELECTORS: tuple[str, ...] = (
    "@af/git@1",
    "@af/review@1",
    "@std/agent@1",
    "@std/control@1",
    "@std/exec@1",
    "@std/memory@1",
    "@std/notify@1",
)
TEST_ED25519_SEED = hashlib.sha256(b"ga-02-deterministic-test-seed-v1").digest()


def _ed25519_encode_point(point: tuple[int, int, int, int]) -> bytes:
    x, y, z, _ = point
    zi = pow(z, HARNESS._ED_P - 2, HARNESS._ED_P)
    ax = (x * zi) % HARNESS._ED_P
    ay = (y * zi) % HARNESS._ED_P
    return (ay | ((ax & 1) << 255)).to_bytes(32, "little")


def _ed25519_pubkey_from_seed(seed: bytes) -> tuple[bytes, int, bytes]:
    h = hashlib.sha512(seed).digest()
    a_bytes = bytearray(h[:32])
    a_bytes[0] &= 248
    a_bytes[31] &= 127
    a_bytes[31] |= 64
    a = int.from_bytes(a_bytes, "little")
    pub_bytes = _ed25519_encode_point(HARNESS._ed_scalarmult(HARNESS._ED_B, a))
    return pub_bytes, a, h[32:]


def _ed25519_sign(seed: bytes, message: bytes) -> tuple[str, str]:
    pub_bytes, a, prefix = _ed25519_pubkey_from_seed(seed)
    r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % HARNESS._ED_L
    r_bytes = _ed25519_encode_point(HARNESS._ed_scalarmult(HARNESS._ED_B, r))
    k = int.from_bytes(hashlib.sha512(r_bytes + pub_bytes + message).digest(), "little") % HARNESS._ED_L
    s = (r + k * a) % HARNESS._ED_L
    sig_bytes = r_bytes + s.to_bytes(32, "little")
    pub_str = "ed25519:" + pub_bytes.hex()
    sig_str = "ed25519:" + base64.urlsafe_b64encode(sig_bytes).rstrip(b"=").decode("ascii")
    return pub_str, sig_str


def _make_valid_lock_closure(source_digest: str) -> tuple[dict[str, Any], str]:
    packages = [
        {
            "selector": sel,
            "path": None,
            "source_digest": HARNESS.sha256_bytes(f"builtin:{sel}".encode("utf-8")),
            "dependencies": [],
            "artifacts": [],
            "targets": [],
        }
        for sel in FAKE_BUILTIN_SELECTORS
    ]
    closure = {
        "source_digest": source_digest,
        "imports": {},
        "packages": packages,
    }
    digest = HARNESS.validate_and_hash_lock_closure(closure, source_digest, "test-fixture")
    return closure, digest


def _make_valid_dev_trust_toml(
    *,
    seed: bytes = TEST_ED25519_SEED,
    extra_body: dict[str, Any] | None = None,
    extra_inner_toml: str = "",
    omit_empty_packages: bool = False,
) -> tuple[str, str]:
    pub_bytes, _, _ = _ed25519_pubkey_from_seed(seed)
    pub_str = "ed25519:" + pub_bytes.hex()
    canonical_body: dict[str, Any] = {
        "schema": "afl-trust/1",
        "serial": 1,
        "expires_at": "2100-01-01T00:00:00Z",
        "principals": {"principal:afl-local-dev": {"pubkey": pub_str}},
        "owners": {"local_dev": ["principal:afl-local-dev"]},
        "workflows": {
            "local_dev": {
                "repositories": ["local/dev"],
                "allowed_ops": ["structural"],
                "allow_self_approval": True,
                "sole_operator": "principal:afl-local-dev",
                "quorum_group": "local_dev",
                "minimum_quorum": 1,
                "required_groups": [],
                "all_of_groups": [],
                "protected_group": None,
                "protected_paths": [],
            }
        },
        "packages": {},
        "identity_directory": {},
        "payee_directory": {},
        "requester_delegates": {},
    }
    if extra_body:
        canonical_body.update(extra_body)
    preimage = HARNESS._canonical_json_bytes(canonical_body)
    pub_str2, sig_str = _ed25519_sign(seed, preimage)
    assert pub_str2 == pub_str
    packages_line = "" if omit_empty_packages else "packages = {}\n"
    inner = (
        'schema = "afl-trust/1"\n'
        'serial = 1\n'
        'expires_at = "2100-01-01T00:00:00Z"\n'
        f"{packages_line}\n"
        '[[root_signatures]]\n'
        'signer = "local-dev"\n'
        f'signature = "{sig_str}"\n\n'
        '[[policy_admin_signatures]]\n'
        'signer = "local-dev"\n'
        f'signature = "{sig_str}"\n\n'
        '[principals."principal:afl-local-dev"]\n'
        f'pubkey = "{pub_str}"\n\n'
        '[owners]\n'
        'local_dev = ["principal:afl-local-dev"]\n\n'
        '[workflows.local_dev]\n'
        'repositories = ["local/dev"]\n'
        'allowed_ops = ["structural"]\n'
        'allow_self_approval = true\n'
        'sole_operator = "principal:afl-local-dev"\n'
        'quorum_group = "local_dev"\n'
        'minimum_quorum = 1\n'
        'required_groups = []\n'
        'protected_paths = []\n'
        + extra_inner_toml
    )
    dev_toml = (
        'schema = "afl/unsafe-local-trust@1"\n'
        f'trust = {json.dumps(inner)}\n\n'
        '[anchor]\n'
        'minimum_serial = 1\n\n'
        '[anchor.roots]\n'
        'threshold = 1\n\n'
        '[anchor.roots.keys]\n'
        f'local-dev = "{pub_str}"\n\n'
        '[anchor.policy_admins]\n'
        'threshold = 1\n\n'
        '[anchor.policy_admins.keys]\n'
        f'local-dev = "{pub_str}"\n'
    )
    return dev_toml, HARNESS.sha256_bytes(preimage)


def _make_case_report(
    exp: Any,
    sc: Any,
    seed: int,
    *,
    reconcile: bool = False,
) -> dict[str, Any]:
    is_write = exp.status == "succeeded" and sc.expected_remote_mutations_on_success > 0
    rm = sc.expected_remote_mutations_on_success if is_write else 0
    rc = rm
    fr = 1 if (is_write and reconcile) else 0

    events: list[dict[str, Any]] = [
        {"sequence": 0, "boot_ms": 0, "step": "start", "kind": "call_started"},
        {"sequence": 1, "boot_ms": 10, "step": "start", "kind": "call_completed"},
    ]
    seq = 2
    if is_write:
        events.append({"sequence": seq, "boot_ms": 20, "step": "pr_pub/opened_pr", "kind": "receipt_consumed"})
        seq += 1
        events.append({"sequence": seq, "boot_ms": 30, "step": "pr_pub/opened_pr", "kind": "remote_committed"})
        seq += 1
        if fr == 1:
            events.append({"sequence": seq, "boot_ms": 40, "step": "pr_pub/opened_pr", "kind": "completion_lost"})
            seq += 1
            events.append({"sequence": seq, "boot_ms": 50, "step": "pr_pub/opened_pr", "kind": "reconcile_started"})
            seq += 1
            events.append({"sequence": seq, "boot_ms": 120050, "step": "pr_pub/opened_pr", "kind": "remote_reconciled"})
            seq += 1

    effect_calls = 19 if is_write else (1 if exp.status == "cancelled" else 11)
    agent_attempts = 7 if is_write else (0 if exp.status == "cancelled" else 4)

    return {
        "name": exp.name,
        "seed": seed,
        "passed": True,
        "status": exp.status,
        "reason": exp.reason,
        "error_code": exp.error_code,
        "detail": None,
        "outputs": copy.deepcopy(exp.outputs),
        "counts": {
            "effect_calls": effect_calls,
            "remote_mutations": rm,
            "receipts_consumed": rc,
            "agent_attempts": agent_attempts,
            "fault_reconciliations": fr,
        },
        "cost": {
            "paid_budget_verified": False,
            "settled_ceiling_usd": "0",
            "outstanding_ceiling_usd": "0",
        },
        "boot_ms": 120050 if fr else 30,
        "utc_ms": 1797962520000,
        "active_ms": 120050 if fr else 30,
        "audited_dropped_signers": {},
        "valid_quorum_count": 1 if is_write else 0,
        "events": events,
        "failures": [],
    }


def _make_sim_report(
    sc: Any,
    expected_suite: Any,
    seeds: int,
    ir_digest: str,
) -> dict[str, Any]:
    cases = []
    for seed in range(1, seeds + 1):
        for exp in expected_suite.cases:
            reconcile = (
                sc.id == HARNESS.RECOVERY_SCENARIO_ID
                and exp.name == HARNESS.RECOVERY_CASE_NAME
                and seed == HARNESS.RECOVERY_SEED
            )
            cases.append(_make_case_report(exp, sc, seed, reconcile=reconcile))
    return {
        "schema": HARNESS.EXPECTED_SIM_REPORT_SCHEMA,
        "cost_mode": HARNESS.EXPECTED_COST_MODE,
        "paid_budget_verified": False,
        "faults": True,
        "seed_start": 1,
        "seed_end": seeds,
        "passed": len(cases),
        "failed": 0,
        "suites": [
            {
                "file": sc.sim,
                "ir_digest": ir_digest,
                "error": None,
                "cases": cases,
            }
        ],
    }


def _make_cmd_result(stdout: str = "", stderr: str = "", exit_code: int = 0) -> dict[str, Any]:
    return {
        "cmd": ["fake-af"],
        "exit_code": exit_code,
        "duration_ms": 1,
        "stdout": stdout,
        "stderr": stderr,
    }


def _write_fake_af_script(path: Path) -> None:
    """Create a standalone fake `af` binary that emits valid JSON for all 5 golden suites."""
    signed_dev_trust_toml, signed_trust_digest = _make_valid_dev_trust_toml()
    pub_bytes, _, _ = _ed25519_pubkey_from_seed(TEST_ED25519_SEED)
    pub_str = "ed25519:" + pub_bytes.hex()
    signed_trust_preimage = HARNESS._canonical_json_bytes(
        {
            "schema": "afl-trust/1",
            "serial": 1,
            "expires_at": "2100-01-01T00:00:00Z",
            "principals": {"principal:afl-local-dev": {"pubkey": pub_str}},
            "owners": {"local_dev": ["principal:afl-local-dev"]},
            "workflows": {
                "local_dev": {
                    "repositories": ["local/dev"],
                    "allowed_ops": ["structural"],
                    "allow_self_approval": True,
                    "sole_operator": "principal:afl-local-dev",
                    "quorum_group": "local_dev",
                    "minimum_quorum": 1,
                    "required_groups": [],
                    "all_of_groups": [],
                    "protected_group": None,
                    "protected_paths": [],
                }
            },
            "packages": {},
            "identity_directory": {},
            "payee_directory": {},
            "requester_delegates": {},
        }
    ).decode("utf-8")
    assert HARNESS.sha256_bytes(signed_trust_preimage.encode("utf-8")) == signed_trust_digest
    body = f"""#!{sys.executable}
import hashlib
import json
import sys
from pathlib import Path

args = sys.argv[1:]
cwd = Path.cwd()

def sha256_bytes(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()

def make_identity_ir(afl_name: str):
    workflow_id = "golden_" + afl_name.removesuffix(".afl").replace("-", "_")
    src_lines = [
        ln.split("//", 1)[0].strip(" \\t")
        for ln in (cwd / afl_name).read_text(encoding="utf-8").splitlines()
    ]
    non_empty = [ln for ln in src_lines if ln]
    ir = {{
        "schema": "afl/ir@7",
        "afl_version": 1,
    }}
    if len(non_empty) >= 2 and non_empty[1] == 'tool_contract "afl.tools/1"':
        ir["tool_contract"] = "afl.tools/1"
    ir.update({{
        "workflow_id": workflow_id,
        "ir_digest": "",
        "inputs": [],
        "outputs": [],
        "opcodes": [{{"path": "outputs", "op": "outputs", "operands": []}}],
        "edges": [],
        "opt_mode": "none",
    }})
    digest = sha256_bytes(json.dumps(ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
    ir["ir_digest"] = digest
    return ir, digest

if args == ["--version"]:
    print("af 0.16.0-fake")
    sys.exit(0)

if len(args) >= 3 and args[0] == "lang" and args[1] == "check":
    afl = args[2]
    src_digest = sha256_bytes((cwd / afl).read_bytes())
    print(json.dumps({{
        "schema": "afl/diagnostics@1",
        "source_digest": src_digest,
        "error_count": 0,
        "warning_count": 0,
        "diagnostics": [],
    }}))
    sys.exit(0)

if len(args) >= 3 and args[0] == "lang" and args[1] == "compile":
    afl = args[2]
    raw = (cwd / afl).read_bytes()
    src_digest = sha256_bytes(raw)
    ir_obj, ir_digest = make_identity_ir(afl)
    pkgs = [
        {{
            "selector": sel,
            "path": None,
            "source_digest": sha256_bytes(f"builtin:{{sel}}".encode("utf-8")),
            "dependencies": [],
            "artifacts": [],
            "targets": [],
        }}
        for sel in {list(FAKE_BUILTIN_SELECTORS)!r}
    ]
    closure = {{
        "source_digest": src_digest,
        "imports": {{}},
        "packages": pkgs,
    }}
    closure_encoded = json.dumps(closure, separators=(",", ":"), ensure_ascii=False)
    closure_digest = sha256_bytes(f"afl-lock/1\\n{{closure_encoded}}".encode("utf-8"))
    print(json.dumps({{
        "schema": "afl/compilation@8",
        "ir": ir_obj,
        "source_map": {{
            "schema": "afl/sourcemap@1",
            "source_digest": src_digest,
            "ir_digest": ir_digest,
            "spans": {{}},
        }},
        "source": raw.decode("utf-8"),
        "closure": closure,
        "package_files": {{}},
        "closure_digest": closure_digest,
    }}))
    sys.exit(0)

if len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text({signed_dev_trust_toml!r}, encoding="utf-8")
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)

if len(args) >= 3 and args[0] == "lang" and args[1] == "trust-preimage":
    sys.stdout.write({signed_trust_preimage!r})
    sys.exit(0)

if len(args) >= 4 and args[0] == "lang" and args[1] == "pkg" and args[2] == "lock":
    afl = args[3]
    src_digest = sha256_bytes((cwd / afl).read_bytes())
    pkgs = [
        {{
            "selector": sel,
            "path": None,
            "source_digest": sha256_bytes(f"builtin:{{sel}}".encode("utf-8")),
            "dependencies": [],
            "artifacts": [],
            "targets": [],
        }}
        for sel in {list(FAKE_BUILTIN_SELECTORS)!r}
    ]
    closure = {{
        "source_digest": src_digest,
        "imports": {{}},
        "packages": pkgs,
    }}
    closure_encoded = json.dumps(closure, separators=(",", ":"), ensure_ascii=False)
    closure_digest = sha256_bytes(f"afl-lock/1\\n{{closure_encoded}}".encode("utf-8"))
    lock_doc = {{
        "schema": "afl-lock/1",
        "closure": closure,
        "closure_digest": closure_digest,
    }}
    (cwd / "afl.lock").write_text(json.dumps(lock_doc, indent=2) + "\\n", encoding="utf-8")
    print(json.dumps({{"lock": "./afl.lock", "closure_digest": closure_digest}}))
    sys.exit(0)

if len(args) >= 3 and args[0] == "lang" and args[1] == "pin":
    import os
    afl = args[2]
    env_arg = args[args.index("--env") + 1]
    policy_arg = args[args.index("--policy") + 1]
    trust_arg = args[args.index("--trust") + 1]
    src_path = (cwd / afl).resolve()
    env_path = (cwd / env_arg).resolve()
    policy_path = (cwd / policy_arg).resolve()
    trust_path = Path(trust_arg).resolve()
    lock_doc = json.loads((cwd / "afl.lock").read_text(encoding="utf-8"))
    pin_obj = {{
        "schema": "afl/pin@1",
        "source": str(src_path),
        "env": str(env_path),
        "trust": str(trust_path),
        "policy": str(policy_path),
        "source_digest": sha256_bytes(src_path.read_bytes()),
        "ir_digest": make_identity_ir(afl)[1],
        "closure_digest": lock_doc["closure_digest"],
        "environment_digest": sha256_bytes(env_path.read_bytes()),
        "trust_digest": {signed_trust_digest!r},
        "trust_document_digest": sha256_bytes(trust_path.read_bytes()),
        "policy_digest": sha256_bytes(policy_path.read_bytes()),
    }}
    encoded = json.dumps(pin_obj, separators=(",", ":")).encode("utf-8")
    pin_digest = sha256_bytes(encoded)
    state_root = Path(os.environ["XDG_STATE_HOME"]) / "afl"
    state_root.mkdir(parents=True, exist_ok=True)
    (state_root / f"pin-{{pin_digest.removeprefix('sha256:')}}").write_bytes(encoded)
    print(json.dumps({{"pin_digest": pin_digest, "pin": pin_obj}}))
    sys.exit(0)

if len(args) >= 4 and args[0] == "lang" and args[1] == "test" and "--scaffold-mocks" in args:
    afl = args[2]
    _, ir_digest = make_identity_ir(afl)
    print(json.dumps([{{
        "source": afl,
        "ir_digest": ir_digest,
        "mocks": {{}},
    }}]))
    sys.exit(0)

if len(args) >= 3 and args[0] == "lang" and args[1] == "test":
    sim = args[2]
    fixture = json.loads((cwd / sim).read_text(encoding="utf-8"))
    afl = fixture["scenario"]
    _, ir_digest = make_identity_ir(afl)
    seed_spec = args[args.index("--seed") + 1]
    s_start, s_end = (int(x) for x in seed_spec.split(".."))
    cases = []
    for seed in range(s_start, s_end + 1):
        for c in fixture["cases"]:
            exp = c["expect"]
            status = exp["status"]
            is_write = (afl == "05-dev-issue-to-pr.afl" and status == "succeeded")
            rm = 1 if is_write else 0
            rc = rm
            fr = 1 if (is_write and seed == 8) else 0
            events = [
                {{"sequence": 0, "boot_ms": 0, "step": "start", "kind": "call_started"}},
                {{"sequence": 1, "boot_ms": 10, "step": "start", "kind": "call_completed"}},
            ]
            seq = 2
            if is_write:
                events.append({{"sequence": seq, "boot_ms": 20, "step": "pr_pub/opened_pr", "kind": "receipt_consumed"}})
                seq += 1
                events.append({{"sequence": seq, "boot_ms": 30, "step": "pr_pub/opened_pr", "kind": "remote_committed"}})
                seq += 1
                if fr:
                    events.append({{"sequence": seq, "boot_ms": 40, "step": "pr_pub/opened_pr", "kind": "completion_lost"}})
                    seq += 1
                    events.append({{"sequence": seq, "boot_ms": 50, "step": "pr_pub/opened_pr", "kind": "reconcile_started"}})
                    seq += 1
                    events.append({{"sequence": seq, "boot_ms": 120050, "step": "pr_pub/opened_pr", "kind": "remote_reconciled"}})
                    seq += 1
            cases.append({{
                "name": c["name"],
                "seed": seed,
                "passed": True,
                "status": status,
                "reason": exp.get("reason"),
                "error_code": exp.get("error_code"),
                "detail": None,
                "outputs": exp.get("outputs", {{}}),
                "counts": {{
                    "effect_calls": 19 if is_write else (1 if status == "cancelled" else 11),
                    "remote_mutations": rm,
                    "receipts_consumed": rc,
                    "agent_attempts": 7 if is_write else (0 if status == "cancelled" else 4),
                    "fault_reconciliations": fr,
                }},
                "cost": {{
                    "paid_budget_verified": False,
                    "settled_ceiling_usd": "0",
                    "outstanding_ceiling_usd": "0",
                }},
                "boot_ms": 120050 if fr else 30,
                "utc_ms": 1797962520000,
                "active_ms": 120050 if fr else 30,
                "audited_dropped_signers": {{}},
                "valid_quorum_count": 1 if is_write else 0,
                "events": events,
                "failures": [],
            }})
    print(json.dumps({{
        "schema": "afl/sim-test-report@2",
        "cost_mode": "pinned_ceilings",
        "paid_budget_verified": False,
        "faults": "--faults" in args,
        "seed_start": s_start,
        "seed_end": s_end,
        "passed": len(cases),
        "failed": 0,
        "suites": [{{
            "file": sim,
            "ir_digest": ir_digest,
            "error": None,
            "cases": cases,
        }}],
    }}))
    sys.exit(0)

print(f"unexpected args: {{args}}", file=sys.stderr)
sys.exit(2)
"""
    path.write_text(body, encoding="utf-8")
    path.chmod(0o755)


class FixtureDerivationTests(unittest.TestCase):
    def test_real_fixtures_derive_exact_cases_and_1100_pass_target(self):
        expected_counts = {
            "01-parallel-research": 300,
            "02-stateful-investigation": 100,
            "03-step-value-audit": 200,
            "04-pr-review-gate": 200,
            "05-dev-issue-to-pr": 300,
        }
        total = 0
        for sc in HARNESS.SCENARIOS:
            suite, summary = HARNESS.load_expected_suite(GOLDEN_DIR, sc, seeds=100)
            self.assertIsNotNone(suite, summary)
            self.assertTrue(summary["passed"], summary)
            self.assertEqual(summary["schema"], "afl/sim-suite@2")
            self.assertEqual(summary["mocks_mode"], "strict")
            self.assertEqual(summary["scenario"], sc.afl)
            self.assertEqual(summary["expected_unique_passes"], expected_counts[sc.id])
            total += summary["expected_unique_passes"]
            if sc.id == "05-dev-issue-to-pr":
                by_name = {c.name: c for c in suite.cases}
                self.assertEqual(by_name["repairs_once_passes_antigravity_eval_and_opens_pr"].status, "succeeded")
                self.assertEqual(by_name["rejects_untrusted_issue_author_fail_closed"].status, "cancelled")
                self.assertEqual(by_name["starter_self_approval_excluded_and_expires"].status, "escalated")
                self.assertEqual(
                    by_name["starter_self_approval_excluded_and_expires"].reason,
                    "decide_unsatisfiable_escalated",
                )
        self.assertEqual(total, 1100)

    def test_fixture_refuses_retired_schema_permissive_mocks_wrong_scenario_and_dropped_case(self):
        sc = HARNESS.SCENARIOS[0]
        mutations = [
            ("retired_v1_schema", lambda d: d.__setitem__("schema", "afl/sim-suite@1"), "afl/sim-suite@2"),
            ("future_v3_schema", lambda d: d.__setitem__("schema", "afl/sim-suite@3"), "afl/sim-suite@2"),
            ("permissive_mocks", lambda d: d.__setitem__("mocks_mode", "permissive"), "mocks_mode"),
            ("wrong_scenario", lambda d: d.__setitem__("scenario", "other.afl"), "expected scenario"),
            ("dropped_case", lambda d: d["cases"].pop(), "expected 3 cases, found 2"),
            (
                "duplicate_case_name",
                lambda d: d["cases"][1].__setitem__("name", d["cases"][0]["name"]),
                "duplicate fixture case name",
            ),
        ]
        for label, mutate, expected_err in mutations:
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    suite_dir = Path(tmp) / "golden"
                    _copy_writable_tree(GOLDEN_DIR, suite_dir)
                    sim_path = suite_dir / sc.sim
                    data = json.loads(sim_path.read_text(encoding="utf-8"))
                    mutate(data)
                    sim_path.write_text(json.dumps(data), encoding="utf-8")
                    suite, summary = HARNESS.load_expected_suite(suite_dir, sc, seeds=100)
                    self.assertIsNone(suite)
                    self.assertFalse(summary["passed"])
                    self.assertIn(expected_err, summary["error"])

    def test_fixture_refuses_symlink_and_malformed_json(self):
        sc = HARNESS.SCENARIOS[0]
        with tempfile.TemporaryDirectory() as tmp:
            suite_dir = Path(tmp) / "golden"
            _copy_writable_tree(GOLDEN_DIR, suite_dir)
            sim_path = suite_dir / sc.sim
            real_copy = Path(tmp) / "outside.json"
            shutil.copyfile(sim_path, real_copy)
            sim_path.unlink()
            sim_path.symlink_to(real_copy)
            suite, summary = HARNESS.load_expected_suite(suite_dir, sc, seeds=100)
            self.assertIsNone(suite)
            self.assertFalse(summary["passed"])
            self.assertIn("regular file", summary["error"])

            sim_path.unlink()
            sim_path.write_text('{"schema": "afl/sim-suite@2", "schema": "afl/sim-suite@2"}', encoding="utf-8")
            suite, summary = HARNESS.load_expected_suite(suite_dir, sc, seeds=100)
            self.assertIsNone(suite)
            self.assertFalse(summary["passed"])
            self.assertIn("duplicate JSON object key", summary["error"])


class StepValidatorTests(unittest.TestCase):
    def setUp(self):
        self.sc01 = HARNESS.SCENARIOS[0]
        self.sc05 = HARNESS.SCENARIOS[4]
        self.suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, self.sc01, seeds=8)
        self.suite05, _ = HARNESS.load_expected_suite(GOLDEN_DIR, self.sc05, seeds=8)
        assert self.suite01 is not None and self.suite05 is not None

    def test_version_validator_rejects_empty_nonzero_and_non_af_banner(self):
        self.assertEqual(HARNESS.validate_version(_make_cmd_result("af 0.16.0\n"))[:2], (True, "af 0.16.0"))
        self.assertEqual(HARNESS._redact_path("/Users/alice/work/af"), "$HOME/work/af")
        self.assertEqual(HARNESS._redact_path("/home/bob/bin/af"), "$HOME/bin/af")
        self.assertEqual(HARNESS._redact_path("/usr/bin/true"), "/usr/bin/true")
        for label, res in [
            ("empty", _make_cmd_result("", "", 0)),
            ("nonzero", _make_cmd_result("af 0.16.0\n", "boom", 1)),
            ("wrong_prefix", _make_cmd_result("true (GNU coreutils) 9.4\n", "", 0)),
        ]:
            with self.subTest(label=label):
                ok, _, err = HARNESS.validate_version(res)
                self.assertFalse(ok)
                self.assertIsNotNone(err)

    def test_check_validator_fails_closed(self):
        valid_payload = {
            "schema": "afl/diagnostics@1",
            "source_digest": self.suite01.workflow_sha256,
            "error_count": 0,
            "warning_count": 0,
            "diagnostics": [],
        }
        self.assertTrue(
            HARNESS.validate_check_output(
                _make_cmd_result(json.dumps(valid_payload)), self.suite01
            )["passed"]
        )

        bad_cases = [
            ("empty", _make_cmd_result("")),
            ("malformed", _make_cmd_result("{not json")),
            ("nonzero", _make_cmd_result(json.dumps(valid_payload), "err", 1)),
            ("wrong_schema", _make_cmd_result(json.dumps({**valid_payload, "schema": "afl/diagnostics@2"}))),
            ("wrong_digest", _make_cmd_result(json.dumps({**valid_payload, "source_digest": "sha256:" + "0" * 64}))),
            ("nonzero_errors", _make_cmd_result(json.dumps({**valid_payload, "error_count": 1}))),
            ("bool_error_count", _make_cmd_result(json.dumps({**valid_payload, "error_count": False}))),
            ("nonempty_diags", _make_cmd_result(json.dumps({**valid_payload, "diagnostics": [{"code": "E0001"}]}))),
            ("extra_top_key", _make_cmd_result(json.dumps({**valid_payload, "unexpected": True}))),
            ("missing_warning_count", _make_cmd_result(json.dumps({k: v for k, v in valid_payload.items() if k != "warning_count"}))),
        ]
        for label, res in bad_cases:
            with self.subTest(label=label):
                out = HARNESS.validate_check_output(res, self.suite01)
                self.assertFalse(out["passed"], out)
                self.assertIsNotNone(out["error"])

    def test_compile_validator_fails_closed_and_enforces_compile_schema(self):
        valid_ir, ir_digest = _make_valid_identity_ir(self.sc01.afl)
        valid_closure, valid_closure_digest = _make_valid_lock_closure(
            self.suite01.workflow_sha256
        )
        valid_payload = {
            "schema": "afl/compilation@8",
            "ir": valid_ir,
            "source_map": {
                "schema": "afl/sourcemap@1",
                "source_digest": self.suite01.workflow_sha256,
                "ir_digest": ir_digest,
                "spans": {},
            },
            "source": self.suite01.workflow_source,
            "closure": valid_closure,
            "package_files": {},
            "closure_digest": valid_closure_digest,
        }
        res_ok = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(valid_payload)), self.suite01
        )
        self.assertTrue(res_ok["passed"], res_ok)
        self.assertEqual(res_ok["ir_digest"], ir_digest)

        # Fabricated closure_digest that does not match canonical closure hash must FAIL.
        bad_cd = HARNESS.validate_compile_output(
            _make_cmd_result(
                json.dumps({**valid_payload, "closure_digest": "sha256:" + "9" * 64})
            ),
            self.suite01,
        )
        self.assertFalse(bad_cd["passed"])
        self.assertIn("recomputed closure digest", bad_cd["error"])

        # Retired compilation schemas (@5, @6, @7) MUST fail closed unconditionally — even if overridden.
        for retired_schema in ("afl/compilation@5", "afl/compilation@6", "afl/compilation@7"):
            retired_payload = {**valid_payload, "schema": retired_schema}
            res_default = HARNESS.validate_compile_output(
                _make_cmd_result(json.dumps(retired_payload)), self.suite01
            )
            self.assertFalse(res_default["passed"])
            self.assertIn("afl/compilation@8", res_default["error"])

            res_override = HARNESS.validate_compile_output(
                _make_cmd_result(json.dumps(retired_payload)),
                self.suite01,
                compile_schema=retired_schema,
            )
            self.assertFalse(res_override["passed"])
            self.assertIn("retired or unsupported compile_schema", res_override["error"])

            with self.assertRaisesRegex(ValueError, "retired or unsupported compile_schema"):
                HARNESS.run_offline(
                    "/usr/bin/true", GOLDEN_DIR, seeds=1, compile_schema=retired_schema
                )

        for label, res in [
            ("empty", _make_cmd_result("")),
            ("nonzero", _make_cmd_result(json.dumps(valid_payload), "err", 2)),
            ("missing_ir", _make_cmd_result(json.dumps({**valid_payload, "ir": None}))),
            ("extra_top_key", _make_cmd_result(json.dumps({**valid_payload, "extra": True}))),
            (
                "mismatched_short_source_with_real_digest",
                _make_cmd_result(json.dumps({**valid_payload, "source": "afl 1"})),
            ),
            (
                "tampered_source_with_real_digest",
                _make_cmd_result(
                    json.dumps({**valid_payload, "source": self.suite01.workflow_source + "\n// tampered"})
                ),
            ),
            (
                "closure_source_digest_mismatch",
                _make_cmd_result(
                    json.dumps(
                        {
                            **valid_payload,
                            "closure": {
                                **valid_payload["closure"],
                                "source_digest": "sha256:" + "0" * 64,
                            },
                        }
                    )
                ),
            ),
            (
                "sourcemap_ir_mismatch",
                _make_cmd_result(
                    json.dumps(
                        {
                            **valid_payload,
                            "source_map": {
                                **valid_payload["source_map"],
                                "ir_digest": "sha256:" + "f" * 64,
                            },
                        }
                    )
                ),
            ),
        ]:
            with self.subTest(label=label):
                out = HARNESS.validate_compile_output(res, self.suite01)
                self.assertFalse(out["passed"], out)
                self.assertIsNotNone(out["error"])

    def test_scaffold_mocks_validator_fails_closed(self):
        ir_digest = _fake_ir_digest(self.sc01.afl)
        valid = [{"source": self.sc01.afl, "ir_digest": ir_digest, "mocks": {}}]
        self.assertTrue(
            HARNESS.validate_scaffold_mocks_output(
                _make_cmd_result(json.dumps(valid)), self.sc01, ir_digest
            )["passed"]
        )
        for label, res in [
            ("empty", _make_cmd_result("")),
            ("nonzero", _make_cmd_result(json.dumps(valid), "boom", 1)),
            ("empty_list", _make_cmd_result("[]")),
            ("wrong_source", _make_cmd_result(json.dumps([{**valid[0], "source": "other.afl"}]))),
            ("ir_mismatch", _make_cmd_result(json.dumps([{**valid[0], "ir_digest": "sha256:" + "1" * 64}]))),
            ("mocks_not_dict", _make_cmd_result(json.dumps([{**valid[0], "mocks": []}]))),
            ("extra_key", _make_cmd_result(json.dumps([{**valid[0], "unexpected": True}]))),
        ]:
            with self.subTest(label=label):
                out = HARNESS.validate_scaffold_mocks_output(res, self.sc01, ir_digest)
                self.assertFalse(out["passed"], out)


class SimulationValidationTests(unittest.TestCase):
    def setUp(self):
        self.sc01 = HARNESS.SCENARIOS[0]
        self.sc05 = HARNESS.SCENARIOS[4]
        self.seeds = 8
        self.suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, self.sc01, seeds=self.seeds)
        self.suite05, _ = HARNESS.load_expected_suite(GOLDEN_DIR, self.sc05, seeds=self.seeds)
        assert self.suite01 is not None and self.suite05 is not None
        self.ir01 = _fake_ir_digest(self.sc01.afl)
        self.ir05 = _fake_ir_digest(self.sc05.afl)

    def _valid_05(self) -> dict[str, Any]:
        return _make_sim_report(self.sc05, self.suite05, self.seeds, self.ir05)

    def _valid_01(self) -> dict[str, Any]:
        return _make_sim_report(self.sc01, self.suite01, self.seeds, self.ir01)

    def _validate_05(self, payload: dict[str, Any] | str, exit_code: int = 0) -> dict[str, Any]:
        raw = payload if isinstance(payload, str) else json.dumps(payload)
        return HARNESS.validate_simulation_report(
            _make_cmd_result(raw, "" if exit_code == 0 else "failed", exit_code),
            self.sc05,
            self.suite05,
            self.seeds,
            self.ir05,
        )

    def test_valid_simulation_report_passes_and_records_seed8_and_denial_counts(self):
        out = self._validate_05(self._valid_05())
        self.assertTrue(out["passed"], out)
        self.assertEqual(out["unique_passes"], 24)
        self.assertEqual(out["duplicate_pairs"], 0)
        self.assertEqual(out["missing_pairs"], 0)
        self.assertEqual(out["denial_escalation_cases_checked"], 16)
        self.assertEqual(out["denial_escalation_writes"], 0)
        self.assertEqual(out["reconciliations_total"], 1)
        self.assertEqual(
            out["recovery_seed_8"],
            {
                "effect_calls": 19,
                "remote_mutations": 1,
                "receipts_consumed": 1,
                "agent_attempts": 7,
                "fault_reconciliations": 1,
            },
        )

    def test_fails_on_empty_malformed_duplicate_keys_nan_and_nonzero_exit(self):
        for label, raw, exit_code, needle in [
            ("empty", "", 0, "empty JSON output"),
            ("whitespace", "   \n\t ", 0, "empty JSON output"),
            ("malformed", '{"schema":', 0, "malformed JSON"),
            ("duplicate_key", '{"schema": "afl/sim-test-report@2", "schema": "afl/sim-test-report@2"}', 0, "duplicate JSON object key"),
            ("nan_constant", '{"schema": NaN}', 0, "non-finite JSON constant"),
            ("nonzero_exit_with_valid_json", json.dumps(self._valid_05()), 2, "exited 2"),
        ]:
            with self.subTest(label=label):
                out = self._validate_05(raw, exit_code=exit_code)
                self.assertFalse(out["passed"], out)
                self.assertIn(needle, out["error"])

    def test_fails_on_retired_schema_suite_error_file_identity_and_ir_digest(self):
        cases = []

        r1 = self._valid_05()
        r1["schema"] = "afl/sim-test-report@1"
        cases.append(("retired_report_v1", r1, "afl/sim-test-report@2"))

        r2 = self._valid_05()
        r2["extra_field"] = True
        cases.append(("extra_top_key", r2, "top-level keys mismatch"))

        r3 = self._valid_05()
        r3["suites"][0]["error"] = "E0801: suite failed to load"
        cases.append(("suite_error", r3, "suite error"))

        r4 = self._valid_05()
        r4["suites"][0]["file"] = "01-parallel-research.afl.sim.json"
        cases.append(("wrong_file_identity", r4, "file identity mismatch"))

        r5 = self._valid_05()
        r5["suites"][0]["ir_digest"] = "sha256:" + "0" * 64
        cases.append(("wrong_ir_digest", r5, "compiled ir_digest"))

        r6 = self._valid_05()
        r6["faults"] = False
        cases.append(("faults_false", r6, "faults=true"))

        r7 = self._valid_05()
        r7["cost_mode"] = "symbolic_local_mocks"
        cases.append(("wrong_cost_mode", r7, "cost_mode"))

        r8 = self._valid_05()
        r8["seed_end"] = 7
        cases.append(("wrong_seed_end", r8, "seed_end=8"))

        for label, payload, needle in cases:
            with self.subTest(label=label):
                out = self._validate_05(payload)
                self.assertFalse(out["passed"], out)
                self.assertIn(needle, out["error"])

    def test_fails_on_missing_and_duplicate_pairs(self):
        # Missing one (file, case, seed) pair
        missing = self._valid_05()
        missing["suites"][0]["cases"].pop()
        out = self._validate_05(missing)
        self.assertFalse(out["passed"])
        self.assertEqual(out["missing_pairs"], 1)
        self.assertIn("missing 1 expected", out["error"])

        # Duplicate pair replacing another pair (same total count!)
        dup_same_len = self._valid_05()
        dup_same_len["suites"][0]["cases"][-1] = copy.deepcopy(dup_same_len["suites"][0]["cases"][0])
        out = self._validate_05(dup_same_len)
        self.assertFalse(out["passed"])
        self.assertEqual(out["duplicate_pairs"], 1)
        self.assertEqual(out["missing_pairs"], 1)
        self.assertIn("duplicate (file, case, seed) pair", out["error"])

        # Extra duplicate pair appended
        dup_extra = self._valid_05()
        dup_extra["suites"][0]["cases"].append(copy.deepcopy(dup_extra["suites"][0]["cases"][0]))
        dup_extra["passed"] = len(dup_extra["suites"][0]["cases"])
        out = self._validate_05(dup_extra)
        self.assertFalse(out["passed"])
        self.assertEqual(out["duplicate_pairs"], 1)

    def test_fails_on_wrong_outcome_outputs_and_case_failure(self):
        # Wrong outcome status (denial case reported as succeeded)
        wrong_status = self._valid_05()
        for c in wrong_status["suites"][0]["cases"]:
            if c["name"] == "rejects_untrusted_issue_author_fail_closed" and c["seed"] == 1:
                c["status"] = "succeeded"
        out = self._validate_05(wrong_status)
        self.assertFalse(out["passed"])
        self.assertIn("outcome status mismatch", out["error"])

        # Wrong escalation reason
        wrong_reason = self._valid_05()
        for c in wrong_reason["suites"][0]["cases"]:
            if c["name"] == "starter_self_approval_excluded_and_expires" and c["seed"] == 1:
                c["reason"] = "decide_expired"
        out = self._validate_05(wrong_reason)
        self.assertFalse(out["passed"])
        self.assertIn("outcome reason mismatch", out["error"])

        # Wrong output value
        wrong_output = self._valid_05()
        for c in wrong_output["suites"][0]["cases"]:
            if c["name"] == HARNESS.RECOVERY_CASE_NAME and c["seed"] == 1:
                c["outputs"]["rounds_used"] = 99
        out = self._validate_05(wrong_output)
        self.assertFalse(out["passed"])
        self.assertIn("output 'rounds_used' mismatch", out["error"])

        # Case passed=False with failure entry
        case_failed = self._valid_05()
        case_failed["suites"][0]["cases"][0]["passed"] = False
        case_failed["suites"][0]["cases"][0]["failures"] = [{"code": "E0803", "message": "mismatch"}]
        out = self._validate_05(case_failed)
        self.assertFalse(out["passed"])
        self.assertIn("passed is False", out["error"])

    def test_fails_on_unexpected_write_in_denial_escalation_or_readonly_cases(self):
        # Denial (cancelled) case performs a write
        denial_write = self._valid_05()
        for c in denial_write["suites"][0]["cases"]:
            if c["name"] == "rejects_untrusted_issue_author_fail_closed" and c["seed"] == 2:
                c["counts"]["remote_mutations"] = 1
                c["events"].append({"sequence": 2, "boot_ms": 20, "step": "pr_pub/opened_pr", "kind": "remote_committed"})
        out = self._validate_05(denial_write)
        self.assertFalse(out["passed"])
        self.assertEqual(out["denial_escalation_writes"], 1)
        self.assertIn("unexpected write", out["error"])

        # Escalation case performs a write
        escalation_write = self._valid_05()
        for c in escalation_write["suites"][0]["cases"]:
            if c["name"] == "starter_self_approval_excluded_and_expires" and c["seed"] == 3:
                c["counts"]["remote_mutations"] = 1
                c["events"].append({"sequence": 2, "boot_ms": 20, "step": "pr_pub/opened_pr", "kind": "remote_committed"})
        out = self._validate_05(escalation_write)
        self.assertFalse(out["passed"])
        self.assertEqual(out["denial_escalation_writes"], 1)
        self.assertIn("unexpected write", out["error"])

        # Read-only scenario 01 performs a write
        readonly_write = self._valid_01()
        c0 = readonly_write["suites"][0]["cases"][0]
        c0["counts"]["remote_mutations"] = 1
        c0["events"].append({"sequence": 2, "boot_ms": 20, "step": "x", "kind": "remote_committed"})
        out01 = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(readonly_write)),
            self.sc01,
            self.suite01,
            self.seeds,
            self.ir01,
        )
        self.assertFalse(out01["passed"])
        self.assertIn("unexpected remote_mutations=1", out01["error"])

    def test_fails_on_seed_8_wrong_write_receipt_or_reconciliation_counts(self):
        def mutate_seed8(mutator):
            rep = self._valid_05()
            for c in rep["suites"][0]["cases"]:
                if c["name"] == HARNESS.RECOVERY_CASE_NAME and c["seed"] == 8:
                    mutator(c)
            return rep

        # Missing reconciliation on seed 8 (fault_reconciliations=0)
        def drop_reconcile(c):
            c["counts"]["fault_reconciliations"] = 0
            c["events"] = [
                e for e in c["events"]
                if e["kind"] not in ("completion_lost", "reconcile_started", "remote_reconciled")
            ]

        out = self._validate_05(mutate_seed8(drop_reconcile))
        self.assertFalse(out["passed"])
        self.assertIn("seed 8 must have 1 reconciliation", out["error"])

        # Wrong write count on seed 8 (remote_mutations=2)
        def double_write(c):
            c["counts"]["remote_mutations"] = 2
            c["events"].append({"sequence": len(c["events"]), "boot_ms": 120060, "step": "pr_pub/opened_pr", "kind": "remote_committed"})

        out = self._validate_05(mutate_seed8(double_write))
        self.assertFalse(out["passed"])
        self.assertIn("remote_mutations=2", out["error"])

        # Missing consumed receipt on seed 8
        def zero_receipt(c):
            c["counts"]["receipts_consumed"] = 0
            c["events"] = [e for e in c["events"] if e["kind"] != "receipt_consumed"]
            for i, e in enumerate(c["events"]):
                e["sequence"] = i

        out = self._validate_05(mutate_seed8(zero_receipt))
        self.assertFalse(out["passed"])
        self.assertIn("receipts_consumed=0", out["error"])

        # Reconciliation events missing / out of order on seed 8
        def swap_reconcile_events(c):
            lost = next(e for e in c["events"] if e["kind"] == "completion_lost")
            rec = next(e for e in c["events"] if e["kind"] == "remote_reconciled")
            lost["kind"], rec["kind"] = rec["kind"], lost["kind"]

        out = self._validate_05(mutate_seed8(swap_reconcile_events))
        self.assertFalse(out["passed"])
        self.assertIn("out of order", out["error"])

    def test_fails_on_unexpected_case_name_out_of_range_seed_and_bool_seed(self):
        # Unexpected case name
        extra_name = self._valid_05()
        extra_name["suites"][0]["cases"][0]["name"] = "invented_case"
        out = self._validate_05(extra_name)
        self.assertFalse(out["passed"])
        self.assertIn("unexpected case name", out["error"])

        # Out-of-range seed (0 and seeds+1)
        for bad_seed in (0, self.seeds + 1, True):
            with self.subTest(bad_seed=bad_seed):
                bad = self._valid_05()
                bad["suites"][0]["cases"][0]["seed"] = bad_seed
                out = self._validate_05(bad)
                self.assertFalse(out["passed"])
                self.assertIn("out of expected range", out["error"])

    def test_fails_on_event_invariants_and_budget_verified_disagreement(self):
        # Empty events array
        empty_ev = self._valid_05()
        empty_ev["suites"][0]["cases"][0]["events"] = []
        out = self._validate_05(empty_ev)
        self.assertFalse(out["passed"])
        self.assertIn("events must be non-empty", out["error"])

        # Non-zero starting event sequence
        bad_seq0 = self._valid_05()
        for e in bad_seq0["suites"][0]["cases"][0]["events"]:
            e["sequence"] += 1
        out = self._validate_05(bad_seq0)
        self.assertFalse(out["passed"])
        self.assertIn("events[0].sequence must be 0", out["error"])

        # Decreasing boot_ms
        bad_boot = self._valid_05()
        bad_boot["suites"][0]["cases"][0]["events"][0]["boot_ms"] = 500
        out = self._validate_05(bad_boot)
        self.assertFalse(out["passed"])
        self.assertIn("non-monotonic event boot_ms", out["error"])

        # Event count disagrees with counts.remote_mutations
        ev_mismatch = self._valid_05()
        c0 = next(
            c for c in ev_mismatch["suites"][0]["cases"]
            if c["name"] == HARNESS.RECOVERY_CASE_NAME and c["seed"] == 1
        )
        c0["events"] = [e for e in c0["events"] if e["kind"] != "remote_committed"]
        for idx, e in enumerate(c0["events"]):
            e["sequence"] = idx
        out = self._validate_05(ev_mismatch)
        self.assertFalse(out["passed"])
        self.assertIn("remote_committed events (0) != counts.remote_mutations (1)", out["error"])

        # Top-level paid_budget_verified disagrees with per-case cost.paid_budget_verified
        pbv = self._valid_05()
        pbv["paid_budget_verified"] = True
        out = self._validate_05(pbv)
        self.assertFalse(out["passed"])
        self.assertIn("paid_budget_verified", out["error"])

    def test_fails_on_bool_int_output_type_confusion(self):
        # Direct recursive strict JSON equality checks
        self.assertFalse(HARNESS._strict_json_equal(1, True))
        self.assertFalse(HARNESS._strict_json_equal(True, 1))
        self.assertFalse(HARNESS._strict_json_equal(0, False))
        self.assertFalse(HARNESS._strict_json_equal(False, 0))
        self.assertFalse(HARNESS._strict_json_equal(0.0, 0))
        self.assertFalse(HARNESS._strict_json_equal([1], [True]))
        self.assertFalse(HARNESS._strict_json_equal({"a": 0}, {"a": False}))
        self.assertTrue(
            HARNESS._strict_json_equal(
                {"a": [True, 0, "x", None], "b": {"k": False}},
                {"a": [True, 0, "x", None], "b": {"k": False}},
            )
        )

        # Scenario 01: research_grounded expects bool True -> int 1 must FAIL
        int_for_bool = self._valid_01()
        for c in int_for_bool["suites"][0]["cases"]:
            if c["name"] == "grounded_parallel_research_with_all_three_tracks" and c["seed"] == 1:
                c["outputs"]["research_grounded"] = 1
        out = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(int_for_bool)),
            self.sc01,
            self.suite01,
            self.seeds,
            self.ir01,
        )
        self.assertFalse(out["passed"])
        self.assertIn("output 'research_grounded' mismatch", out["error"])

        # Scenario 01: blocker_count expects int 0 -> bool False must FAIL
        bool_for_int = self._valid_01()
        for c in bool_for_int["suites"][0]["cases"]:
            if c["name"] == "grounded_parallel_research_with_all_three_tracks" and c["seed"] == 1:
                c["outputs"]["blocker_count"] = False
        out = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(bool_for_int)),
            self.sc01,
            self.suite01,
            self.seeds,
            self.ir01,
        )
        self.assertFalse(out["passed"])
        self.assertIn("output 'blocker_count' mismatch", out["error"])

        # Nested object bool-as-int inside io_concurrency_report.some.blockers
        nested = self._valid_01()
        for c in nested["suites"][0]["cases"]:
            if c["name"] == "grounded_parallel_research_with_all_three_tracks" and c["seed"] == 1:
                c["outputs"]["io_concurrency_report"]["some"]["blockers"] = False
        out = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(nested)),
            self.sc01,
            self.suite01,
            self.seeds,
            self.ir01,
        )
        self.assertFalse(out["passed"])
        self.assertIn("output 'io_concurrency_report' mismatch", out["error"])

    def test_fails_cleanly_on_unhashable_file_or_reason_without_type_error(self):
        # Non-string / unhashable suites[0].file must fail cleanly, never raise TypeError
        for bad_file in (["05-dev-issue-to-pr.afl.sim.json"], {"bad": 1}, 42, None):
            with self.subTest(bad_file=bad_file):
                rep = self._valid_05()
                rep["suites"][0]["file"] = bad_file
                out = self._validate_05(rep)
                self.assertFalse(out["passed"])
                self.assertEqual(out["unique_passes"], 0)
                self.assertIn("suite file identity must be string", out["error"])

        # Unhashable case.reason must fail cleanly, never raise TypeError
        rep_reason = self._valid_05()
        rep_reason["suites"][0]["cases"][0]["reason"] = ["decide_expired"]
        out = self._validate_05(rep_reason)
        self.assertFalse(out["passed"])
        self.assertIn("invalid reason", out["error"])

        # Unhashable fixture expect.status / expect.reason must fail cleanly
        with tempfile.TemporaryDirectory() as tmp:
            suite_dir = Path(tmp) / "golden"
            _copy_writable_tree(GOLDEN_DIR, suite_dir)
            sim_path = suite_dir / self.sc01.sim
            data = json.loads(sim_path.read_text(encoding="utf-8"))
            data["cases"][0]["expect"]["status"] = ["succeeded"]
            sim_path.write_text(json.dumps(data), encoding="utf-8")
            suite, summary = HARNESS.load_expected_suite(suite_dir, self.sc01, seeds=8)
            self.assertIsNone(suite)
            self.assertFalse(summary["passed"])
            self.assertIn("invalid expect.status", summary["error"])

    def test_fails_on_unexpected_non_null_error_code_on_succeeded_case(self):
        rep = self._valid_05()
        for c in rep["suites"][0]["cases"]:
            if c["name"] == HARNESS.RECOVERY_CASE_NAME and c["seed"] == 1:
                c["error_code"] = "E0999"
        out = self._validate_05(rep)
        self.assertFalse(out["passed"])
        self.assertIn("unexpected non-null error_code", out["error"])


class SubprocessCLITests(unittest.TestCase):
    def test_usr_bin_true_negative_control_fails_closed_offline(self):
        true_bin = shutil.which("true") or "/usr/bin/true"
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "neg.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    true_bin,
                    "--seeds",
                    "10",
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertTrue(proc.stderr.isascii(), "stderr must be pure ASCII JSON")
            stderr_doc = HARNESS.parse_json_strict(proc.stderr, "stderr")
            self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
            self.assertIsInstance(stderr_doc["errors"], list)
            self.assertGreaterEqual(len(stderr_doc["errors"]), 1)
            out_raw = out_file.read_text(encoding="ascii")
            self.assertTrue(proc.stdout.isascii(), "stdout must be pure ASCII JSON")
            report = HARNESS.parse_json_strict(out_raw, "out-report")
            self.assertEqual(HARNESS.parse_json_strict(proc.stdout, "stdout-report"), report)
            self.assertFalse(report["passed"])
            self.assertFalse(report["af_version_ok"])
            self.assertEqual(report["host"], "<redacted>")
            self.assertEqual(report["actual_total_unique_passes"], 0)
            self.assertEqual(len(report["scenarios"]), 5)
            for sc in report["scenarios"]:
                self.assertFalse(sc["passed"])
                self.assertFalse(sc["check"]["passed"])
                self.assertFalse(sc["compile"]["passed"])
                self.assertFalse(sc["scaffold_mocks"]["passed"])
                self.assertFalse(sc["simulation"]["passed"])
                self.assertIn("empty JSON output", sc["simulation"]["error"])

    def test_usr_bin_true_negative_control_fails_closed_live_probe(self):
        true_bin = shutil.which("true") or "/usr/bin/true"
        proc = subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                str(SCRIPT),
                "--mode",
                "live-admission-probe",
                "--af-bin",
                true_bin,
                "--redact",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertTrue(proc.stdout.isascii(), "stdout must be pure ASCII JSON")
        self.assertTrue(proc.stderr.isascii(), "stderr must be pure ASCII JSON")
        report = HARNESS.parse_json_strict(proc.stdout, "stdout-report")
        stderr_doc = HARNESS.parse_json_strict(proc.stderr, "stderr-report")
        self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
        self.assertIsInstance(stderr_doc["errors"], list)
        self.assertFalse(report["passed"])
        self.assertFalse(report["trust_dev_init"]["ok"])
        joined_errs = "\n".join(stderr_doc["errors"])
        self.assertIn("trust_dev_init:", joined_errs)
        self.assertIn("01-parallel-research.lock:", joined_errs)
        self.assertIn("01-parallel-research.pin:", joined_errs)

    def test_valid_fake_af_passes_all_five_suites_at_100_seeds(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            out_file = Path(tmp) / "pos.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(fake_af),
                    "--seeds",
                    "100",
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            report = json.loads(out_file.read_text(encoding="utf-8"))
            self.assertTrue(report["passed"])
            self.assertEqual(report["host"], "<redacted>")
            self.assertEqual(report["actual_total_unique_passes"], 1100)
            self.assertEqual(
                report["summary"]["unique_passes_by_scenario"],
                {
                    "01-parallel-research": 300,
                    "02-stateful-investigation": 100,
                    "03-step-value-audit": 200,
                    "04-pr-review-gate": 200,
                    "05-dev-issue-to-pr": 300,
                },
            )
            self.assertEqual(
                report["summary"]["recovery_seed_8"],
                {
                    "effect_calls": 19,
                    "remote_mutations": 1,
                    "receipts_consumed": 1,
                    "agent_attempts": 7,
                    "fault_reconciliations": 1,
                },
            )
            sc05 = next(s for s in report["scenarios"] if s["id"] == "05-dev-issue-to-pr")
            self.assertEqual(sc05["simulation"]["denial_escalation_cases_checked"], 200)
            self.assertEqual(sc05["simulation"]["denial_escalation_writes"], 0)

    def test_cli_rejects_nonpositive_seeds(self):
        proc = subprocess.run(
            [
                sys.executable,
                "-I",
                "-B",
                str(SCRIPT),
                "--af-bin",
                "/usr/bin/true",
                "--seeds",
                "0",
            ],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertTrue(proc.stdout.isascii() and proc.stderr.isascii())
        stdout_doc = HARNESS.parse_json_strict(proc.stdout, "stdout")
        stderr_doc = HARNESS.parse_json_strict(proc.stderr, "stderr")
        self.assertFalse(stdout_doc["passed"])
        self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
        self.assertIn("--seeds must be >= 1", proc.stderr)

    def test_fake_af_single_step_nonzero_exit_fails_whole_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            wrapper = Path(tmp) / "failing-af"
            wrapper.write_text(
                f"""#!{sys.executable}
import os, subprocess, sys
args = sys.argv[1:]
fail_step = os.environ.get("FAIL_STEP")
if fail_step == "check" and args[:3] == ["lang", "check", "04-pr-review-gate.afl"]:
    print("simulated check failure", file=sys.stderr)
    sys.exit(1)
if fail_step == "compile" and args[:3] == ["lang", "compile", "05-dev-issue-to-pr.afl"]:
    print("simulated compile failure", file=sys.stderr)
    sys.exit(1)
if fail_step == "scaffold" and args[:3] == ["lang", "test", "02-stateful-investigation.afl"] and "--scaffold-mocks" in args:
    print("simulated scaffold failure", file=sys.stderr)
    sys.exit(2)
if fail_step == "simulate" and args[:3] == ["lang", "test", "03-step-value-audit.afl.sim.json"]:
    print("simulated test failure", file=sys.stderr)
    sys.exit(2)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                encoding="utf-8",
            )
            wrapper.chmod(0o755)

            for step, expected_sc, expected_field in [
                ("check", "04-pr-review-gate", "check"),
                ("compile", "05-dev-issue-to-pr", "compile"),
                ("scaffold", "02-stateful-investigation", "scaffold_mocks"),
                ("simulate", "03-step-value-audit", "simulation"),
            ]:
                with self.subTest(step=step):
                    env = dict(os.environ, FAIL_STEP=step)
                    proc = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--af-bin",
                            str(wrapper),
                            "--seeds",
                            "8",
                        ],
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 1, proc.stderr)
                    report = json.loads(proc.stdout)
                    self.assertFalse(report["passed"])
                    target = next(s for s in report["scenarios"] if s["id"] == expected_sc)
                    self.assertFalse(target["passed"])
                    self.assertFalse(target[expected_field]["passed"])
                    self.assertNotEqual(target[expected_field]["exit_code"], 0)

    def test_unhashable_suite_file_in_subprocess_still_writes_out_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            wrapper = Path(tmp) / "bad-file-af"
            wrapper.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and args[:2] == ["lang", "test"] and "--json" in args and args[2].startswith("05-"):
    payload = json.loads(proc.stdout)
    payload["suites"][0]["file"] = ["not", "a", "string"]
    print(json.dumps(payload))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            wrapper.chmod(0o755)
            out_file = Path(tmp) / "bad-file-report.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(wrapper),
                    "--seeds",
                    "8",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr)
            self.assertNotIn("Traceback", proc.stderr)
            self.assertTrue(out_file.is_file(), "expected --out report to be written")
            report = json.loads(out_file.read_text(encoding="utf-8"))
            self.assertFalse(report["passed"])
            sc05 = next(s for s in report["scenarios"] if s["id"] == "05-dev-issue-to-pr")
            self.assertFalse(sc05["simulation"]["passed"])
            self.assertIn("suite file identity must be string", sc05["simulation"]["error"])

    def test_redact_recursively_scrubs_paths_in_json_errors_and_stderr(self):
        # Unit check on recursive helper: values AND dict keys, including collision preservation
        redacted = HARNESS.redact_value(
            {
                "err": "failed reading '/Users/alice/secret/a.afl' and /home/bob/private/b.json",
                "nested": [{"msg": "see /Users/carol/work/dir; also /home/dave"}],
                "/home/alice/private": 1,
                "/home/bob/private": 2,
                "/Users/carol/private": {"/Users/dave/leaf": "/home/erin/val"},
                "$HOME/private (2)": 99,
            }
        )
        self.assertEqual(
            redacted["err"],
            "failed reading '$HOME/secret/a.afl' and $HOME/private/b.json",
        )
        self.assertEqual(
            redacted["nested"][0]["msg"],
            "see $HOME/work/dir; also $HOME",
        )
        self.assertEqual(redacted["$HOME/private"], 1)
        self.assertEqual(redacted["$HOME/private (2)"], 2)
        self.assertEqual(redacted["$HOME/private (3)"], {"$HOME/leaf": "$HOME/val"})
        self.assertEqual(redacted["$HOME/private (2) (2)"], 99)
        encoded = json.dumps(redacted)
        for leaked in ("/home/alice", "/home/bob", "/Users/carol", "/Users/dave", "/home/erin"):
            self.assertNotIn(leaked, encoded)

        # End-to-end subprocess check: stderr error strings and JSON report must not leak /Users/ or /home/
        with tempfile.TemporaryDirectory() as tmp:
            leaky_af = Path(tmp) / "leaky-af"
            leaky_af.write_text(
                f"""#!{sys.executable}
import sys
args = sys.argv[1:]
if args == ["--version"]:
    print("af 0.16.0-leaky")
    sys.exit(0)
print("fatal: cannot open /Users/alice/private-repo/secret.afl or /home/bob/keys/tok.json", file=sys.stderr)
sys.exit(1)
""",
                encoding="utf-8",
            )
            leaky_af.chmod(0o755)
            out_file = Path(tmp) / "redacted.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(leaky_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            raw_out_file = out_file.read_text(encoding="utf-8")
            for stream_name, text in [
                ("--out", raw_out_file),
                ("stdout", proc.stdout),
                ("stderr", proc.stderr),
            ]:
                self.assertTrue(text.isascii(), f"expected pure ASCII JSON in {stream_name}")
                HARNESS.parse_json_strict(text, stream_name)
                self.assertNotIn("/Users/alice", text, f"leaked macOS user path in {stream_name}")
                self.assertNotIn("/home/bob", text, f"leaked Linux user path in {stream_name}")
                self.assertIn("$HOME/private-repo/secret.afl", text, f"expected redacted path in {stream_name}")
            report = HARNESS.parse_json_strict(raw_out_file, "--out")
            self.assertEqual(report["host"], "<redacted>")

    def test_cli_refuses_retired_compile_schema_flag(self):
        for retired_schema in ("afl/compilation@5", "afl/compilation@6", "afl/compilation@7"):
            with self.subTest(retired_schema=retired_schema):
                proc = subprocess.run(
                    [
                        sys.executable,
                        "-I",
                        "-B",
                        str(SCRIPT),
                        "--af-bin",
                        "/usr/bin/true",
                        "--compile-schema",
                        retired_schema,
                    ],
                    capture_output=True,
                    text=True,
                    timeout=15,
                    check=False,
                )
                self.assertEqual(proc.returncode, 2)
                self.assertTrue(proc.stdout.isascii() and proc.stderr.isascii())
                stdout_doc = HARNESS.parse_json_strict(proc.stdout, "stdout")
                stderr_doc = HARNESS.parse_json_strict(proc.stderr, "stderr")
                self.assertFalse(stdout_doc["passed"])
                self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
                self.assertIn("afl/compilation@8", proc.stderr)
                self.assertIn("refused", proc.stderr)

    def test_live_admission_probe_rejects_empty_json_objects_and_missing_artifacts(self):
        # Fake binary emitting `af 1` for --version and `{}` for every other command MUST FAIL CLOSED.
        with tempfile.TemporaryDirectory() as tmp:
            stub_af = Path(tmp) / "empty-json-af"
            stub_af.write_text(
                f"""#!{sys.executable}
import sys
if sys.argv[1:] == ["--version"]:
    print("af 1")
else:
    print("{{}}")
sys.exit(0)
""",
                encoding="utf-8",
            )
            stub_af.chmod(0o755)
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(stub_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 1, proc.stderr)
            report = json.loads(proc.stdout)
            self.assertFalse(report["passed"])
            self.assertFalse(report["trust_dev_init"]["ok"])
            self.assertIn("keys mismatch", report["trust_dev_init"]["error"])
            self.assertEqual(len(report["probes"]), 2)
            for probe in report["probes"]:
                self.assertFalse(probe["lock_ok"])
                self.assertIn("keys mismatch", probe["lock_error"])
                self.assertFalse(probe["admitted"])
                self.assertIn("prerequisite", probe["error"])

    def test_live_admission_probe_passes_with_typed_artifacts_and_fails_on_bad_pin(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(fake_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            report = json.loads(proc.stdout)
            self.assertTrue(report["passed"], report)
            self.assertTrue(report["trust_dev_init"]["ok"])
            self.assertIsNotNone(report["trust_dev_init"]["trust_document_digest"])
            self.assertEqual(len(report["probes"]), 2)
            for probe in report["probes"]:
                self.assertTrue(probe["lock_ok"])
                self.assertTrue(probe["admitted"])
                self.assertIsNotNone(probe["closure_digest"])
                self.assertIsNotNone(probe["pin_digest"])

            # Now mutate fake_af so `pin` prints wrong schema, publication_pin, or bad state -> MUST FAIL.
            for mode, needle in [
                ("empty_pin", "unexpected top-level keys"),
                ("wrong_pin_schema", "afl/pin@1"),
                ("missing_persisted_pin", "expected regular file"),
                ("tampered_persisted_pin", "persisted state digest"),
                ("empty_publication_pin", "publication_pin is invalid for unsafe-local probe"),
            ]:
                with self.subTest(mode=mode):
                    bad_af = Path(tmp) / f"bad-pin-{mode}"
                    bad_af.write_text(
                        f"""#!{sys.executable}
import hashlib, json, os, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and args[:2] == ["lang", "pin"]:
    data = json.loads(proc.stdout)
    pin_hex = data["pin_digest"].removeprefix("sha256:")
    pin_file = Path(os.environ["XDG_STATE_HOME"]) / "afl" / f"pin-{{pin_hex}}"
    if {mode!r} == "empty_pin":
        print("{{}}")
        sys.exit(0)
    if {mode!r} == "wrong_pin_schema":
        data["pin"]["schema"] = "afl/pin@2"
        print(json.dumps(data))
        sys.exit(0)
    if {mode!r} == "missing_persisted_pin":
        pin_file.unlink()
    if {mode!r} == "tampered_persisted_pin":
        pin_file.write_text("{{\\"tampered\\": true}}", encoding="utf-8")
    if {mode!r} == "empty_publication_pin":
        empty_bytes = b"{{}}"
        empty_digest = "sha256:" + hashlib.sha256(empty_bytes).hexdigest()
        empty_file = Path(os.environ["XDG_STATE_HOME"]) / "afl" / f"pin-{{empty_digest.removeprefix('sha256:')}}"
        empty_file.write_bytes(empty_bytes)
        data["pin_digest"] = empty_digest
        data["publication_pin"] = {{}}
        print(json.dumps(data))
        sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                        encoding="utf-8",
                    )
                    bad_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "live-admission-probe",
                            "--af-bin",
                            str(bad_af),
                            "--redact",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    rep = json.loads(res.stdout)
                    self.assertFalse(rep["passed"])
                    self.assertTrue(rep["trust_dev_init"]["ok"])
                    self.assertTrue(all(p["lock_ok"] and not p["admitted"] for p in rep["probes"]))
                    self.assertIn(needle, rep["probes"][0]["error"])

    def test_live_admission_probe_rejects_incomplete_trust_artifacts(self):
        # Unit negative controls for validate_trust_dev_init_output:
        # empty [anchor], anchor missing quorums, schema-only embedded afl-trust/1,
        # and unknown signer in signatures.
        full_valid, _ = _make_valid_dev_trust_toml()
        cases = [
            (
                "empty_anchor",
                'schema = "afl/unsafe-local-trust@1"\n'
                'trust = ' + json.dumps('schema = "afl-trust/1"\n') + '\n'
                '[anchor]\n',
                "anchor keys mismatch",
            ),
            (
                "anchor_missing_quorums",
                'schema = "afl/unsafe-local-trust@1"\n'
                'trust = ' + json.dumps('schema = "afl-trust/1"\nserial = 1\n') + '\n'
                '[anchor]\nminimum_serial = 1\n',
                "anchor keys mismatch",
            ),
            (
                "schema_only_embedded_trust",
                full_valid.split("trust = ", 1)[0]
                + 'trust = '
                + json.dumps('schema = "afl-trust/1"\n')
                + '\n\n[anchor]'
                + full_valid.split("\n[anchor]", 1)[1],
                "embedded afl-trust/1 keys mismatch",
            ),
            (
                "unknown_signature_signer",
                full_valid.replace(
                    'signer = \\"local-dev\\"',
                    'signer = \\"rogue-signer\\"',
                    1,
                ),
                "not in anchor quorum keys",
            ),
        ]
        for label, body, needle in cases:
            with self.subTest(case=label):
                self.assertNotEqual(body, full_valid, f"{label} mutation was a no-op")
                with tempfile.TemporaryDirectory() as tmp:
                    tf = Path(tmp) / "dev-trust.toml"
                    tf.write_text(body, encoding="utf-8")
                    ok, err, doc_digest, trust_digest = HARNESS.validate_trust_dev_init_output(
                        _make_cmd_result(json.dumps({"trust": str(tf)})), tf
                    )
                    self.assertFalse(ok, f"{label} should have failed")
                    self.assertIsNone(doc_digest)
                    self.assertIsNone(trust_digest)
                    self.assertIn(needle, err or "")

        # Subprocess end-to-end check: empty anchor + schema-only trust fails whole live probe.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            bad_trust_af = Path(tmp) / "bad-trust-af"
            bad_trust_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
if len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text(
        'schema = "afl/unsafe-local-trust@1"\\n'
        'trust = "schema = \\\\\\"afl-trust/1\\\\\\"\\\\n"\\n'
        '[anchor]\\n',
        encoding="utf-8",
    )
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                encoding="utf-8",
            )
            bad_trust_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(bad_trust_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertFalse(rep["trust_dev_init"]["ok"])
            self.assertIn("anchor keys mismatch", rep["trust_dev_init"]["error"])
            self.assertTrue(all(not p["admitted"] for p in rep["probes"]))

    def test_live_admission_probe_rejects_fabricated_or_invalid_lock_closure_digest(self):
        # Both stdout and afl.lock agree on an arbitrary SHA-256 digest that is NOT the closure digest -> MUST FAIL.
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "work"
            work_dir.mkdir()
            src_digest = HARNESS.sha256_bytes(b"afl 1\n")
            closure, _ = _make_valid_lock_closure(src_digest)
            fabricated = "sha256:" + "b" * 64
            (work_dir / "afl.lock").write_text(
                json.dumps(
                    {
                        "schema": "afl-lock/1",
                        "closure": closure,
                        "closure_digest": fabricated,
                    },
                    indent=2,
                ),
                encoding="utf-8",
            )
            ok, err, digest = HARNESS.validate_pkg_lock_output(
                _make_cmd_result(json.dumps({"lock": "./afl.lock", "closure_digest": fabricated})),
                work_dir,
                src_digest,
            )
            self.assertFalse(ok)
            self.assertIsNone(digest)
            self.assertIn("recomputed closure digest", err or "")

            # Also reject closure with fewer than 7 packages even if closure_digest matches its hash.
            short_closure = {**closure, "packages": closure["packages"][:2]}
            short_encoded = json.dumps(short_closure, separators=(",", ":"), ensure_ascii=False)
            short_digest = HARNESS.sha256_bytes(f"afl-lock/1\n{short_encoded}".encode("utf-8"))
            (work_dir / "afl.lock").write_text(
                json.dumps(
                    {
                        "schema": "afl-lock/1",
                        "closure": short_closure,
                        "closure_digest": short_digest,
                    },
                    indent=2,
                ),
                encoding="utf-8",
            )
            ok2, err2, _ = HARNESS.validate_pkg_lock_output(
                _make_cmd_result(json.dumps({"lock": "./afl.lock", "closure_digest": short_digest})),
                work_dir,
                src_digest,
            )
            self.assertFalse(ok2)
            self.assertIn("at least 7 entries", err2 or "")

        # Subprocess end-to-end check: pkg lock and pin both repeat the same fabricated closure_digest -> MUST FAIL.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            bad_lock_af = Path(tmp) / "bad-lock-af"
            bad_lock_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and args[:3] == ["lang", "pkg", "lock"]:
    fake_digest = "sha256:" + "c" * 64
    lock_path = Path.cwd() / "afl.lock"
    doc = json.loads(lock_path.read_text(encoding="utf-8"))
    doc["closure_digest"] = fake_digest
    lock_path.write_text(json.dumps(doc, indent=2) + "\\n", encoding="utf-8")
    print(json.dumps({{"lock": "./afl.lock", "closure_digest": fake_digest}}))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            bad_lock_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(bad_lock_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertTrue(rep["trust_dev_init"]["ok"])
            self.assertTrue(all(not p["lock_ok"] and not p["admitted"] for p in rep["probes"]))
            self.assertIn("recomputed closure digest", rep["probes"][0]["lock_error"])

    def test_live_admission_probe_cryptographically_verifies_ed25519_trust_proofs(self):
        # 1. RFC 8032 Section 7.1 Test Vector 1 (empty message).
        rfc_seed = bytes.fromhex(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
        )
        rfc_pub_hex = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        rfc_sig_hex = (
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        )
        pub_str, sig_str = _ed25519_sign(rfc_seed, b"")
        self.assertEqual(pub_str, "ed25519:" + rfc_pub_hex)
        expected_sig_str = "ed25519:" + base64.urlsafe_b64encode(
            bytes.fromhex(rfc_sig_hex)
        ).rstrip(b"=").decode("ascii")
        self.assertEqual(sig_str, expected_sig_str)
        self.assertTrue(HARNESS._ed_verify_strict(pub_str, sig_str, b""))
        self.assertFalse(HARNESS._ed_verify_strict(pub_str, sig_str, b"tampered"))

        # 2. Positive full DevTrust including packages, identity/payee directories, delegates, grants.
        full_opt_toml, expected_trust_digest = _make_valid_dev_trust_toml(
            omit_empty_packages=True,
            extra_body={
                "packages": {
                    "@af/git": {
                        "allowed_ops": ["open_pr", "read_files"],
                        "allowed_effect_classes": ["read_only", "reconcilable_mutation"],
                        "protected_paths": [".github/**"],
                        "max_output_trust": "VerifiedOp",
                        "allowed_attestations": ["observation"],
                    }
                },
                "identity_directory": {"github:alice": "principal:afl-local-dev"},
                "payee_directory": {"acct:dev": "principal:afl-local-dev"},
                "requester_delegates": {"principal:afl-local-dev": ["principal:afl-local-dev"]},
                "grants": {
                    "local_dev": {
                        "notify_grant": {
                            "authority_group": "local_dev",
                            "allowed_ops": ["send"],
                            "max_sends": 3,
                            "scope_keys": ["repo"],
                        }
                    }
                },
            },
            extra_inner_toml=(
                '\n[packages."@af/git"]\n'
                'allowed_ops = ["read_files", "open_pr"]\n'
                'allowed_effect_classes = ["reconcilable_mutation", "read_only"]\n'
                'protected_paths = [".github/**"]\n'
                'max_output_trust = "VerifiedOp"\n'
                'allowed_attestations = ["observation"]\n\n'
                '[identity_directory]\n'
                '"github:alice" = "principal:afl-local-dev"\n\n'
                '[payee_directory]\n'
                '"acct:dev" = "principal:afl-local-dev"\n\n'
                '[requester_delegates]\n'
                '"principal:afl-local-dev" = ["principal:afl-local-dev"]\n\n'
                '[grants.local_dev.notify_grant]\n'
                'authority_group = "local_dev"\n'
                'allowed_ops = ["send"]\n'
                'max_sends = 3\n'
                'scope_keys = ["repo"]\n'
            ),
        )
        with tempfile.TemporaryDirectory() as tmp:
            tf = Path(tmp) / "dev-trust.toml"
            tf.write_text(full_opt_toml, encoding="utf-8")
            ok, err, doc_digest, trust_digest = HARNESS.validate_trust_dev_init_output(
                _make_cmd_result(json.dumps({"trust": str(tf)})), tf
            )
            self.assertTrue(ok, err)
            self.assertIsNone(err)
            self.assertEqual(doc_digest, HARNESS.sha256_bytes(full_opt_toml.encode("utf-8")))
            self.assertEqual(trust_digest, expected_trust_digest)

        # 3. Negative controls: forged 86-char sig, flipped sig bit, altered signed body, weak pubkey, expired.
        valid_toml, _ = _make_valid_dev_trust_toml()
        parsed_doc = tomllib.loads(valid_toml)
        real_inner = parsed_doc["trust"]
        real_sig = tomllib.loads(real_inner)["root_signatures"][0]["signature"]
        # Flip one base64url char in the first 32 bytes (R) while keeping valid 86-char base64url length.
        sig_bytes = bytearray(base64.urlsafe_b64decode(real_sig[8:] + "=="))
        sig_bytes[0] ^= 0x01
        flipped_sig = "ed25519:" + base64.urlsafe_b64encode(bytes(sig_bytes)).rstrip(b"=").decode("ascii")
        zero_sig = "ed25519:" + "A" * 86
        weak_pubkey = "ed25519:01" + "00" * 31  # Edwards identity point (order 1, weak)

        def _rewrap(mutated_inner: str, anchor_override: str | None = None) -> str:
            anchor_section = anchor_override or valid_toml.split("\n[anchor]", 1)[1]
            return (
                'schema = "afl/unsafe-local-trust@1"\n'
                f"trust = {json.dumps(mutated_inner)}\n\n"
                f"[anchor]{anchor_section}"
            )

        neg_cases = [
            (
                "all_zero_86char_sig",
                _rewrap(real_inner.replace(real_sig, zero_sig)),
                "signature verification failed",
            ),
            (
                "flipped_valid_sig",
                _rewrap(real_inner.replace(real_sig, flipped_sig, 1)),
                "signature verification failed",
            ),
            (
                "altered_serial_after_signing",
                _rewrap(real_inner.replace("serial = 1", "serial = 2", 1)),
                "signature verification failed",
            ),
            (
                "altered_allowed_ops_after_signing",
                _rewrap(
                    real_inner.replace(
                        'allowed_ops = ["structural"]',
                        'allowed_ops = ["structural", "open_pr"]',
                        1,
                    )
                ),
                "signature verification failed",
            ),
            (
                "weak_small_order_pubkey",
                valid_toml.replace(
                    tomllib.loads(real_inner)["principals"]["principal:afl-local-dev"]["pubkey"],
                    weak_pubkey,
                ),
                "weak small-order",
            ),
            (
                "expired_trust_document",
                _rewrap(real_inner.replace("2100-01-01T00:00:00Z", "2020-01-01T00:00:00Z", 1)),
                "expired",
            ),
        ]
        for label, mutated_toml, needle in neg_cases:
            with self.subTest(case=label):
                self.assertNotEqual(mutated_toml, valid_toml, f"{label} mutation was a no-op")
                with tempfile.TemporaryDirectory() as tmp:
                    tf = Path(tmp) / "dev-trust.toml"
                    tf.write_text(mutated_toml, encoding="utf-8")
                    ok, err, doc_d, trust_d = HARNESS.validate_trust_dev_init_output(
                        _make_cmd_result(json.dumps({"trust": str(tf)})), tf
                    )
                    self.assertFalse(ok, f"{label} should have failed")
                    self.assertIsNone(doc_d)
                    self.assertIsNone(trust_d)
                    self.assertIn(needle, err or "")

        # 4. End-to-end subprocess check: forged 86-char signature fails the entire live probe.
        forged_toml = _rewrap(real_inner.replace(real_sig, flipped_sig))
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            bad_sig_af = Path(tmp) / "bad-sig-af"
            bad_sig_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
if len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text({forged_toml!r}, encoding="utf-8")
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                encoding="utf-8",
            )
            bad_sig_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(bad_sig_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertFalse(rep["trust_dev_init"]["ok"])
            self.assertIn("signature verification failed", rep["trust_dev_init"]["error"])
            self.assertTrue(all(not p["admitted"] for p in rep["probes"]))

    def test_live_admission_probe_rejects_malformed_package_policy_and_optional_maps(self):
        base_toml, _ = _make_valid_dev_trust_toml()
        base_doc = tomllib.loads(base_toml)
        base_inner = base_doc["trust"]
        anchor_tail = base_toml.split("\n[anchor]", 1)[1]

        def _with_inner_patch(old: str, new: str) -> str:
            self.assertIn(old, base_inner)
            patched = base_inner.replace(old, new, 1)
            return (
                'schema = "afl/unsafe-local-trust@1"\n'
                f"trust = {json.dumps(patched)}\n\n"
                f"[anchor]{anchor_tail}"
            )

        def _with_appended(extra: str) -> str:
            patched = base_inner + "\n" + extra
            return (
                'schema = "afl/unsafe-local-trust@1"\n'
                f"trust = {json.dumps(patched)}\n\n"
                f"[anchor]{anchor_tail}"
            )

        cases = [
            (
                "pkg_allowed_ops_int",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = 1\nallowed_effect_classes = ["read_only"]\n',
                ),
                "allowed_ops must be list",
            ),
            (
                "pkg_allowed_ops_bool",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = true\nallowed_effect_classes = ["read_only"]\n',
                ),
                "allowed_ops must be list",
            ),
            (
                "pkg_effect_class_unknown",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = ["read_files"]\nallowed_effect_classes = ["unknown"]\n',
                ),
                "allowed_effect_classes must be list of valid EffectClass",
            ),
            (
                "pkg_effect_class_int",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = ["read_files"]\nallowed_effect_classes = 1\n',
                ),
                "allowed_effect_classes must be list of valid EffectClass",
            ),
            (
                "pkg_max_output_trust_invalid",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = ["read_files"]\n'
                    'allowed_effect_classes = ["read_only"]\nmax_output_trust = "BogusLevel"\n',
                ),
                "max_output_trust must be one of",
            ),
            (
                "pkg_protected_paths_bad_glob",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = ["read_files"]\n'
                    'allowed_effect_classes = ["read_only"]\nprotected_paths = ["[unclosed"]\n',
                ),
                "unclosed character class",
            ),
            (
                "pkg_allowed_attestations_non_string",
                _with_inner_patch(
                    "packages = {}\n",
                    '[packages."@af/git"]\nallowed_ops = ["read_files"]\n'
                    'allowed_effect_classes = ["read_only"]\nallowed_attestations = [1]\n',
                ),
                "allowed_attestations must be list",
            ),
            (
                "identity_directory_non_string",
                _with_appended('[identity_directory]\n"github:alice" = 123\n'),
                "identity_directory['github:alice'] must reference a declared principal",
            ),
            (
                "identity_directory_unknown_principal",
                _with_appended('[identity_directory]\n"github:alice" = "principal:ghost"\n'),
                "identity_directory['github:alice'] must reference a declared principal",
            ),
            (
                "payee_directory_non_string",
                _with_appended('[payee_directory]\n"acct:1" = true\n'),
                "payee_directory['acct:1'] must reference a declared principal",
            ),
            (
                "requester_delegates_empty_list",
                _with_appended('[requester_delegates]\n"principal:afl-local-dev" = []\n'),
                "must be non-empty list",
            ),
            (
                "requester_delegates_unknown_key",
                _with_appended('[requester_delegates]\n"principal:unknown" = ["principal:afl-local-dev"]\n'),
                "must reference a declared principal",
            ),
            (
                "grants_negative_max_sends",
                _with_appended(
                    '[grants.local_dev.g1]\nauthority_group = "local_dev"\n'
                    'allowed_ops = ["send"]\nmax_sends = -1\n'
                ),
                "max_sends must be non-negative integer",
            ),
            (
                "grants_bool_max_sends",
                _with_appended(
                    '[grants.local_dev.g1]\nauthority_group = "local_dev"\n'
                    'allowed_ops = ["send"]\nmax_sends = true\n'
                ),
                "max_sends must be non-negative integer",
            ),
            (
                "grants_invalid_allowed_ops",
                _with_appended(
                    '[grants.local_dev.g1]\nauthority_group = "local_dev"\n'
                    'allowed_ops = 1\nmax_sends = 1\n'
                ),
                "allowed_ops must be list",
            ),
            (
                "grants_unknown_key",
                _with_appended(
                    '[grants.local_dev.g1]\nauthority_group = "local_dev"\n'
                    'allowed_ops = ["send"]\nmax_sends = 1\nextra_field = "nope"\n'
                ),
                "keys mismatch",
            ),
        ]
        for label, bad_toml, needle in cases:
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    tf = Path(tmp) / "dev-trust.toml"
                    tf.write_text(bad_toml, encoding="utf-8")
                    ok, err, doc_d, trust_d = HARNESS.validate_trust_dev_init_output(
                        _make_cmd_result(json.dumps({"trust": str(tf)})), tf
                    )
                    self.assertFalse(ok, f"{label} should have failed")
                    self.assertIsNone(doc_d)
                    self.assertIsNone(trust_d)
                    self.assertIn(needle, err or "")

        # End-to-end subprocess check with malformed PackagePolicy (`allowed_ops = 1`, `allowed_effect_classes = ["unknown"]`).
        malformed_pkg_toml = _with_inner_patch(
            "packages = {}\n",
            '[packages."@af/git"]\nallowed_ops = 1\nallowed_effect_classes = ["unknown"]\n',
        )
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            bad_pkg_af = Path(tmp) / "bad-pkg-af"
            bad_pkg_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
if len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text({malformed_pkg_toml!r}, encoding="utf-8")
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                encoding="utf-8",
            )
            bad_pkg_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "live-admission-probe",
                    "--af-bin",
                    str(bad_pkg_af),
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertFalse(rep["trust_dev_init"]["ok"])
            self.assertIn("allowed_ops must be list", rep["trust_dev_init"]["error"])
            self.assertTrue(all(not p["admitted"] for p in rep["probes"]))

    def test_trailing_newline_in_digest_and_anchored_tokens_fails_closed(self):
        good_digest = "sha256:" + "a" * 64
        nl_digest = good_digest + "\n"
        self.assertTrue(HARNESS._is_sha256_digest(good_digest))
        self.assertFalse(HARNESS._is_sha256_digest(nl_digest))
        self.assertIsNone(HARNESS.DECIMAL_USD_RE.fullmatch("1.25\n"))
        self.assertIsNone(HARNESS.PACKAGE_SELECTOR_RE.fullmatch("@af/git@1\n"))
        self.assertIsNone(HARNESS.ED25519_PUBKEY_RE.fullmatch("ed25519:" + "a" * 64 + "\n"))
        self.assertIsNone(HARNESS.ED25519_SIG_RE.fullmatch("ed25519:" + "A" * 86 + "\n"))
        self.assertIsNone(HARNESS.PRINCIPAL_RE.fullmatch("principal:afl-local-dev\n"))
        self.assertIsNone(HARNESS.IDENTIFIER_RE.fullmatch("local_dev\n"))

        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 2)
        self.assertIsNotNone(exp_suite)
        closure, closure_digest = _make_valid_lock_closure(exp_suite.workflow_sha256)

        # 1. Compile output with trailing newline in ir_digest MUST FAIL.
        valid_ir_nl, _ = _make_valid_identity_ir(sc.afl)
        valid_ir_nl["ir_digest"] = nl_digest
        comp_payload = {
            "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
            "ir": valid_ir_nl,
            "source_map": {
                "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                "source_digest": exp_suite.workflow_sha256,
                "ir_digest": nl_digest,
                "spans": {},
            },
            "source": exp_suite.workflow_source,
            "closure": closure,
            "package_files": {},
            "closure_digest": closure_digest,
        }
        comp_res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(comp_payload)), exp_suite
        )
        self.assertFalse(comp_res["passed"])
        self.assertIn("ir_digest", comp_res["error"] or "")

        # 2. Scaffold-mocks output with trailing newline in ir_digest MUST FAIL.
        scaf_res = HARNESS.validate_scaffold_mocks_output(
            _make_cmd_result(json.dumps([{"source": sc.afl, "ir_digest": nl_digest, "mocks": {}}])),
            sc,
            expected_ir_digest=nl_digest,
        )
        self.assertFalse(scaf_res["passed"])
        self.assertIn("ir_digest", scaf_res["error"] or "")

        # 3. Simulation report with trailing newline in ir_digest MUST FAIL even if matching.
        sim_rep = _make_sim_report(sc, exp_suite, seeds=2, ir_digest=nl_digest)
        sim_res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(sim_rep)), sc, exp_suite, seeds=2, expected_ir_digest=nl_digest
        )
        self.assertFalse(sim_res["passed"])
        self.assertIn("ir_digest", sim_res["error"] or "")

        # 4. pkg lock with trailing newline in closure_digest MUST FAIL.
        with tempfile.TemporaryDirectory() as tmp:
            wdir = Path(tmp)
            (wdir / "afl.lock").write_text(
                json.dumps(
                    {
                        "schema": "afl-lock/1",
                        "closure": closure,
                        "closure_digest": closure_digest + "\n",
                    }
                ),
                encoding="utf-8",
            )
            lock_ok, lock_err, _ = HARNESS.validate_pkg_lock_output(
                _make_cmd_result(json.dumps({"lock": "./afl.lock", "closure_digest": closure_digest + "\n"})),
                wdir,
                exp_suite.workflow_sha256,
            )
            self.assertFalse(lock_ok)
            self.assertIn("invalid closure_digest", lock_err or "")

        # 5. pin with trailing newline in pin_digest or pin.ir_digest MUST FAIL.
        with tempfile.TemporaryDirectory() as tmp:
            wdir = Path(tmp) / "work"
            sdir = Path(tmp) / "state"
            wdir.mkdir()
            sdir.mkdir(mode=0o700)
            tf = Path(tmp) / "dev-trust.toml"
            tf.write_text("dummy", encoding="utf-8")
            (wdir / sc.afl).write_text(exp_suite.workflow_source, encoding="utf-8")
            (wdir / "afl.env.toml").write_text("env = 1\n", encoding="utf-8")
            (wdir / sc.policy).write_text("policy = 1\n", encoding="utf-8")
            env_d = HARNESS.sha256_bytes(b"env = 1\n")
            pol_d = HARNESS.sha256_bytes(b"policy = 1\n")
            tdoc_d = HARNESS.sha256_bytes(b"dummy")
            pin_body = {
                "schema": HARNESS.EXPECTED_PIN_SCHEMA,
                "source": str((wdir / sc.afl).resolve()),
                "env": str((wdir / "afl.env.toml").resolve()),
                "trust": str(tf.resolve()),
                "policy": str((wdir / sc.policy).resolve()),
                "source_digest": exp_suite.workflow_sha256,
                "ir_digest": nl_digest,
                "closure_digest": closure_digest,
                "environment_digest": env_d,
                "trust_digest": good_digest,
                "trust_document_digest": tdoc_d,
                "policy_digest": pol_d,
            }
            pin_bytes = json.dumps(pin_body, separators=(",", ":")).encode("utf-8")
            p_digest = HARNESS.sha256_bytes(pin_bytes)
            (sdir / "afl").mkdir(mode=0o700)
            (sdir / "afl" / f"pin-{p_digest.removeprefix('sha256:')}").write_bytes(pin_bytes)
            pin_ok1, pin_err1, _ = HARNESS.validate_pin_output(
                _make_cmd_result(json.dumps({"pin_digest": p_digest + "\n", "pin": pin_body})),
                sc,
                wdir,
                tf,
                sdir,
                expected_source_digest=exp_suite.workflow_sha256,
                expected_env_digest=env_d,
                expected_policy_digest=pol_d,
                expected_trust_document_digest=tdoc_d,
                expected_trust_digest=good_digest,
                expected_closure_digest=closure_digest,
            )
            self.assertFalse(pin_ok1)
            self.assertIn("invalid pin_digest", pin_err1 or "")
            pin_ok2, pin_err2, _ = HARNESS.validate_pin_output(
                _make_cmd_result(json.dumps({"pin_digest": p_digest, "pin": pin_body})),
                sc,
                wdir,
                tf,
                sdir,
                expected_source_digest=exp_suite.workflow_sha256,
                expected_env_digest=env_d,
                expected_policy_digest=pol_d,
                expected_trust_document_digest=tdoc_d,
                expected_trust_digest=good_digest,
                expected_closure_digest=closure_digest,
            )
            self.assertFalse(pin_ok2)
            self.assertIn("invalid pin.ir_digest", pin_err2 or "")

        # 6. End-to-end subprocess offline check: compile, scaffold, and test all repeat trailing-\n ir_digest -> MUST FAIL.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            nl_af = Path(tmp) / "nl-digest-af"
            nl_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and len(args) >= 2 and args[0] == "lang":
    if args[1] == "compile":
        d = json.loads(proc.stdout)
        d["ir"]["ir_digest"] += "\\n"
        d["source_map"]["ir_digest"] += "\\n"
        print(json.dumps(d))
        sys.exit(0)
    if args[1] == "test" and "--scaffold-mocks" in args:
        arr = json.loads(proc.stdout)
        arr[0]["ir_digest"] += "\\n"
        print(json.dumps(arr))
        sys.exit(0)
    if args[1] == "test":
        d = json.loads(proc.stdout)
        d["suites"][0]["ir_digest"] += "\\n"
        print(json.dumps(d))
        sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            nl_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(nl_af),
                    "--seeds",
                    "2",
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertTrue(all(not s["passed"] for s in rep["scenarios"]))
            self.assertIn("ir_digest", rep["scenarios"][0]["compile"]["error"] or "")

    def test_live_admission_probe_rejects_invalid_glob_ranges_in_signed_trust(self):
        # Direct unit checks on _validate_glob_pattern faithfully mirroring globset 0.4.18
        # (GlobBuilder::new(pat).literal_separator(true).backslash_escape(false).build()).
        for valid_pat in (
            "",
            "[a\u0000]",
            "foo\u0000bar",
            "[\u0000-a]",
            ".github/**",
            "crates/{foo,bar}/[a-z]*.rs",
            "[]]",
            "[!]]",
            "[^]]",
            "[-a]",
            "[-a-z]",
            "[a-]",
            "[a-z-]",
            "[-]",
            "[!-]",
            "[!-0]",
            "[--0]",
            "[---]",
            "[!a-z]",
            "[^a-z]",
            "[]-a]",
            "[0-9-a]",
            "[a-z-~]",
            "foo\\",
            "foo\\\\",
        ):
            with self.subTest(valid_glob=valid_pat):
                self.assertEqual(HARNESS._validate_glob_pattern(valid_pat, "test"), valid_pat)

        for bad_pat, needle in (
            ("[a-z-0]", "invalid descending character range [a-0]"),
            ("[a-z-A]", "invalid descending character range [a-A]"),
            ("[z-a]", "invalid descending character range [z-a]"),
            ("[9-0]", "invalid descending character range [9-0]"),
            ("[!z-a]", "invalid descending character range [z-a]"),
            ("[a--]", "invalid descending character range [a--]"),
            ("[]-Z]", "invalid descending character range []-Z]"),
            ("[a-\u0000]", "invalid descending character range [a-\x00]"),
            ("\ud800", "invalid protected path pattern"),
            ("[]", "unclosed character class"),
            ("[!]", "unclosed character class"),
            ("[^]", "unclosed character class"),
            ("[unclosed", "unclosed character class"),
            ("{[z-a],foo}", "invalid descending character range [z-a]"),
            ("{[a-z-0],foo}", "invalid descending character range [a-0]"),
            ("\\[z-a]", "invalid descending character range [z-a]"),
            ("{a,b", "unclosed brace alternation"),
            ("a,b}", "unmatched '}'"),
        ):
            with self.subTest(invalid_glob=bad_pat):
                with self.assertRaisesRegex(ValueError, re.escape(needle)):
                    HARNESS._validate_glob_pattern(bad_pat, "test")

        # Properly Ed25519-signed DevTrust with valid globset 0.4.18 patterns "" and "[a\u0000]"
        # MUST be accepted (matching crates/afl-ir/src/trust.rs::path_glob).
        signed_empty_and_nul_toml, expected_en_digest = _make_valid_dev_trust_toml(
            omit_empty_packages=True,
            extra_body={
                "packages": {
                    "@af/git": {
                        "allowed_ops": ["open_pr"],
                        "allowed_effect_classes": ["reconcilable_mutation"],
                        "protected_paths": ["", "[a\u0000]"],
                        "max_output_trust": None,
                        "allowed_attestations": [],
                    }
                }
            },
            extra_inner_toml=(
                '\n[packages."@af/git"]\n'
                'allowed_ops = ["open_pr"]\n'
                'allowed_effect_classes = ["reconcilable_mutation"]\n'
                'protected_paths = ["", "[a\\u0000]"]\n'
            ),
        )
        with tempfile.TemporaryDirectory() as tmp:
            tf = Path(tmp) / "dev-trust-empty-nul.toml"
            tf.write_text(signed_empty_and_nul_toml, encoding="utf-8")
            ok_en, err_en, _, trust_d_en = HARNESS.validate_trust_dev_init_output(
                _make_cmd_result(json.dumps({"trust": str(tf)})), tf
            )
            self.assertTrue(ok_en, err_en)
            self.assertEqual(trust_d_en, expected_en_digest)

        # Properly Ed25519-signed DevTrust documents containing [z-a] AND [a-z-0] in
        # package.protected_paths and workflow.protected_paths MUST fail closed.
        signed_bad_pkg_toml, _ = _make_valid_dev_trust_toml(
            omit_empty_packages=True,
            extra_body={
                "packages": {
                    "@af/git": {
                        "allowed_ops": ["open_pr"],
                        "allowed_effect_classes": ["reconcilable_mutation"],
                        "protected_paths": ["[z-a]"],
                        "max_output_trust": None,
                        "allowed_attestations": [],
                    }
                }
            },
            extra_inner_toml=(
                '\n[packages."@af/git"]\n'
                'allowed_ops = ["open_pr"]\n'
                'allowed_effect_classes = ["reconcilable_mutation"]\n'
                'protected_paths = ["[z-a]"]\n'
            ),
        )
        signed_chained_range_pkg_toml, _ = _make_valid_dev_trust_toml(
            omit_empty_packages=True,
            extra_body={
                "packages": {
                    "@af/git": {
                        "allowed_ops": ["open_pr"],
                        "allowed_effect_classes": ["reconcilable_mutation"],
                        "protected_paths": ["[a-z-0]"],
                        "max_output_trust": None,
                        "allowed_attestations": [],
                    }
                }
            },
            extra_inner_toml=(
                '\n[packages."@af/git"]\n'
                'allowed_ops = ["open_pr"]\n'
                'allowed_effect_classes = ["reconcilable_mutation"]\n'
                'protected_paths = ["[a-z-0]"]\n'
            ),
        )
        # Properly Ed25519-signed DevTrust with [z-a] in workflow.protected_paths (with protected_group).
        pub_bytes, _, _ = _ed25519_pubkey_from_seed(TEST_ED25519_SEED)
        pub_str = "ed25519:" + pub_bytes.hex()
        wf_bad_body = {
            "schema": "afl-trust/1",
            "serial": 1,
            "expires_at": "2100-01-01T00:00:00Z",
            "principals": {"principal:afl-local-dev": {"pubkey": pub_str}},
            "owners": {"local_dev": ["principal:afl-local-dev"]},
            "workflows": {
                "local_dev": {
                    "repositories": ["local/dev"],
                    "allowed_ops": ["structural"],
                    "allow_self_approval": True,
                    "sole_operator": "principal:afl-local-dev",
                    "quorum_group": "local_dev",
                    "minimum_quorum": 1,
                    "required_groups": [],
                    "all_of_groups": [],
                    "protected_group": "local_dev",
                    "protected_paths": ["[z-a]"],
                }
            },
            "packages": {},
            "identity_directory": {},
            "payee_directory": {},
            "requester_delegates": {},
        }
        _, wf_bad_sig = _ed25519_sign(
            TEST_ED25519_SEED, HARNESS._canonical_json_bytes(wf_bad_body)
        )
        wf_bad_inner = (
            'schema = "afl-trust/1"\n'
            'serial = 1\n'
            'expires_at = "2100-01-01T00:00:00Z"\n'
            'packages = {}\n\n'
            '[[root_signatures]]\n'
            'signer = "local-dev"\n'
            f'signature = "{wf_bad_sig}"\n\n'
            '[[policy_admin_signatures]]\n'
            'signer = "local-dev"\n'
            f'signature = "{wf_bad_sig}"\n\n'
            '[principals."principal:afl-local-dev"]\n'
            f'pubkey = "{pub_str}"\n\n'
            '[owners]\n'
            'local_dev = ["principal:afl-local-dev"]\n\n'
            '[workflows.local_dev]\n'
            'repositories = ["local/dev"]\n'
            'allowed_ops = ["structural"]\n'
            'allow_self_approval = true\n'
            'sole_operator = "principal:afl-local-dev"\n'
            'quorum_group = "local_dev"\n'
            'minimum_quorum = 1\n'
            'required_groups = []\n'
            'protected_group = "local_dev"\n'
            'protected_paths = ["[z-a]"]\n'
        )
        signed_bad_wf_toml = (
            'schema = "afl/unsafe-local-trust@1"\n'
            f"trust = {json.dumps(wf_bad_inner)}\n\n"
            "[anchor]\nminimum_serial = 1\n\n"
            "[anchor.roots]\nthreshold = 1\n\n"
            f'[anchor.roots.keys]\nlocal-dev = "{pub_str}"\n\n'
            "[anchor.policy_admins]\nthreshold = 1\n\n"
            f'[anchor.policy_admins.keys]\nlocal-dev = "{pub_str}"\n'
        )

        for label, signed_toml, expected_err in (
            (
                "signed_package_descending_glob",
                signed_bad_pkg_toml,
                "invalid descending character range [z-a]",
            ),
            (
                "signed_package_globset_chained_range",
                signed_chained_range_pkg_toml,
                "invalid descending character range [a-0]",
            ),
            (
                "signed_workflow_descending_glob",
                signed_bad_wf_toml,
                "invalid descending character range [z-a]",
            ),
        ):
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    bad_glob_af = Path(tmp) / "bad-glob-af"
                    bad_glob_af.write_text(
                        f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
if len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text({signed_toml!r}, encoding="utf-8")
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                        encoding="utf-8",
                    )
                    bad_glob_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "live-admission-probe",
                            "--af-bin",
                            str(bad_glob_af),
                            "--redact",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    rep = json.loads(res.stdout)
                    self.assertFalse(rep["passed"])
                    self.assertFalse(rep["trust_dev_init"]["ok"])
                    self.assertIn(expected_err, rep["trust_dev_init"]["error"])
                    self.assertTrue(all(not p["admitted"] for p in rep["probes"]))

    def test_compile_and_offline_run_reject_fabricated_or_abbreviated_ir_digest(self):
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 2)
        self.assertIsNotNone(exp_suite)
        closure, closure_digest = _make_valid_lock_closure(exp_suite.workflow_sha256)
        valid_ir, real_ir_digest = _make_valid_identity_ir(sc.afl)
        fabricated_digest = "sha256:" + "d" * 64
        self.assertNotEqual(fabricated_digest, real_ir_digest)

        def _wrap_compile(ir_obj: dict[str, Any], sm_ir_digest: str) -> dict[str, Any]:
            return {
                "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
                "ir": ir_obj,
                "source_map": {
                    "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                    "source_digest": exp_suite.workflow_sha256,
                    "ir_digest": sm_ir_digest,
                    "spans": {},
                },
                "source": exp_suite.workflow_source,
                "closure": closure,
                "package_files": {},
                "closure_digest": closure_digest,
            }

        # 1. Abbreviated IR containing only {"ir_digest": ...} MUST FAIL.
        abbr_res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_wrap_compile({"ir_digest": real_ir_digest}, real_ir_digest))),
            exp_suite,
        )
        self.assertFalse(abbr_res["passed"])
        self.assertIn("ir keys mismatch", abbr_res["error"] or "")

        # 2. Complete IR envelope with fabricated ir_digest matching source_map MUST FAIL.
        fab_ir = {**valid_ir, "ir_digest": fabricated_digest}
        fab_res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_wrap_compile(fab_ir, fabricated_digest))),
            exp_suite,
        )
        self.assertFalse(fab_res["passed"])
        self.assertIn("recomputed IR digest", fab_res["error"] or "")

        # 3. Unknown opcode MUST FAIL even if ir_digest is freshly recomputed over it.
        bad_op_ir = {
            **valid_ir,
            "ir_digest": "",
            "opcodes": [{"path": "x", "op": "bogus_op", "operands": {}}],
        }
        bad_op_ir["ir_digest"] = HARNESS.sha256_bytes(
            json.dumps(bad_op_ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        )
        bad_op_res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_wrap_compile(bad_op_ir, bad_op_ir["ir_digest"]))),
            exp_suite,
        )
        self.assertFalse(bad_op_res["passed"])
        self.assertIn("invalid ir.opcodes[0]", bad_op_res["error"] or "")

        # 4. End-to-end subprocess offline check: compile, source_map, scaffold, AND simulation
        # ALL agree on the same fabricated ir_digest -> MUST FAIL CLOSED.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            fab_af = Path(tmp) / "fab-ir-af"
            fab_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
fab = {fabricated_digest!r}
if proc.returncode == 0 and len(args) >= 2 and args[0] == "lang":
    if args[1] == "compile":
        d = json.loads(proc.stdout)
        d["ir"]["ir_digest"] = fab
        d["source_map"]["ir_digest"] = fab
        print(json.dumps(d))
        sys.exit(0)
    if args[1] == "test" and "--scaffold-mocks" in args:
        arr = json.loads(proc.stdout)
        arr[0]["ir_digest"] = fab
        print(json.dumps(arr))
        sys.exit(0)
    if args[1] == "test":
        d = json.loads(proc.stdout)
        d["suites"][0]["ir_digest"] = fab
        print(json.dumps(d))
        sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            fab_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(fab_af),
                    "--seeds",
                    "2",
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            rep = json.loads(res.stdout)
            self.assertFalse(rep["passed"])
            self.assertTrue(all(not s["passed"] for s in rep["scenarios"]))
            self.assertIn("recomputed IR digest", rep["scenarios"][0]["compile"]["error"] or "")

    def test_non_utf8_subprocess_output_fails_closed_and_writes_out_report(self):
        # 1. Direct unit check on run_cmd with invalid UTF-8 bytes on stdout and stderr (exit 0).
        with tempfile.TemporaryDirectory() as tmp:
            bad_out = Path(tmp) / "bad-stdout"
            bad_out.write_text(
                f"#!{sys.executable}\nimport sys\nsys.stdout.buffer.write(b'\\xff\\xfe\\xfd')\nsys.exit(0)\n",
                encoding="utf-8",
            )
            bad_out.chmod(0o755)
            r1 = HARNESS.run_cmd([str(bad_out)], Path(tmp))
            self.assertEqual(r1["exit_code"], 1)
            self.assertEqual(r1["raw_exit_code"], 0)
            self.assertIn("non-UTF-8 stdout", r1["decode_error"])
            self.assertIn("non-UTF-8 stdout", r1["stderr"])

            bad_err = Path(tmp) / "bad-stderr"
            bad_err.write_text(
                f"#!{sys.executable}\nimport sys\n"
                "sys.stdout.buffer.write(b'af 0.16.0\\n')\n"
                "sys.stderr.buffer.write(b'\\xff\\xfe\\xfd')\n"
                "sys.exit(0)\n",
                encoding="utf-8",
            )
            bad_err.chmod(0o755)
            r2 = HARNESS.run_cmd([str(bad_err)], Path(tmp))
            self.assertEqual(r2["exit_code"], 1)
            self.assertEqual(r2["raw_exit_code"], 0)
            self.assertIn("non-UTF-8 stderr", r2["decode_error"])

        # 2. End-to-end subprocess checks with --out: non-UTF-8 on stdout OR stderr exits 1,
        # never raises an uncaught traceback, and writes a valid JSON --out report.
        for mode in ("version_bad_stdout", "compile_bad_stdout", "check_bad_stderr"):
            with self.subTest(mode=mode):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    bad_af = Path(tmp) / f"bad-{mode}"
                    out_file = Path(tmp) / "report.json"
                    bad_af.write_text(
                        f"""#!{sys.executable}
import subprocess, sys
args = sys.argv[1:]
mode = {mode!r}
if mode == "version_bad_stdout" and args == ["--version"]:
    sys.stdout.buffer.write(b"af 0.16.0 \\xff\\xfe\\xfd\\n")
    sys.exit(0)
if mode == "compile_bad_stdout" and len(args) >= 2 and args[:2] == ["lang", "compile"]:
    sys.stdout.buffer.write(b"\\xff\\xfe\\xfd")
    sys.exit(0)
if mode == "check_bad_stderr" and len(args) >= 2 and args[:2] == ["lang", "check"]:
    proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True)
    sys.stdout.buffer.write(proc.stdout)
    sys.stderr.buffer.write(b"\\xff\\xfe\\xfd")
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                        encoding="utf-8",
                    )
                    bad_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--af-bin",
                            str(bad_af),
                            "--seeds",
                            "2",
                            "--redact",
                            "--out",
                            str(out_file),
                        ],
                        capture_output=True,
                        text=True,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertTrue(out_file.is_file(), f"--out not written for {mode}")
                    rep = json.loads(out_file.read_text(encoding="utf-8"))
                    self.assertFalse(rep["passed"])
                    raw_rep = json.dumps(rep)
                    self.assertIn("non-UTF-8", raw_rep)

    def test_offline_mode_verifies_trust_proofs_and_fails_on_tampered_sig_or_digest(self):
        # 1. Positive offline run validates trust proofs & canonical trust-preimage digest.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "offline",
                    "--af-bin",
                    str(fake_af),
                    "--seeds",
                    "1",
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            rep = json.loads(res.stdout)
            self.assertTrue(rep["passed"])
            self.assertTrue(rep["trust_verification"]["passed"])
            self.assertTrue(rep["summary"]["trust_verification_passed"])
            self.assertEqual(
                rep["trust_verification"]["trust_digest"],
                rep["trust_verification"]["preimage_digest"],
            )

        # 2. Offline negative controls: tampered signature, tampered trust-preimage digest,
        # malformed PackagePolicy, and signed [a-z-0] glob MUST ALL FAIL offline mode!
        valid_toml, _ = _make_valid_dev_trust_toml()
        real_inner = tomllib.loads(valid_toml)["trust"]
        real_sig = tomllib.loads(real_inner)["root_signatures"][0]["signature"]
        sig_bytes = bytearray(base64.urlsafe_b64decode(real_sig[8:] + "=="))
        sig_bytes[0] ^= 0x01
        flipped_sig = "ed25519:" + base64.urlsafe_b64encode(bytes(sig_bytes)).rstrip(b"=").decode("ascii")
        anchor_tail = valid_toml.split("\n[anchor]", 1)[1]
        tampered_sig_toml = (
            'schema = "afl/unsafe-local-trust@1"\n'
            f"trust = {json.dumps(real_inner.replace(real_sig, flipped_sig, 1))}\n\n"
            f"[anchor]{anchor_tail}"
        )
        signed_bad_glob_toml, _ = _make_valid_dev_trust_toml(
            omit_empty_packages=True,
            extra_body={
                "packages": {
                    "@af/git": {
                        "allowed_ops": ["open_pr"],
                        "allowed_effect_classes": ["reconcilable_mutation"],
                        "protected_paths": ["[a-z-0]"],
                        "max_output_trust": None,
                        "allowed_attestations": [],
                    }
                }
            },
            extra_inner_toml=(
                '\n[packages."@af/git"]\n'
                'allowed_ops = ["open_pr"]\n'
                'allowed_effect_classes = ["reconcilable_mutation"]\n'
                'protected_paths = ["[a-z-0]"]\n'
            ),
        )
        mutated_pkg_inner = real_inner.replace(
            "packages = {}\n",
            '[packages."@af/git"]\nallowed_ops = 1\nallowed_effect_classes = ["unknown"]\n',
            1,
        )
        self.assertNotEqual(mutated_pkg_inner, real_inner)
        bad_pkg_toml = (
            'schema = "afl/unsafe-local-trust@1"\n'
            f"trust = {json.dumps(mutated_pkg_inner)}\n\n"
            f"[anchor]{anchor_tail}"
        )

        for label, mode_name, override_toml, needle in (
            ("offline_tampered_ed25519_sig", "bad_trust", tampered_sig_toml, "signature verification failed"),
            ("offline_tampered_preimage_digest", "bad_preimage", "", "trust-preimage digest"),
            ("offline_signed_bad_glob_a_z_0", "bad_trust", signed_bad_glob_toml, "invalid descending character range [a-0]"),
            ("offline_malformed_package_policy", "bad_trust", bad_pkg_toml, "allowed_ops must be list"),
        ):
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    bad_af = Path(tmp) / f"af-{label}"
                    bad_af.write_text(
                        f"""#!{sys.executable}
import json, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
mode_name = {mode_name!r}
if mode_name == "bad_trust" and len(args) >= 4 and args[0] == "lang" and args[1] == "trust-dev-init":
    out_path = Path(args[args.index("--out") + 1])
    out_path.write_text({override_toml!r}, encoding="utf-8")
    print(json.dumps({{"trust": str(out_path)}}))
    sys.exit(0)
if mode_name == "bad_preimage" and len(args) >= 3 and args[0] == "lang" and args[1] == "trust-preimage":
    sys.stdout.write('{{"tampered":"preimage"}}')
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                        encoding="utf-8",
                    )
                    bad_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "offline",
                            "--af-bin",
                            str(bad_af),
                            "--seeds",
                            "1",
                            "--redact",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    rep = json.loads(res.stdout)
                    self.assertFalse(rep["passed"])
                    self.assertFalse(rep["trust_verification"]["passed"])
                    self.assertFalse(rep["summary"]["trust_verification_passed"])
                    self.assertIn(needle, rep["trust_verification"]["error"] or "")

    def test_short_seed_range_still_validates_recovery_seed_8_and_fails_closed(self):
        # 1. --seeds 1 MUST still run and validate recovery seed 8 on 05-dev-issue-to-pr.
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "offline",
                    "--af-bin",
                    str(fake_af),
                    "--seeds",
                    "1",
                    "--redact",
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            rep = json.loads(res.stdout)
            self.assertTrue(rep["passed"])
            self.assertEqual(rep["summary"]["total_unique_passes"], 11)
            self.assertEqual(
                rep["summary"]["recovery_seed_8"],
                {
                    "effect_calls": 19,
                    "remote_mutations": 1,
                    "receipts_consumed": 1,
                    "agent_attempts": 7,
                    "fault_reconciliations": 1,
                },
            )
            sc05 = [s for s in rep["scenarios"] if s["id"] == HARNESS.RECOVERY_SCENARIO_ID][0]
            self.assertTrue(sc05["recovery_seed_8_probe"]["passed"])
            self.assertEqual(sc05["recovery_seed_8_probe"]["seed_start"], 8)
            self.assertEqual(sc05["recovery_seed_8_probe"]["seed_end"], 8)

        # 2. Tampering with or failing the seed-8 recovery probe during --seeds 1 MUST FAIL CLOSED.
        for label, mode_name, needle in (
            ("seed8_zero_reconciliations", "zero_reconcile", "1 reconciliation"),
            ("seed8_probe_nonzero_exit", "fail_probe", "missing required recovery"),
        ):
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    bad_af = Path(tmp) / f"af-{label}"
                    bad_af.write_text(
                        f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
mode_name = {mode_name!r}
is_seed8_probe = (
    len(args) >= 3
    and args[:2] == ["lang", "test"]
    and "--seed" in args
    and args[args.index("--seed") + 1] == "8..8"
)
if is_seed8_probe and mode_name == "fail_probe":
    sys.stderr.write("recovery probe failed\\n")
    sys.exit(2)
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if is_seed8_probe and mode_name == "zero_reconcile" and proc.returncode == 0:
    d = json.loads(proc.stdout)
    for c in d["suites"][0]["cases"]:
        if c["name"] == {HARNESS.RECOVERY_CASE_NAME!r} and c["seed"] == 8:
            c["counts"]["fault_reconciliations"] = 0
            c["events"] = [e for e in c["events"] if e["kind"] not in ("completion_lost", "reconcile_started", "remote_reconciled")]
    print(json.dumps(d))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                        encoding="utf-8",
                    )
                    bad_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-I",
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "offline",
                            "--af-bin",
                            str(bad_af),
                            "--seeds",
                            "1",
                            "--redact",
                        ],
                        capture_output=True,
                        text=True,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    rep = json.loads(res.stdout)
                    self.assertFalse(rep["passed"])
                    sc05 = [s for s in rep["scenarios"] if s["id"] == HARNESS.RECOVERY_SCENARIO_ID][0]
                    self.assertFalse(sc05["passed"])
                    self.assertFalse(sc05["recovery_seed_8_probe"]["passed"])
                    combined = json.dumps(rep)
                    self.assertIn(needle, combined)

    def test_escaped_surrogate_in_compiler_json_fails_closed_and_writes_out_report(self):
        # 1. parse_json_strict rejects unpaired UTF-16 surrogates in values & keys,
        # while accepting valid UTF-16 surrogate pairs (e.g., U+1F600 emoji).
        self.assertEqual(
            HARNESS.parse_json_strict('{"emoji": "\\ud83d\\ude00"}', "valid-pair"),
            {"emoji": "\U0001f600"},
        )
        with self.assertRaisesRegex(ValueError, "unpaired UTF-16 surrogate"):
            HARNESS.parse_json_strict('{"bad": "\\ud800"}', "bad-val")
        with self.assertRaisesRegex(ValueError, "unpaired UTF-16 surrogate"):
            HARNESS.parse_json_strict('{"\\udfff": 1}', "bad-key")

        # 2. Direct call to validate_and_hash_identity_ir with raw lone surrogate raises ValueError (not UnicodeEncodeError).
        ir_obj, _ = _make_valid_identity_ir(HARNESS.SCENARIOS[0].afl)
        ir_obj["opcodes"] = [{"path": "outputs", "op": "outputs", "operands": {"bad": "\ud800"}}]
        with self.assertRaisesRegex(ValueError, "surrogate"):
            HARNESS.validate_and_hash_identity_ir(ir_obj, "compile")

        # 3. End-to-end subprocess negative control: fake af returns valid ASCII JSON on wire
        # containing escaped unpaired surrogate \ud800 inside an IR operand (exit 0).
        # Must exit 1, emit valid failure JSON on stdout AND write --out with zero traceback!
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            surrogate_af = Path(tmp) / "surrogate-compile-af"
            out_file = Path(tmp) / "report.json"
            surrogate_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and len(args) >= 2 and args[:2] == ["lang", "compile"]:
    d = json.loads(proc.stdout)
    d["ir"]["opcodes"] = [{{"path": "outputs", "op": "outputs", "operands": {{"bad": "__SURROGATE__"}}}}]
    raw = json.dumps(d).replace("__SURROGATE__", "\\\\ud800")
    sys.stdout.write(raw + "\\n")
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            surrogate_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "offline",
                    "--af-bin",
                    str(surrogate_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            self.assertNotIn("Traceback", res.stderr)
            self.assertNotIn("UnicodeEncodeError", res.stderr)
            self.assertTrue(out_file.is_file(), "--out report was not written")
            stdout_rep = json.loads(res.stdout)
            file_rep = json.loads(out_file.read_text(encoding="utf-8"))
            self.assertEqual(stdout_rep, file_rep)
            self.assertFalse(file_rep["passed"])
            self.assertTrue(all(not s["compile"]["passed"] for s in file_rep["scenarios"]))
            self.assertIn(
                "unpaired UTF-16 surrogate",
                file_rep["scenarios"][0]["compile"]["error"] or "",
            )

    def _make_verified_ascii_stdio_env(self) -> dict[str, str]:
        """Build a clean environment where Python (invoked without -I) genuinely uses ASCII stdio."""
        ascii_env = dict(os.environ)
        ascii_env.pop("PYTHONPATH", None)
        ascii_env.pop("PYTHONUTF8", None)
        ascii_env["PYTHONNOUSERSITE"] = "1"
        ascii_env["PYTHONIOENCODING"] = "ascii"
        ascii_env["LC_ALL"] = "C"
        probe = subprocess.run(
            [
                sys.executable,
                "-B",
                "-c",
                "import json, sys; print(json.dumps([sys.stdout.encoding, sys.stderr.encoding]))",
            ],
            capture_output=True,
            text=True,
            env=ascii_env,
            timeout=15,
            check=True,
        )
        self.assertEqual(
            json.loads(probe.stdout),
            ["ascii", "ascii"],
            "subprocess probe must actively use ASCII encoding for both stdout and stderr",
        )
        return ascii_env

    def test_ascii_io_encoding_handles_non_utf8_subprocess_output_without_unicode_error(self):
        # Under PYTHONIOENCODING=ascii (launched WITHOUT -I so PYTHONIOENCODING takes effect!),
        # non-UTF-8 subprocess output produces U+FFFD in captured stdout/stderr; main() must emit
        # valid pure-ASCII RFC 8259 JSON on stdout, --out, AND stderr without UnicodeEncodeError.
        ascii_env = self._make_verified_ascii_stdio_env()
        for mode in ("bad_stdout", "bad_stderr"):
            with self.subTest(mode=mode):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    bad_af = Path(tmp) / f"ascii-{mode}"
                    out_file = Path(tmp) / "report.json"
                    bad_af.write_text(
                        f"""#!{sys.executable}
import subprocess, sys
args = sys.argv[1:]
mode = {mode!r}
if mode == "bad_stdout" and len(args) >= 2 and args[:2] == ["lang", "compile"]:
    sys.stdout.buffer.write(b"\\xff\\xfe\\xfd")
    sys.exit(0)
if mode == "bad_stderr" and len(args) >= 2 and args[:2] == ["lang", "check"]:
    proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True)
    sys.stdout.buffer.write(proc.stdout)
    sys.stderr.buffer.write(b"bad-bytes:\\xff\\xfe\\xfd\\n")
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                        encoding="utf-8",
                    )
                    bad_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "offline",
                            "--af-bin",
                            str(bad_af),
                            "--seeds",
                            "1",
                            "--redact",
                            "--out",
                            str(out_file),
                        ],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertNotIn("UnicodeEncodeError", res.stderr)
                    # ALL THREE outputs (stdout, --out, and stderr) must be pure ASCII strict RFC 8259 JSON.
                    out_raw = out_file.read_text(encoding="ascii")
                    for stream_name, raw_text in (
                        ("stdout", res.stdout),
                        ("--out", out_raw),
                        ("stderr", res.stderr),
                    ):
                        self.assertTrue(raw_text.isascii(), f"{stream_name} must be pure ASCII")
                    stdout_rep = HARNESS.parse_json_strict(res.stdout, "stdout-report")
                    file_rep = HARNESS.parse_json_strict(out_raw, "file-report")
                    stderr_rep = HARNESS.parse_json_strict(res.stderr, "stderr-report")
                    self.assertEqual(stdout_rep, file_rep)
                    self.assertFalse(file_rep["passed"])
                    self.assertEqual(stderr_rep["error"], "golden e2e harness failed")
                    self.assertIsInstance(stderr_rep["errors"], list)
                    self.assertGreaterEqual(len(stderr_rep["errors"]), 1)
                    self.assertIn("non-UTF-8", json.dumps(file_rep))
                    self.assertIn("non-UTF-8", json.dumps(stderr_rep))
                    if mode == "bad_stderr":
                        # Prove U+FFFD actually flowed into both stdout report and stderr JSON as \\ufffd!
                        self.assertIn("\\ufffd", res.stdout)
                        self.assertIn("\\ufffd", res.stderr)
                        self.assertIn("\ufffd", "\n".join(stderr_rep["errors"]))

    def test_overflowing_json_float_1e400_rejected_and_emits_strict_rfc8259_report(self):
        # 1. parse_json_strict rejects overflowing non-finite floats (1e400, -1e400, 1e309),
        # while allowing normal finite IEEE-754 floats including -0.0.
        self.assertEqual(
            HARNESS.parse_json_strict('{"ok": 0.0, "neg0": -0.0, "v": -3.25}', "ok"),
            {"ok": 0.0, "neg0": -0.0, "v": -3.25},
        )
        for bad_json, needle in (
            ('{"seed_start": 1e400}', "non-finite JSON float literal"),
            ('{"seed_start": -1e400}', "non-finite JSON float literal"),
            ('{"seed_start": 1e309}', "non-finite JSON float literal"),
        ):
            with self.subTest(raw=bad_json):
                with self.assertRaisesRegex(ValueError, needle):
                    HARNESS.parse_json_strict(bad_json, "test")

        # 2. _sanitize_report_value guarantees non-finite floats can never emit Infinity/NaN.
        sanitized = HARNESS._sanitize_report_value(
            {"a": float("inf"), "b": [float("-inf"), float("nan")]}
        )
        dumped = json.dumps(sanitized, ensure_ascii=True, allow_nan=False)
        self.assertNotIn("Infinity", dumped)
        self.assertNotIn("NaN", dumped)

        # 3. End-to-end subprocess check: af lang test emits {"seed_start": 1e400, ...} under
        # genuine PYTHONIOENCODING=ascii (no -I) -> fails closed and stdout, --out, AND stderr
        # ALL parse as pure-ASCII strict RFC 8259 JSON!
        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            inf_af = Path(tmp) / "inf-sim-af"
            out_file = Path(tmp) / "report.json"
            inf_af.write_text(
                f"""#!{sys.executable}
import subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and len(args) >= 3 and args[:2] == ["lang", "test"] and "--scaffold-mocks" not in args:
    sys.stdout.write(proc.stdout.replace('"seed_start": 1', '"seed_start": 1e400', 1))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            inf_af.chmod(0o755)
            res = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "offline",
                    "--af-bin",
                    str(inf_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=60,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stderr)
            self.assertNotIn("Traceback", res.stderr)
            self.assertTrue(out_file.is_file())
            out_raw = out_file.read_text(encoding="ascii")
            for stream_name, raw_text in (
                ("stdout", res.stdout),
                ("--out", out_raw),
                ("stderr", res.stderr),
            ):
                self.assertTrue(raw_text.isascii(), f"{stream_name} must be pure ASCII")
                self.assertNotIn("Infinity", raw_text)
                self.assertNotIn("NaN", raw_text)
            stdout_rep = HARNESS.parse_json_strict(res.stdout, "stdout-strict")
            file_rep = HARNESS.parse_json_strict(out_raw, "file-strict")
            stderr_rep = HARNESS.parse_json_strict(res.stderr, "stderr-strict")
            self.assertEqual(stdout_rep, file_rep)
            self.assertFalse(file_rep["passed"])
            self.assertEqual(stderr_rep["error"], "golden e2e harness failed")
            self.assertIsInstance(stderr_rep["errors"], list)
            self.assertIn(
                "non-finite JSON float literal",
                file_rep["scenarios"][0]["simulation"]["error"] or "",
            )

    def test_u64_max_seeds_short_cases_fails_closed_without_oom(self):
        # Round-8 regression: --seeds 18446744073709551615 (u64::MAX) with empty or short cases
        # must NEVER materialize range(1, u64::MAX + 1); it must validate completeness in
        # O(|observed_cases|) time & memory and emit bounded missing-pair diagnostics!
        u64_max = (1 << 64) - 1  # 18446744073709551615
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, u64_max)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        expected_total = len(exp_suite.cases) * u64_max

        # 1a. Direct validate_simulation_report with empty cases (even with spoofed passed==expected_total)
        empty_rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        empty_rep["seed_end"] = u64_max
        empty_rep["passed"] = expected_total
        empty_rep["suites"][0]["cases"] = []
        t0 = time.monotonic()
        res_empty = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(empty_rep)), sc, exp_suite, u64_max, valid_ir_digest
        )
        elapsed_empty = time.monotonic() - t0
        self.assertLess(elapsed_empty, 1.0, f"expected O(|cases|) validation, took {elapsed_empty:.3f}s")
        self.assertFalse(res_empty["passed"])
        self.assertEqual(res_empty["expected_unique_passes"], expected_total)
        self.assertEqual(res_empty["unique_passes"], 0)
        self.assertEqual(res_empty["missing_pairs"], expected_total)
        self.assertIn(f"missing {expected_total} expected", res_empty["error"] or "")

        # 1b. Direct validate_simulation_report with short cases (only seed=1 returned)
        short_rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        short_rep["seed_end"] = u64_max
        short_rep["passed"] = expected_total
        t1 = time.monotonic()
        res_short = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(short_rep)), sc, exp_suite, u64_max, valid_ir_digest
        )
        elapsed_short = time.monotonic() - t1
        self.assertLess(elapsed_short, 1.0, f"expected O(|cases|) validation, took {elapsed_short:.3f}s")
        self.assertFalse(res_short["passed"])
        self.assertEqual(res_short["unique_passes"], len(exp_suite.cases))
        self.assertEqual(res_short["missing_pairs"], expected_total - len(exp_suite.cases))
        first_case = sorted(c.name for c in exp_suite.cases)[0]
        self.assertIn(f"{sc.sim}:{first_case}@2", res_short["error"] or "")

        # 1c. Invalid expected seed ranges fail closed cleanly without allocating or raising.
        for bad_start, bad_end in ((0, 1), (5, 2), (1, u64_max + 1)):
            with self.subTest(seed_range=(bad_start, bad_end)):
                bad_rng = HARNESS.validate_simulation_report(
                    _make_cmd_result(json.dumps(short_rep)),
                    sc,
                    exp_suite,
                    bad_end,
                    valid_ir_digest,
                    seed_start=bad_start,
                    seed_end=bad_end,
                )
                self.assertFalse(bad_rng["passed"])
                self.assertIn("invalid expected seed range", bad_rng["error"] or "")

        # 2. End-to-end CLI check with --seeds 18446744073709551615 under verified ASCII stdio:
        # fake af returns valid envelope with seed_end=u64::MAX and empty cases=[] -> finishes fast,
        # exits 1, and emits valid pure-ASCII strict RFC 8259 JSON on stdout, --out, AND stderr!
        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            fake_af = Path(tmp) / "fake-af"
            _write_fake_af_script(fake_af)
            short_u64_af = Path(tmp) / "short-u64-af"
            out_file = Path(tmp) / "u64-report.json"
            short_u64_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
if len(args) >= 3 and args[:2] == ["lang", "test"] and "--scaffold-mocks" not in args:
    # Delegate with --seed 1..1 to build valid envelope, then rewrite seed_end=u64::MAX & empty cases.
    delegated = list(args)
    if "--seed" in delegated:
        s_idx = delegated.index("--seed") + 1
        delegated[s_idx] = "1..1"
    proc = subprocess.run([{str(fake_af)!r}, *delegated], capture_output=True, text=True)
    if proc.returncode != 0:
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr)
        sys.exit(proc.returncode)
    doc = json.loads(proc.stdout)
    doc["seed_end"] = {u64_max}
    doc["passed"] = 0
    doc["failed"] = 0
    doc["suites"][0]["cases"] = []
    sys.stdout.write(json.dumps(doc))
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                encoding="utf-8",
            )
            short_u64_af.chmod(0o755)
            t2 = time.monotonic()
            res = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--mode",
                    "offline",
                    "--af-bin",
                    str(short_u64_af),
                    "--seeds",
                    str(u64_max),
                    "--redact",
                    "--out",
                    str(out_file),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=30,
                check=False,
            )
            elapsed_cli = time.monotonic() - t2
            self.assertLess(elapsed_cli, 20.0, f"CLI --seeds u64::MAX took {elapsed_cli:.2f}s")
            self.assertEqual(res.returncode, 1, res.stderr)
            self.assertNotIn("Traceback", res.stderr)
            out_raw = out_file.read_text(encoding="ascii")
            for stream_name, raw_text in (
                ("stdout", res.stdout),
                ("--out", out_raw),
                ("stderr", res.stderr),
            ):
                self.assertTrue(raw_text.isascii(), f"{stream_name} must be pure ASCII")
            stdout_rep = HARNESS.parse_json_strict(res.stdout, "stdout-u64")
            file_rep = HARNESS.parse_json_strict(out_raw, "file-u64")
            stderr_rep = HARNESS.parse_json_strict(res.stderr, "stderr-u64")
            self.assertEqual(stdout_rep, file_rep)
            self.assertFalse(file_rep["passed"])
            self.assertEqual(file_rep["seeds"], u64_max)
            self.assertEqual(file_rep["scenarios"][0]["simulation"]["missing_pairs"], expected_total)
            self.assertEqual(stderr_rep["error"], "golden e2e harness failed")
            self.assertIsInstance(stderr_rep["errors"], list)
            self.assertTrue(any("missing" in e for e in stderr_rep["errors"]))

    def test_rust_u64_and_i64_integer_bounds_on_monitor_ir_and_simulation(self):
        u64_max = (1 << 64) - 1  # 18446744073709551615
        u64_over = 1 << 64       # 18446744073709551616
        i64_max = (1 << 63) - 1
        i64_min = -(1 << 63)

        def _make_monitor_ir(
            *,
            name: Any = "watch_pr",
            every_ms: Any = 1000,
            max_sends: Any = 1,
            expires_ms: Any = 60000,
        ) -> dict[str, Any]:
            ir = {
                "schema": "afl/ir@7",
                "afl_version": 1,
                "workflow_id": "golden_monitor_bounds",
                "ir_digest": "",
                "inputs": [],
                "outputs": [],
                "opcodes": [
                    {
                        "path": "watch",
                        "op": "monitor",
                        "operands": {
                            "name": name,
                            "mode": "on_diff",
                            "every_ms": every_ms,
                            "max_events": 10,
                            "max_events_upper": 10,
                            "max_polls": 10,
                            "max_polls_upper": 10,
                            "watch": {},
                            "event_binding": "ev",
                            "handler_path": "handle",
                            "until": None,
                            "until_uses_event": False,
                            "on_exhaust": "done",
                            "grant": {
                                "name": "notify",
                                "authority": "owners",
                                "scope": {},
                                "targets": ["chan"],
                                "max_sends": max_sends,
                                "expires_ms": expires_ms,
                            },
                        },
                    }
                ],
                "edges": [],
                "opt_mode": "none",
            }
            encoded = json.dumps(ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
            ir["ir_digest"] = HARNESS.sha256_bytes(encoded)
            return ir

        # 1. Exact u64::MAX (2**64 - 1) on every_ms, grant.max_sends, grant.expires_ms MUST PASS.
        ok_ir = _make_monitor_ir(every_ms=u64_max, max_sends=u64_max, expires_ms=u64_max)
        self.assertEqual(
            HARNESS.validate_and_hash_identity_ir(ok_ir, "compile"),
            ok_ir["ir_digest"],
        )

        # 2. u64::MAX + 1 (18446744073709551616) MUST FAIL even with a matching recomputed ir_digest!
        for label, kwargs, needle in (
            ("every_ms_u64_overflow", {"every_ms": u64_over}, "invalid monitor every_ms"),
            ("grant_max_sends_u64_overflow", {"max_sends": u64_over}, "invalid monitor grant max_sends"),
            ("grant_expires_ms_u64_overflow", {"expires_ms": u64_over}, "invalid monitor grant expires_ms"),
            ("monitor_name_non_string", {"name": 123}, "monitor name must be a string"),
        ):
            with self.subTest(case=label):
                bad_ir = _make_monitor_ir(**kwargs)
                with self.assertRaisesRegex(ValueError, needle):
                    HARNESS.validate_and_hash_identity_ir(bad_ir, "compile")

        # 3. source_map.spans location usize/u64 overflow MUST FAIL in validate_compile_output.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        closure, closure_digest = _make_valid_lock_closure(exp_suite.workflow_sha256)
        valid_ir, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        bad_span_payload = {
            "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
            "ir": valid_ir,
            "source_map": {
                "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                "source_digest": exp_suite.workflow_sha256,
                "ir_digest": valid_ir_digest,
                "spans": {
                    "$0": {
                        "file": sc.afl,
                        "line": u64_over,
                        "col": 1,
                        "byte_start": 0,
                        "byte_end": 10,
                    }
                },
            },
            "source": exp_suite.workflow_source,
            "closure": closure,
            "package_files": {},
            "closure_digest": closure_digest,
        }
        span_res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(bad_span_payload)), exp_suite
        )
        self.assertFalse(span_res["passed"])
        self.assertIn("invalid source_map.spans", span_res["error"] or "")

        # 4. Simulation report u64 (boot_ms, active_ms, counts, event.boot_ms) and i64 (utc_ms) bounds.
        base_rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        # Valid i64 min/max & u64 max pass.
        edge_ok = copy.deepcopy(base_rep)
        edge_ok["suites"][0]["cases"][0]["utc_ms"] = i64_max
        edge_ok["suites"][0]["cases"][0]["boot_ms"] = u64_max
        edge_ok["suites"][0]["cases"][0]["active_ms"] = u64_max
        edge_ok["suites"][0]["cases"][0]["counts"]["effect_calls"] = u64_max
        res_edge_ok = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(edge_ok)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertTrue(res_edge_ok["passed"], res_edge_ok)

        edge_min = copy.deepcopy(base_rep)
        edge_min["suites"][0]["cases"][0]["utc_ms"] = i64_min
        res_edge_min = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(edge_min)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertTrue(res_edge_min["passed"], res_edge_min)

        for label, mutator, needle in (
            ("boot_ms_u64_overflow", lambda c: c.__setitem__("boot_ms", u64_over), "invalid boot_ms"),
            ("active_ms_u64_overflow", lambda c: c.__setitem__("active_ms", u64_over), "invalid active_ms"),
            ("quorum_u64_overflow", lambda c: c.__setitem__("valid_quorum_count", u64_over), "invalid valid_quorum_count"),
            ("utc_ms_i64_max_overflow", lambda c: c.__setitem__("utc_ms", i64_max + 1), "invalid utc_ms"),
            ("utc_ms_i64_min_underflow", lambda c: c.__setitem__("utc_ms", i64_min - 1), "invalid utc_ms"),
            ("counts_u64_overflow", lambda c: c["counts"].__setitem__("effect_calls", u64_over), "invalid counts"),
            ("event_boot_u64_overflow", lambda c: c["events"][0].__setitem__("boot_ms", u64_over), "boot_ms invalid"),
        ):
            with self.subTest(case=label):
                bad_rep = copy.deepcopy(base_rep)
                mutator(bad_rep["suites"][0]["cases"][0])
                out = HARNESS.validate_simulation_report(
                    _make_cmd_result(json.dumps(bad_rep)), sc, exp_suite, 1, valid_ir_digest
                )
                self.assertFalse(out["passed"], out)
                self.assertIn(needle, out["error"] or "")

        # 5. run_offline refuses seeds > u64::MAX.
        with self.assertRaisesRegex(ValueError, "u64"):
            HARNESS.run_offline("/usr/bin/true", GOLDEN_DIR, seeds=u64_over)

    def test_wrong_suite_file_many_pairs_uses_linear_top5_sampling_without_full_sort(self):
        # Round-9 regression: when a simulation report names the wrong suite file with N distinct
        # in-range (case, seed) pairs, validate_simulation_report must count all N unexpected
        # pairs and retain only the deterministic lexicographic top-5 sample in O(|observed_cases|)
        # time without sorting all N tuples.
        u64_max = (1 << 64) - 1
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 500)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        # Build 1,500 distinct in-range pairs (500 seeds x 3 cases) in reverse order under a wrong suite file.
        wrong_file = "wrong-suite.afl.sim.json"
        base_rep = _make_sim_report(sc, exp_suite, seeds=500, ir_digest=valid_ir_digest)
        base_rep["suites"][0]["file"] = wrong_file
        base_rep["suites"][0]["cases"].reverse()
        n_pairs = len(base_rep["suites"][0]["cases"])
        self.assertEqual(n_pairs, 1500)

        first_case = sorted(c.name for c in exp_suite.cases)[0]
        expected_top5 = ", ".join(f"{wrong_file}:{first_case}@{s}" for s in range(1, 6))

        real_sorted = sorted
        max_sorted_len = 0

        def _spy_sorted(iterable: Any, /, *args: Any, **kwargs: Any) -> list[Any]:
            nonlocal max_sorted_len
            materialized = list(iterable)
            if len(materialized) > max_sorted_len:
                max_sorted_len = len(materialized)
            return real_sorted(materialized, *args, **kwargs)

        for label, seeds_arg in (("seeds_500", 500), ("seeds_u64_max", u64_max)):
            with self.subTest(case=label):
                rep = copy.deepcopy(base_rep)
                rep["seed_end"] = seeds_arg
                raw_json = json.dumps(rep)
                max_sorted_len = 0
                t0 = time.monotonic()
                with mock.patch("builtins.sorted", side_effect=_spy_sorted):
                    res = HARNESS.validate_simulation_report(
                        _make_cmd_result(raw_json), sc, exp_suite, seeds_arg, valid_ir_digest
                    )
                elapsed = time.monotonic() - t0
                self.assertLess(elapsed, 2.0, f"expected linear-time validation, took {elapsed:.3f}s")
                self.assertLessEqual(
                    max_sorted_len,
                    20,
                    f"validate_simulation_report called sorted() on {max_sorted_len} items (expected no full sort of {n_pairs} unexpected pairs)",
                )
                self.assertFalse(res["passed"])
                self.assertEqual(res["unique_passes"], 0)
                self.assertEqual(res["missing_pairs"], len(exp_suite.cases) * seeds_arg)
                unexpected_errs = [
                    e for e in res["errors"] if f"unexpected {n_pairs} (file, case, seed) pairs" in e
                ]
                self.assertEqual(len(unexpected_errs), 1, res["errors"])
                self.assertIn(f"(e.g. {expected_top5})", unexpected_errs[0])

    def test_duplicate_heavy_and_per_case_errors_stay_bounded_and_preserve_completeness_diagnostics(self):
        # Round-10 regression (Item 1): duplicate-heavy and per-case-error-heavy reports must
        # never emit unbounded diagnostics during scan or truncate aggregate completeness errors.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 100)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        # (a) 200 copies of one valid pair (199 duplicates) alongside missing pairs.
        rep_one = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        first_case_entry = rep_one["suites"][0]["cases"][0]
        rep_dup_heavy = copy.deepcopy(rep_one)
        rep_dup_heavy["seed_end"] = 100
        rep_dup_heavy["passed"] = len(exp_suite.cases) * 100
        rep_dup_heavy["suites"][0]["cases"] = [copy.deepcopy(first_case_entry) for _ in range(200)]

        res_dup = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep_dup_heavy)), sc, exp_suite, 100, valid_ir_digest
        )
        self.assertFalse(res_dup["passed"])
        self.assertEqual(res_dup["duplicate_pairs"], 199)
        self.assertEqual(res_dup["unique_passes"], 1)
        expected_missing = len(exp_suite.cases) * 100 - 1
        self.assertEqual(res_dup["missing_pairs"], expected_missing)
        self.assertLessEqual(len(res_dup["errors"]), 25)
        dup_msgs = [e for e in res_dup["errors"] if "199 duplicate (file, case, seed) pairs" in e]
        self.assertEqual(len(dup_msgs), 1, res_dup["errors"])
        self.assertIn(f"{sc.sim}:{first_case_entry['name']}@1", dup_msgs[0])
        miss_msgs = [
            e for e in res_dup["errors"] if f"missing {expected_missing} expected (file, case, seed) pairs" in e
        ]
        self.assertEqual(len(miss_msgs), 1, res_dup["errors"])

        # (b) 200 distinct duplicate pairs + 200 per-case status errors + missing pairs:
        # duplicate sample <= 5 deterministic smallest, per-case samples capped at 5 + omitted note,
        # and ALL aggregate errors remain visible in summary["errors"].
        rep_100 = _make_sim_report(sc, exp_suite, seeds=100, ir_digest=valid_ir_digest)
        # Keep only first 200 unique cases (drop 100 so missing_pairs == 100), corrupt status on all 200,
        # and duplicate all 200 in reverse order -> 200 per-case errors + 200 distinct duplicates + 100 missing!
        kept = rep_100["suites"][0]["cases"][:200]
        for entry in kept:
            entry["status"] = "failed"
        dups_reversed = list(reversed([copy.deepcopy(e) for e in kept]))
        rep_flood = copy.deepcopy(rep_100)
        rep_flood["suites"][0]["cases"] = kept + dups_reversed

        res_flood = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep_flood)), sc, exp_suite, 100, valid_ir_digest
        )
        self.assertFalse(res_flood["passed"])
        self.assertEqual(res_flood["duplicate_pairs"], 200)
        self.assertEqual(res_flood["missing_pairs"], 100)
        self.assertLessEqual(len(res_flood["errors"]), 25)
        omitted_msgs = [e for e in res_flood["errors"] if "additional per-case errors omitted" in e]
        self.assertEqual(len(omitted_msgs), 1, res_flood["errors"])
        dup_flood_msgs = [e for e in res_flood["errors"] if "200 duplicate (file, case, seed) pairs" in e]
        self.assertEqual(len(dup_flood_msgs), 1, res_flood["errors"])
        # Verify at most 5 comma-separated sample entries inside `(e.g. ...)`
        eg_part = dup_flood_msgs[0].split("(e.g. ", 1)[1].rstrip(")")
        self.assertEqual(len(eg_part.split(", ")), 5, dup_flood_msgs[0])
        miss_flood_msgs = [
            e for e in res_flood["errors"] if "missing 100 expected (file, case, seed) pairs" in e
        ]
        self.assertEqual(len(miss_flood_msgs), 1, res_flood["errors"])

    def test_large_expected_suite_missing_sampling_avoids_full_sort(self):
        # Round-10 regression (Item 2): sampling missing pairs across a large ExpectedSuite (500 cases)
        # must NEVER call sorted(expected_by_name); it selects at most 5 non-full case names via
        # heapq.nsmallest in O(|expected_cases| log 5) time.
        u64_max = (1 << 64) - 1
        sc = HARNESS.SCENARIOS[0]
        base_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(base_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        # Build 500 synthetic expected cases in reverse order so unsorted iteration != lexicographic order.
        synth_cases = tuple(
            HARNESS.ExpectedCase(
                name=f"case_{i:03d}",
                status="succeeded",
                reason=None,
                error_code=None,
                outputs={},
            )
            for i in range(499, -1, -1)
        )
        large_suite = HARNESS.ExpectedSuite(
            scenario_id=base_suite.scenario_id,
            afl_file=base_suite.afl_file,
            sim_file=base_suite.sim_file,
            schema=base_suite.schema,
            mocks_mode=base_suite.mocks_mode,
            fixture_sha256=base_suite.fixture_sha256,
            workflow_sha256=base_suite.workflow_sha256,
            workflow_source=base_suite.workflow_source,
            cases=synth_cases,
            expected_tool_contract=base_suite.expected_tool_contract,
        )

        real_sorted = sorted
        max_sorted_len = 0

        def _spy_sorted(iterable: Any, /, *args: Any, **kwargs: Any) -> list[Any]:
            nonlocal max_sorted_len
            materialized = list(iterable)
            if len(materialized) > max_sorted_len:
                max_sorted_len = len(materialized)
            return real_sorted(materialized, *args, **kwargs)

        template = _make_sim_report(sc, base_suite, seeds=1, ir_digest=valid_ir_digest)
        sample_case_entry = template["suites"][0]["cases"][0]

        # (a) Empty cases=[] at seeds=1 and seeds=u64::MAX -> 0 sorted() calls, exact top-5 lexicographic sample.
        for label, seeds_arg, expected_sample in (
            (
                "empty_seeds_1",
                1,
                ", ".join(f"{sc.sim}:case_{i:03d}@1" for i in range(5)),
            ),
            (
                "empty_seeds_u64_max",
                u64_max,
                ", ".join(f"{sc.sim}:case_000@{s}" for s in range(1, 6)),
            ),
        ):
            with self.subTest(case=label):
                empty_rep = copy.deepcopy(template)
                empty_rep["seed_end"] = seeds_arg
                empty_rep["passed"] = 500 * seeds_arg
                empty_rep["suites"][0]["cases"] = []
                raw = json.dumps(empty_rep)
                max_sorted_len = 0
                with mock.patch("builtins.sorted", side_effect=_spy_sorted):
                    res = HARNESS.validate_simulation_report(
                        _make_cmd_result(raw), sc, large_suite, seeds_arg, valid_ir_digest
                    )
                self.assertEqual(
                    max_sorted_len,
                    0,
                    f"expected zero sorted() calls when sampling missing pairs, got max_len={max_sorted_len}",
                )
                self.assertFalse(res["passed"])
                self.assertEqual(res["missing_pairs"], 500 * seeds_arg)
                miss_errs = [e for e in res["errors"] if f"missing {500 * seeds_arg} expected" in e]
                self.assertEqual(len(miss_errs), 1, res["errors"])
                self.assertIn(f"(e.g. {expected_sample})", miss_errs[0])

        # (b) 495 of 500 cases present at seeds=1 (case_495..case_499 missing) -> 0 sorted() calls!
        partial_cases = []
        for i in range(495):
            entry = copy.deepcopy(sample_case_entry)
            entry["name"] = f"case_{i:03d}"
            entry["seed"] = 1
            entry["status"] = "succeeded"
            entry["reason"] = None
            entry["error_code"] = None
            entry["outputs"] = {}
            partial_cases.append(entry)
        partial_rep = copy.deepcopy(template)
        partial_rep["passed"] = 500
        partial_rep["suites"][0]["cases"] = partial_cases
        raw_partial = json.dumps(partial_rep)
        max_sorted_len = 0
        with mock.patch("builtins.sorted", side_effect=_spy_sorted):
            res_partial = HARNESS.validate_simulation_report(
                _make_cmd_result(raw_partial), sc, large_suite, 1, valid_ir_digest
            )
        self.assertEqual(max_sorted_len, 0)
        self.assertFalse(res_partial["passed"])
        self.assertEqual(res_partial["unique_passes"], 495)
        self.assertEqual(res_partial["missing_pairs"], 5)
        expected_tail = ", ".join(f"{sc.sim}:case_{i:03d}@1" for i in range(495, 500))
        miss_tail = [e for e in res_partial["errors"] if "missing 5 expected" in e]
        self.assertEqual(len(miss_tail), 1, res_partial["errors"])
        self.assertIn(f"(e.g. {expected_tail})", miss_tail[0])

    def test_unexpected_case_name_repeated_counted_in_unexpected_and_duplicate_pairs(self):
        # Round-10 regression (Item 3): well-typed unexpected case names with valid seeds must be
        # recorded in seen_pairs / duplicate accounting BEFORE expected_by_name rejection.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 2)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        rep = _make_sim_report(sc, exp_suite, seeds=2, ir_digest=valid_ir_digest)
        extra_one = copy.deepcopy(rep["suites"][0]["cases"][0])
        extra_one["name"] = "invented_case"
        extra_one["seed"] = 1
        extra_two = copy.deepcopy(rep["suites"][0]["cases"][0])
        extra_two["name"] = "other_invented"
        extra_two["seed"] = 2
        # Append invented_case@1 twice + other_invented@2 once alongside the valid cases.
        rep["suites"][0]["cases"].extend([extra_one, copy.deepcopy(extra_one), extra_two])
        rep["passed"] = len(rep["suites"][0]["cases"])

        res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep)), sc, exp_suite, 2, valid_ir_digest
        )
        self.assertFalse(res["passed"])
        self.assertEqual(res["duplicate_pairs"], 1)
        self.assertEqual(res["missing_pairs"], 0)
        dup_errs = [e for e in res["errors"] if "1 duplicate (file, case, seed) pair" in e]
        self.assertEqual(len(dup_errs), 1, res["errors"])
        self.assertIn(f"{sc.sim}:invented_case@1", dup_errs[0])
        unexp_pair_errs = [
            e for e in res["errors"] if "unexpected 2 (file, case, seed) pairs" in e
        ]
        self.assertEqual(len(unexp_pair_errs), 1, res["errors"])
        self.assertIn(f"{sc.sim}:invented_case@1", unexp_pair_errs[0])
        self.assertIn(f"{sc.sim}:other_invented@2", unexp_pair_errs[0])
        self.assertTrue(
            any("unexpected case name 'invented_case'" in e for e in res["errors"]),
            res["errors"],
        )

    def test_bounded_value_formatting_bounds_giant_failures_list_in_report_and_stderr(self):
        # Round-11 Fix 1: _format_bounded_value must never repr/str huge values in full, and
        # giant `failures` lists must produce compact bounded diagnostics in report & stderr.
        giant_str = "x" * 100_000
        giant_list = [giant_str[:2000] for _ in range(5000)]
        giant_int = 10**5000
        self.assertLess(len(HARNESS._format_bounded_value(giant_str)), 200)
        self.assertLess(len(HARNESS._format_bounded_value(giant_list)), 250)
        self.assertIn("len=5000", HARNESS._format_bounded_value(giant_list))
        self.assertIn("bits=", HARNESS._format_bounded_value(giant_int))

        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep["suites"][0]["cases"][0]["failures"] = ["failure-payload-" + ("z" * 2000) for _ in range(5000)]
        raw_json = json.dumps(rep)

        t0 = time.monotonic()
        res = HARNESS.validate_simulation_report(
            _make_cmd_result(raw_json), sc, exp_suite, 1, valid_ir_digest
        )
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 2.0)
        self.assertFalse(res["passed"])
        self.assertLess(len(res["error"] or ""), 800)
        self.assertTrue(all(len(e) < 600 for e in res["errors"]), [len(e) for e in res["errors"]])
        self.assertIn("len=5000", res["error"] or "")
        serialized_summary = json.dumps(res, ensure_ascii=True, allow_nan=False)
        self.assertLess(len(serialized_summary), 10_000)

    def test_recursive_rust_integer_bounds_reject_extra_and_nested_simulation_outputs(self):
        # Round-11 Fix 2: ALL JSON integers across simulation outputs & reports (including extra
        # outputs not named in the fixture and nested containers) must fit in [i64::MIN, u64::MAX].
        u64_max = (1 << 64) - 1
        u64_over = 1 << 64
        i64_min = -(1 << 63)
        i64_under = i64_min - 1

        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        base_rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)

        # Boundary in-range extra outputs (u64::MAX, i64::MIN, bool) MUST PASS.
        ok_rep = copy.deepcopy(base_rep)
        ok_rep["suites"][0]["cases"][0]["outputs"]["extra_u64_max"] = u64_max
        ok_rep["suites"][0]["cases"][0]["outputs"]["extra_i64_min"] = i64_min
        ok_rep["suites"][0]["cases"][0]["outputs"]["extra_bool"] = True
        ok_rep["suites"][0]["cases"][0]["outputs"]["nested_ok"] = [{"a": u64_max, "b": i64_min}]
        ok_res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(ok_rep)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertTrue(ok_res["passed"], ok_res)

        # Out-of-range extra outputs and deeply nested values MUST FAIL.
        for label, extra_key, extra_val in (
            ("extra_u64_overflow", "extra", u64_over),
            ("extra_i64_underflow", "extra", i64_under),
            ("nested_u64_overflow", "nested", {"arr": [{"deep": u64_over}]}),
            ("nested_i64_underflow", "nested", [[i64_under]]),
        ):
            with self.subTest(case=label):
                bad_rep = copy.deepcopy(base_rep)
                bad_rep["suites"][0]["cases"][0]["outputs"][extra_key] = extra_val
                bad_res = HARNESS.validate_simulation_report(
                    _make_cmd_result(json.dumps(bad_rep)), sc, exp_suite, 1, valid_ir_digest
                )
                self.assertFalse(bad_res["passed"], bad_res)
                self.assertEqual(bad_res["unique_passes"], len(exp_suite.cases) - 1)
                self.assertTrue(
                    any("Rust [i64::MIN, u64::MAX] range" in e for e in bad_res["errors"]),
                    bad_res["errors"],
                )

    def test_cli_argument_errors_emit_pure_ascii_json_and_write_out_under_ascii_stdio(self):
        # Round-11 Fix 3: invalid CLI arguments, non-ASCII flags/values, missing values, and
        # missing --af-bin must all emit pure-ASCII strict RFC 8259 JSON on stdout, --out, and stderr
        # even when PYTHONIOENCODING=ascii is active (without -I).
        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            cases = [
                (
                    "seeds_zero",
                    ["--af-bin", "/usr/bin/true", "--seeds", "0", "--redact"],
                    2,
                    "--seeds must be >= 1",
                ),
                (
                    "non_ascii_compile_schema",
                    ["--af-bin", "/usr/bin/true", "--compile-schema", "afl/compilation@8-\u00e9", "--redact"],
                    2,
                    "refused",
                ),
                (
                    "non_ascii_unknown_flag",
                    ["--af-bin", "/usr/bin/true", "--unknown-\u0444\u043b\u0430\u0433", "--redact"],
                    2,
                    "unrecognized arguments",
                ),
                (
                    "missing_seeds_value",
                    ["--af-bin", "/usr/bin/true", "--redact", "--seeds"],
                    2,
                    "expected one argument",
                ),
                (
                    "missing_af_bin_non_ascii",
                    ["--af-bin", "/Users/alice/no-such-af-\u00e9", "--redact"],
                    1,
                    "--af-bin not found or not executable",
                ),
            ]
            for label, base_args, expected_rc, needle in cases:
                with self.subTest(case=label):
                    out_file = Path(tmp) / f"{label}.json"
                    # Put --out BEFORE --seeds for missing_seeds_value so --out has its value.
                    argv = ["--out", str(out_file), *base_args]
                    res = subprocess.run(
                        [sys.executable, "-B", str(SCRIPT), *argv],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, expected_rc, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertNotIn("UnicodeEncodeError", res.stderr)
                    self.assertTrue(out_file.is_file(), f"--out was not written for {label}")
                    out_raw = out_file.read_text(encoding="ascii")
                    for stream_name, raw in (
                        ("stdout", res.stdout),
                        ("--out", out_raw),
                        ("stderr", res.stderr),
                    ):
                        self.assertTrue(raw.isascii(), f"{stream_name} must be pure ASCII")
                        self.assertNotIn("/Users/alice", raw, f"leaked user path in {stream_name}")
                    stdout_doc = HARNESS.parse_json_strict(res.stdout, "stdout")
                    file_doc = HARNESS.parse_json_strict(out_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(res.stderr, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
                    self.assertTrue(any(needle in e for e in stderr_doc["errors"]), stderr_doc)

    def test_run_cmd_and_cli_handle_launch_oserror_and_missing_suite_dir_cleanly(self):
        # Round-11 Fix 4: run_cmd must catch subprocess launch OSError (FileNotFoundError,
        # PermissionError), and missing --suite-dir must emit pure-ASCII JSON without tracebacks.
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            missing_dir = tmp_path / "does-not-exist"
            non_exec = tmp_path / "not-executable"
            non_exec.write_text("#!/bin/sh\necho hi\n", encoding="utf-8")
            non_exec.chmod(0o644)

            r_bin = HARNESS.run_cmd([str(tmp_path / "missing-bin"), "--version"], tmp_path)
            self.assertEqual(r_bin["exit_code"], 127)
            self.assertIn("failed to launch subprocess", r_bin["stderr"])

            r_cwd = HARNESS.run_cmd(["/usr/bin/true"], missing_dir)
            self.assertEqual(r_cwd["exit_code"], 127)
            self.assertIn("failed to launch subprocess", r_cwd["stderr"])

            r_perm = HARNESS.run_cmd([str(non_exec)], tmp_path)
            self.assertEqual(r_perm["exit_code"], 126)
            self.assertIn("failed to launch subprocess", r_perm["stderr"])

            ascii_env = self._make_verified_ascii_stdio_env()
            for mode in ("offline", "live-admission-probe"):
                with self.subTest(mode=mode):
                    out_file = tmp_path / f"missing-suite-{mode}.json"
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            mode,
                            "--af-bin",
                            "/usr/bin/true",
                            "--suite-dir",
                            str(missing_dir),
                            "--seeds",
                            "1",
                            "--redact",
                            "--out",
                            str(out_file),
                        ],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertTrue(out_file.is_file())
                    out_raw = out_file.read_text(encoding="ascii")
                    stdout_doc = HARNESS.parse_json_strict(res.stdout, "stdout")
                    file_doc = HARNESS.parse_json_strict(out_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(res.stderr, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")

    def test_malformed_event_and_objects_with_many_long_unexpected_keys_stay_bounded_without_full_sort(self):
        # Round-11 Fix 5 (Astra Point A): unexpected keys on malformed events and reports must be
        # bounded via heapq.nsmallest + total count + bounded key formatting without sorting all keys.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        many_long_keys = {f"z_extra_{i:04d}_" + ("k" * 300): i for i in range(499, -1, -1)}

        real_sorted = sorted
        max_sorted_len = 0

        def _spy_sorted(iterable: Any, /, *args: Any, **kwargs: Any) -> list[Any]:
            nonlocal max_sorted_len
            materialized = list(iterable)
            if len(materialized) > max_sorted_len:
                max_sorted_len = len(materialized)
            return real_sorted(materialized, *args, **kwargs)

        # (a) Malformed event with 500 long unexpected keys
        rep_ev = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep_ev["suites"][0]["cases"][0]["events"][0].update(many_long_keys)
        raw_ev = json.dumps(rep_ev)
        max_sorted_len = 0
        with mock.patch("builtins.sorted", side_effect=_spy_sorted):
            res_ev = HARNESS.validate_simulation_report(
                _make_cmd_result(raw_ev), sc, exp_suite, 1, valid_ir_digest
            )
        self.assertLessEqual(max_sorted_len, 20, f"unexpected full sort of {max_sorted_len} keys")
        self.assertFalse(res_ev["passed"])
        ev_errs = [e for e in res_ev["errors"] if "events[0] keys mismatch" in e]
        self.assertEqual(len(ev_errs), 1, res_ev["errors"])
        self.assertIn("total=500", ev_errs[0])
        self.assertIn("z_extra_0000_", ev_errs[0])
        self.assertLess(len(ev_errs[0]), 900)

        # (b) Top-level simulation object with 500 long unexpected keys
        rep_top = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep_top.update(many_long_keys)
        raw_top = json.dumps(rep_top)
        max_sorted_len = 0
        with mock.patch("builtins.sorted", side_effect=_spy_sorted):
            res_top = HARNESS.validate_simulation_report(
                _make_cmd_result(raw_top), sc, exp_suite, 1, valid_ir_digest
            )
        self.assertLessEqual(max_sorted_len, 20, f"unexpected full sort of {max_sorted_len} keys")
        self.assertFalse(res_top["passed"])
        top_errs = [e for e in res_top["errors"] if "top-level keys mismatch" in e]
        self.assertEqual(len(top_errs), 1, res_top["errors"])
        self.assertIn("total=500", top_errs[0])
        self.assertLess(len(top_errs[0]), 900)

    def test_duplicate_unexpected_case_rows_with_extra_fields_still_tracked_in_completeness_diagnostics(self):
        # Round-11 Fix 6 (Astra Point B): case rows carrying extra fields must STILL have their
        # well-typed (file, name, seed) pair tracked for unexpected-pair and duplicate diagnostics.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        # (a) Two rows with same unexpected case name + valid seed + extra field
        rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        bad_row = copy.deepcopy(rep["suites"][0]["cases"][0])
        bad_row["name"] = "invented_with_extra"
        bad_row["seed"] = 1
        bad_row["bogus_extra_field"] = 999
        rep["suites"][0]["cases"].extend([bad_row, copy.deepcopy(bad_row)])
        rep["passed"] = len(rep["suites"][0]["cases"])

        res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertFalse(res["passed"])
        self.assertEqual(res["duplicate_pairs"], 1)
        self.assertTrue(any("keys mismatch" in e for e in res["errors"]), res["errors"])
        self.assertTrue(any("unexpected case name 'invented_with_extra'" in e for e in res["errors"]), res["errors"])
        dup_errs = [e for e in res["errors"] if "1 duplicate (file, case, seed) pair" in e]
        self.assertEqual(len(dup_errs), 1, res["errors"])
        self.assertIn(f"{sc.sim}:invented_with_extra@1", dup_errs[0])
        unexp_errs = [e for e in res["errors"] if "unexpected 1 (file, case, seed) pairs" in e]
        self.assertEqual(len(unexp_errs), 1, res["errors"])
        self.assertIn(f"{sc.sim}:invented_with_extra@1", unexp_errs[0])

        # (b) Valid expected (name, seed) with extra field repeated twice: tracked as duplicate, NOT passed!
        rep2 = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep2["suites"][0]["cases"][0]["bogus_extra_field"] = 1
        rep2["suites"][0]["cases"].append(copy.deepcopy(rep2["suites"][0]["cases"][0]))
        rep2["passed"] = len(rep2["suites"][0]["cases"])
        res2 = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep2)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertFalse(res2["passed"])
        self.assertEqual(res2["duplicate_pairs"], 1)
        self.assertEqual(res2["unique_passes"], len(exp_suite.cases) - 1)
        self.assertTrue(any("keys mismatch" in e for e in res2["errors"]), res2["errors"])
        self.assertTrue(any("1 duplicate (file, case, seed) pair" in e for e in res2["errors"]), res2["errors"])

    def test_deeply_nested_json_rejected_cleanly_without_recursion_error(self):
        # Round-12 Fix 1: deeply nested JSON must fail closed cleanly (never RecursionError)
        # both in parse_json_strict (both >Python recursion limit and >MAX_JSON_DEPTH=128)
        # and in end-to-end subprocess simulation reporting under active ASCII stdio.
        deep_2000 = "[" * 2000 + "1" + "]" * 2000
        with self.assertRaisesRegex(ValueError, "malformed JSON|JSON nesting depth exceeds maximum"):
            HARNESS.parse_json_strict(deep_2000, "deep-2000")

        deep_200 = "[" * 200 + "1" + "]" * 200
        with self.assertRaisesRegex(ValueError, "JSON nesting depth exceeds maximum"):
            HARNESS.parse_json_strict(deep_200, "deep-200")

        # Strictly iterative parse_json_strict never delegates to recursive json.loads.
        with mock.patch("json.loads", side_effect=AssertionError("json.loads must not be called")):
            self.assertEqual(HARNESS.parse_json_strict("[]", "iter-ok"), [])
            with self.assertRaisesRegex(ValueError, "JSON nesting depth exceeds maximum"):
                HARNESS.parse_json_strict("[" * 5000 + "1" + "]" * 5000, "deep-5000")

        # Iterative _strict_json_equal handles deep nested lists cleanly without RecursionError.
        a: Any = 1
        b: Any = 1
        c: Any = 2
        for _ in range(400):
            a = [a]
            b = [b]
            c = [c]
        self.assertTrue(HARNESS._strict_json_equal(a, b))
        self.assertFalse(HARNESS._strict_json_equal(a, c))

        # End-to-end subprocess checks with deeply nested simulation stdout (depth 2000 & 200)
        ascii_env = self._make_verified_ascii_stdio_env()
        for label, depth in (("recursion_limit_2000", 2000), ("depth_cap_200", 200)):
            with self.subTest(case=label):
                with tempfile.TemporaryDirectory() as tmp:
                    fake_af = Path(tmp) / "fake-af"
                    _write_fake_af_script(fake_af)
                    deep_af = Path(tmp) / f"deep-{depth}-af"
                    out_file = Path(tmp) / "deep-report.json"
                    deep_af.write_text(
                        f"""#!{sys.executable}
import subprocess, sys
args = sys.argv[1:]
if len(args) >= 3 and args[:2] == ["lang", "test"] and "--scaffold-mocks" not in args:
    d = {depth}
    sys.stdout.write("[" * d + "1" + "]" * d)
    sys.exit(0)
sys.exit(subprocess.call([{str(fake_af)!r}, *args]))
""",
                        encoding="utf-8",
                    )
                    deep_af.chmod(0o755)
                    res = subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            "offline",
                            "--af-bin",
                            str(deep_af),
                            "--seeds",
                            "1",
                            "--redact",
                            "--out",
                            str(out_file),
                        ],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=60,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 1, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertNotIn("RecursionError", res.stderr)
                    self.assertTrue(out_file.is_file())
                    out_raw = out_file.read_text(encoding="ascii")
                    stdout_doc = HARNESS.parse_json_strict(res.stdout, "stdout")
                    file_doc = HARNESS.parse_json_strict(out_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(res.stderr, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")

    def test_top_level_cli_boundary_catches_expanduser_symlink_loop_and_tempdir_failures(self):
        # Round-12 Fix 2: Path.expanduser() RuntimeError (~nonexistent_user), Path.resolve()
        # symlink loop RuntimeError, and unwritable/missing TMPDIR OSError must all emit pure-ASCII
        # strict RFC 8259 JSON on stdout, writable --out, and stderr with zero Python tracebacks.
        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            # (a) --af-bin ~nonexistent_user_xyz -> Path.expanduser() RuntimeError
            out_tilde = tmp_path / "tilde.json"
            res_tilde = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    "~nonexistent_user_xyz_ga02_9999/af",
                    "--redact",
                    "--out",
                    str(out_tilde),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=30,
                check=False,
            )
            self.assertEqual(res_tilde.returncode, 1, res_tilde.stderr)
            self.assertNotIn("Traceback", res_tilde.stderr)
            self.assertTrue(out_tilde.is_file())
            doc_tilde = HARNESS.parse_json_strict(out_tilde.read_text(encoding="ascii"), "--out")
            self.assertEqual(HARNESS.parse_json_strict(res_tilde.stdout, "stdout"), doc_tilde)
            err_tilde = HARNESS.parse_json_strict(res_tilde.stderr, "stderr")
            self.assertFalse(doc_tilde["passed"])
            self.assertEqual(err_tilde["error"], "golden e2e harness failed")

            # (b) --suite-dir symlink loop -> Path.resolve() RuntimeError
            loop_a = tmp_path / "loop_a"
            loop_b = tmp_path / "loop_b"
            loop_a.symlink_to(loop_b)
            loop_b.symlink_to(loop_a)
            out_loop = tmp_path / "loop.json"
            res_loop = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    "/usr/bin/true",
                    "--suite-dir",
                    str(loop_a),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_loop),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=30,
                check=False,
            )
            self.assertEqual(res_loop.returncode, 1, res_loop.stderr)
            self.assertNotIn("Traceback", res_loop.stderr)
            self.assertTrue(out_loop.is_file())
            doc_loop = HARNESS.parse_json_strict(out_loop.read_text(encoding="ascii"), "--out")
            self.assertEqual(HARNESS.parse_json_strict(res_loop.stdout, "stdout"), doc_loop)
            err_loop = HARNESS.parse_json_strict(res_loop.stderr, "stderr")
            self.assertFalse(doc_loop["passed"])
            self.assertEqual(err_loop["error"], "golden e2e harness failed")

            # (c) Unwritable / nonexistent TMPDIR for both offline and live-admission-probe
            bad_tmpdir = tmp_path / "no-such-tmpdir" / "nested"
            bad_tmp_env = dict(ascii_env, TMPDIR=str(bad_tmpdir), TEMP=str(bad_tmpdir), TMP=str(bad_tmpdir))
            for mode in ("offline", "live-admission-probe"):
                with self.subTest(bad_tmpdir_mode=mode):
                    out_tmp = tmp_path / f"bad-tmpdir-{mode}.json"
                    res_tmp = subprocess.run(
                        [
                            sys.executable,
                            "-B",
                            str(SCRIPT),
                            "--mode",
                            mode,
                            "--af-bin",
                            "/usr/bin/true",
                            "--seeds",
                            "1",
                            "--redact",
                            "--out",
                            str(out_tmp),
                        ],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=bad_tmp_env,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res_tmp.returncode, 1, res_tmp.stderr)
                    self.assertNotIn("Traceback", res_tmp.stderr)
                    self.assertTrue(out_tmp.is_file())
                    doc_tmp = HARNESS.parse_json_strict(out_tmp.read_text(encoding="ascii"), "--out")
                    self.assertEqual(HARNESS.parse_json_strict(res_tmp.stdout, "stdout"), doc_tmp)
                    err_tmp = HARNESS.parse_json_strict(res_tmp.stderr, "stderr")
                    self.assertFalse(doc_tmp["passed"])
                    self.assertEqual(err_tmp["error"], "golden e2e harness failed")

    def test_large_invalid_events_array_bounds_samples_in_place_with_exact_count(self):
        # Round-12 Fix 3: _validate_case_events and validate_simulation_report must bound event
        # diagnostic samples in-place without allocating 10k strings while keeping exact counts.
        n_bad = 10_000
        bad_events = ["not-a-dict" for _ in range(n_bad)]
        counts = {
            "effect_calls": 1,
            "remote_mutations": 0,
            "receipts_consumed": 0,
            "agent_attempts": 1,
            "fault_reconciliations": 0,
        }
        t0 = time.monotonic()
        ev_count, ev_samples = HARNESS._validate_case_events(bad_events, counts, "ctx")
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 1.0)
        self.assertEqual(ev_count, n_bad)
        self.assertEqual(len(ev_samples), HARNESS.MAX_DIAGNOSTIC_SAMPLES)
        self.assertIn("events[0] must be an object", ev_samples[0])
        self.assertIn("events[4] must be an object", ev_samples[4])

        # Propagated accurately through validate_simulation_report with omitted-error count.
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep["suites"][0]["cases"][0]["events"] = bad_events
        res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(rep)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertFalse(res["passed"])
        self.assertLessEqual(len(res["errors"]), 12)
        self.assertTrue(
            any(f"{n_bad - HARNESS.MAX_DIAGNOSTIC_SAMPLES} additional per-case errors omitted" in e for e in res["errors"]),
            res["errors"],
        )

    def test_extract_cli_hints_preserves_out_after_missing_option_value(self):
        # Round-12 Fix 4 (Astra Point 1): missing option value before --out (e.g. `--mode --out path`)
        # must NOT consume `--out` as the value of `--mode`; failed pure-ASCII JSON MUST be written to --out!
        self.assertEqual(
            HARNESS._extract_cli_hints(["--mode", "--out", "/tmp/report.json"]),
            ("/tmp/report.json", False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--mode", "--redact", "--out", "/tmp/report.json"]),
            ("/tmp/report.json", True, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--seeds", "--out=/tmp/report.json"]),
            ("/tmp/report.json", False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--af-bin", "--out", "/tmp/report.json"]),
            ("/tmp/report.json", False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--", "--out", "/tmp/ignored.json"]),
            (None, False, "offline"),
        )

        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            for label, argv_builder in (
                ("mode_then_out", lambda p: ["--mode", "--out", str(p)]),
                ("mode_redact_out", lambda p: ["--mode", "--redact", "--out", str(p)]),
                ("af_bin_then_out", lambda p: ["--af-bin", "--out", str(p)]),
                ("seeds_then_out_eq", lambda p: ["--seeds", f"--out={p}"]),
            ):
                with self.subTest(case=label):
                    out_path = Path(tmp) / f"{label}.json"
                    res = subprocess.run(
                        [sys.executable, "-B", str(SCRIPT), *argv_builder(out_path)],
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 2, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    self.assertTrue(out_path.is_file(), f"--out was not written for {label}")
                    out_raw = out_path.read_text(encoding="ascii")
                    stdout_doc = HARNESS.parse_json_strict(res.stdout, "stdout")
                    file_doc = HARNESS.parse_json_strict(out_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(res.stderr, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")

    def test_wide_containers_use_iterator_frames_and_zero_key_set_copies(self):
        # Round-13 Fix 1: iterator-frame DFS keeps traversal memory O(depth) on wide dicts/lists,
        # and malformed events / case rows with many extra keys never materialize set(obj.keys()).
        u64_over = 1 << 64
        wide_dict = {f"k_{i:05d}": i for i in range(50_000)}
        wide_dict["k_bad_1"] = u64_over
        wide_dict["k_bad_2"] = -(1 << 63) - 1
        wide_list = list(range(50_000))
        wide_list[49_999] = u64_over

        t0 = time.monotonic()
        d_count, d_samples = HARNESS._find_rust_int_range_violations(wide_dict, "wide-dict")
        l_count, l_samples = HARNESS._find_rust_int_range_violations(wide_list, "wide-list")
        HARNESS._reject_surrogates(wide_dict, "wide-dict")
        self.assertTrue(HARNESS._strict_json_equal(wide_dict, dict(wide_dict)))
        self.assertTrue(HARNESS._strict_json_equal(wide_list, list(wide_list)))
        self.assertLess(time.monotonic() - t0, 2.0)
        self.assertEqual(d_count, 2)
        self.assertEqual(len(d_samples), 2)
        self.assertEqual(l_count, 1)
        self.assertEqual(len(l_samples), 1)

        # Malformed event and malformed case row with 5,000 unexpected keys each:
        # bounded samples + total=5000 + no full-set sorting!
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        extra_5000 = {f"extra_key_{i:04d}": i for i in range(4999, -1, -1)}

        real_sorted = sorted
        max_sorted_len = 0

        def _spy_sorted(iterable: Any, /, *args: Any, **kwargs: Any) -> list[Any]:
            nonlocal max_sorted_len
            materialized = list(iterable)
            if len(materialized) > max_sorted_len:
                max_sorted_len = len(materialized)
            return real_sorted(materialized, *args, **kwargs)

        # (a) Malformed event with 5,000 extra keys
        rep_ev = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep_ev["suites"][0]["cases"][0]["events"][0].update(extra_5000)
        raw_ev = json.dumps(rep_ev)
        max_sorted_len = 0
        with mock.patch("builtins.sorted", side_effect=_spy_sorted):
            res_ev = HARNESS.validate_simulation_report(
                _make_cmd_result(raw_ev), sc, exp_suite, 1, valid_ir_digest
            )
        self.assertLessEqual(max_sorted_len, 20)
        self.assertFalse(res_ev["passed"])
        ev_errs = [e for e in res_ev["errors"] if "events[0] keys mismatch" in e]
        self.assertEqual(len(ev_errs), 1, res_ev["errors"])
        self.assertIn("total=5000", ev_errs[0])
        self.assertIn("'extra_key_0000'", ev_errs[0])
        self.assertIn("'extra_key_0004'", ev_errs[0])

        # (b) Malformed case row with 5,000 extra keys
        rep_case = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep_case["suites"][0]["cases"][0].update(extra_5000)
        raw_case = json.dumps(rep_case)
        max_sorted_len = 0
        with mock.patch("builtins.sorted", side_effect=_spy_sorted):
            res_case = HARNESS.validate_simulation_report(
                _make_cmd_result(raw_case), sc, exp_suite, 1, valid_ir_digest
            )
        self.assertLessEqual(max_sorted_len, 20)
        self.assertFalse(res_case["passed"])
        case_errs = [e for e in res_case["errors"] if "cases[0] keys mismatch" in e]
        self.assertEqual(len(case_errs), 1, res_case["errors"])
        self.assertIn("total=5000", case_errs[0])
        self.assertIn("'extra_key_0000'", case_errs[0])

    def test_negative_zero_float_accepted_in_extra_simulation_output(self):
        # Round-13 Fix 2: valid finite IEEE-754 `-0.0` MUST be accepted by parse_json_strict
        # and inside additional simulation outputs (while non-finite floats remain rejected).
        parsed = HARNESS.parse_json_strict('{"neg_zero": -0.0}', "neg-zero")
        self.assertTrue(math.isfinite(parsed["neg_zero"]))
        self.assertEqual(math.copysign(1.0, parsed["neg_zero"]), -1.0)

        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)

        rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)
        rep["suites"][0]["cases"][0]["outputs"]["extra_metric"] = -0.0
        raw_json = json.dumps(rep)
        self.assertIn("-0.0", raw_json)

        res = HARNESS.validate_simulation_report(
            _make_cmd_result(raw_json), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertTrue(res["passed"], res)
        self.assertEqual(res["unique_passes"], len(exp_suite.cases))

    def test_default_suite_dir_resolution_failure_emits_pure_ascii_json_and_writes_out(self):
        # Round-13 Fix 3 (Astra Point 2): default --suite-dir resolution must occur INSIDE main()'s
        # top-level exception boundary so OSError/RuntimeError emits pure-ASCII JSON to stdout,
        # stderr, AND writable --out instead of escaping with a Python traceback.
        with tempfile.TemporaryDirectory() as tmp:
            for label, exc_obj in (
                ("runtime_error_resolve_loop", RuntimeError("simulated symlink loop on default suite dir")),
                ("os_error_cwd_gone", OSError("simulated unavailable filesystem")),
            ):
                with self.subTest(case=label):
                    out_file = Path(tmp) / f"default-suite-{label}.json"
                    out_buf = io.StringIO()
                    err_buf = io.StringIO()
                    with (
                        mock.patch.object(HARNESS, "_default_suite_dir", side_effect=exc_obj),
                        contextlib.redirect_stdout(out_buf),
                        contextlib.redirect_stderr(err_buf),
                    ):
                        rc = HARNESS.main(
                            [
                                "--af-bin",
                                "/usr/bin/true",
                                "--redact",
                                "--out",
                                str(out_file),
                            ]
                        )
                    self.assertEqual(rc, 1)
                    self.assertTrue(out_file.is_file(), f"--out was not written for {label}")
                    stdout_raw = out_buf.getvalue()
                    stderr_raw = err_buf.getvalue()
                    file_raw = out_file.read_text(encoding="ascii")
                    for stream_name, raw in (
                        ("stdout", stdout_raw),
                        ("--out", file_raw),
                        ("stderr", stderr_raw),
                    ):
                        self.assertTrue(raw.isascii(), f"{stream_name} must be pure ASCII")
                    stdout_doc = HARNESS.parse_json_strict(stdout_raw, "stdout")
                    file_doc = HARNESS.parse_json_strict(file_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(stderr_raw, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")
                    self.assertTrue(
                        any(type(exc_obj).__name__ in e for e in stderr_doc["errors"]),
                        stderr_doc,
                    )

    def test_empty_container_depth_boundary_at_128_passes_and_129_fails(self):
        # Round-14 Fix 1: container nesting depth MUST be enforced before entering every
        # container (including empty `[]` / `{}`), accepting depth 128 and rejecting depth 129.
        empty_arr_128 = "[" * 128 + "]" * 128
        empty_arr_129 = "[" * 129 + "]" * 129
        empty_obj_128 = '{"a":' * 127 + "{}" + "}" * 127
        empty_obj_129 = '{"a":' * 128 + "{}" + "}" * 128

        self.assertIsInstance(HARNESS.parse_json_strict(empty_arr_128, "arr-128"), list)
        self.assertIsInstance(HARNESS.parse_json_strict(empty_obj_128, "obj-128"), dict)

        with self.assertRaisesRegex(ValueError, r"JSON nesting depth exceeds maximum \(128\)"):
            HARNESS.parse_json_strict(empty_arr_129, "arr-129")
        with self.assertRaisesRegex(ValueError, r"JSON nesting depth exceeds maximum \(128\)"):
            HARNESS.parse_json_strict(empty_obj_129, "obj-129")

        # Exact boundary inside an extra simulation output:
        # report{}(1) -> suites[](2) -> suite{}(3) -> cases[](4) -> case{}(5) -> outputs{}(6)
        sc = HARNESS.SCENARIOS[0]
        exp_suite, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
        self.assertIsNotNone(exp_suite)
        _, valid_ir_digest = _make_valid_identity_ir(sc.afl)
        base_rep = _make_sim_report(sc, exp_suite, seeds=1, ir_digest=valid_ir_digest)

        def _nest_list(depth: int) -> Any:
            val: Any = []
            for _ in range(depth - 1):
                val = [val]
            return val

        def _nest_dict(depth: int) -> Any:
            val: Any = {}
            for _ in range(depth - 1):
                val = {"a": val}
            return val

        # 6 + 122 = 128 -> MUST PASS
        ok_rep = copy.deepcopy(base_rep)
        ok_rep["suites"][0]["cases"][0]["outputs"]["deep_empty_arr"] = _nest_list(122)
        ok_rep["suites"][0]["cases"][0]["outputs"]["deep_empty_obj"] = _nest_dict(122)
        ok_res = HARNESS.validate_simulation_report(
            _make_cmd_result(json.dumps(ok_rep)), sc, exp_suite, 1, valid_ir_digest
        )
        self.assertTrue(ok_res["passed"], ok_res)

        # 6 + 123 = 129 -> MUST FAIL for both empty array and empty object!
        for label, nested_val in (
            ("extra_output_empty_arr_129", _nest_list(123)),
            ("extra_output_empty_obj_129", _nest_dict(123)),
        ):
            with self.subTest(case=label):
                bad_rep = copy.deepcopy(base_rep)
                bad_rep["suites"][0]["cases"][0]["outputs"]["deep_over"] = nested_val
                bad_res = HARNESS.validate_simulation_report(
                    _make_cmd_result(json.dumps(bad_rep)), sc, exp_suite, 1, valid_ir_digest
                )
                self.assertFalse(bad_res["passed"], bad_res)
                self.assertIn("JSON nesting depth exceeds maximum (128)", bad_res["error"] or "")

    def test_extract_cli_hints_and_cli_accept_hyphen_prefixed_out_filename(self):
        # Round-14 Fix 2 (Astra Point 2): _extract_cli_hints must NOT reject arbitrary
        # hyphen-prefixed filenames like `-1` or `-report.json` as `--out` values, while still
        # refusing known option tokens (`--redact`, `-h`, `--`, `--mode=...`).
        self.assertEqual(
            HARNESS._extract_cli_hints(["--mode", "--out", "-1"]),
            ("-1", False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--mode", "--out", "-report.json"]),
            ("-report.json", False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--out", "--redact"]),
            (None, True, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--out", "-h"]),
            (None, False, "offline"),
        )
        self.assertEqual(
            HARNESS._extract_cli_hints(["--out", "--"]),
            (None, False, "offline"),
        )

        ascii_env = self._make_verified_ascii_stdio_env()
        for out_name in ("-1", "-report.json"):
            with self.subTest(out_name=out_name):
                with tempfile.TemporaryDirectory() as tmp:
                    res = subprocess.run(
                        [sys.executable, "-B", str(SCRIPT), "--mode", "--out", out_name],
                        cwd=tmp,
                        capture_output=True,
                        text=True,
                        encoding="ascii",
                        errors="strict",
                        env=ascii_env,
                        timeout=30,
                        check=False,
                    )
                    self.assertEqual(res.returncode, 2, res.stderr)
                    self.assertNotIn("Traceback", res.stderr)
                    out_path = Path(tmp) / out_name
                    self.assertTrue(out_path.is_file(), f"expected --out file {out_name!r} to be written")
                    file_raw = out_path.read_text(encoding="ascii")
                    for stream_name, raw in (
                        ("stdout", res.stdout),
                        ("--out", file_raw),
                        ("stderr", res.stderr),
                    ):
                        self.assertTrue(raw.isascii(), f"{stream_name} must be pure ASCII")
                    stdout_doc = HARNESS.parse_json_strict(res.stdout, "stdout")
                    file_doc = HARNESS.parse_json_strict(file_raw, "--out")
                    stderr_doc = HARNESS.parse_json_strict(res.stderr, "stderr")
                    self.assertEqual(stdout_doc, file_doc)
                    self.assertFalse(file_doc["passed"])
                    self.assertEqual(stderr_doc["error"], "golden e2e harness failed")

    def test_ir_v7_tool_contract_and_agent_call_validation(self):
        def _build_ir(
            *,
            schema: str = "afl/ir@7",
            include_contract: bool = True,
            tool_contract: Any = "afl.tools/1",
            opcodes: list[dict[str, Any]] | None = None,
        ) -> dict[str, Any]:
            ir: dict[str, Any] = {
                "schema": schema,
                "afl_version": 1,
            }
            if include_contract:
                ir["tool_contract"] = tool_contract
            ir.update(
                {
                    "workflow_id": "golden_tool_contract",
                    "ir_digest": "",
                    "inputs": [],
                    "outputs": [],
                    "opcodes": opcodes or [],
                    "edges": [],
                    "opt_mode": "none",
                }
            )
            encoded = json.dumps(ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
            ir["ir_digest"] = HARNESS.sha256_bytes(encoded)
            return ir

        # 1. Valid afl/ir@7 with tool_contract="afl.tools/1", write tools, readonly workspace
        # binding, and pure tool passes and recomputes exact Rust field-order digest.
        valid_ops = [
            {
                "path": "implement",
                "op": "call",
                "operands": {
                    "operation": "@std/agent@1.run@1",
                    "read_only": False,
                    "workspace_access": "readwrite",
                    "accepts": ["@std/exec@1.run@1", "@af/git@1.apply_patch@1"],
                    "tools": ["@std/exec@1.run@1", "@af/git@1.apply_patch@1"],
                },
            },
            {
                "path": "read_code",
                "op": "call",
                "operands": {
                    "operation": "@std/agent@1.run@1",
                    "read_only": True,
                    "workspace_access": "readonly",
                    "accepts": [
                        "@af/workspace@1.read_file@1",
                        "@af/podcast@1.script_outline@1",
                    ],
                    "tools": [
                        {"operation": "@af/workspace@1.read_file@1", "path": "src/lib.rs"},
                        "@af/podcast@1.script_outline@1",
                    ],
                },
            },
        ]
        ir_ok = _build_ir(include_contract=True, opcodes=valid_ops)
        self.assertEqual(
            HARNESS.validate_and_hash_identity_ir(ir_ok, "compile"),
            ir_ok["ir_digest"],
        )

        # 2. Valid afl/ir@7 WITHOUT tool_contract when agent.run has empty accepts/tools.
        ir_no_contract_ok = _build_ir(
            include_contract=False,
            opcodes=[
                {
                    "path": "review",
                    "op": "call",
                    "operands": {
                        "operation": "@std/agent@1.run@1",
                        "read_only": True,
                        "accepts": [],
                        "tools": [],
                    },
                }
            ],
        )
        self.assertEqual(
            HARNESS.validate_and_hash_identity_ir(ir_no_contract_ok, "compile"),
            ir_no_contract_ok["ir_digest"],
        )

        # 3. Retired IR schemas (@5, @6) MUST be rejected.
        for legacy_ir_schema in ("afl/ir@5", "afl/ir@6"):
            with self.subTest(legacy_ir_schema=legacy_ir_schema):
                legacy_ir = _build_ir(schema=legacy_ir_schema, include_contract=False)
                with self.assertRaisesRegex(ValueError, "afl/ir@7"):
                    HARNESS.validate_and_hash_identity_ir(legacy_ir, "compile")

        # 4. Null or unknown tool_contract MUST be rejected (matching Rust present_tool_contract).
        for bad_tc in (None, "", "afl.tools/2", 1):
            with self.subTest(bad_tc=bad_tc):
                bad_ir = _build_ir(include_contract=True, tool_contract=bad_tc)
                with self.assertRaisesRegex(ValueError, "tools.contract_mismatch"):
                    HARNESS.validate_and_hash_identity_ir(bad_ir, "compile")

        # 5. Missing tool_contract with non-empty accepts/tools MUST be rejected.
        missing_tc_ir = _build_ir(include_contract=False, opcodes=[valid_ops[0]])
        with self.assertRaisesRegex(ValueError, "tools.contract_required"):
            HARNESS.validate_and_hash_identity_ir(missing_tc_ir, "compile")

        # 6. Authority-tampering negative controls (matching crates/afl-ir/tests/compiler.rs).
        base_read_operands = {
            "operation": "@std/agent@1.run@1",
            "read_only": True,
            "workspace_access": "readonly",
            "accepts": ["@af/workspace@1.read_file@1"],
            "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}],
        }
        tamper_cases: list[tuple[str, dict[str, Any]]] = [
            ("bare_workspace_tool", {**base_read_operands, "tools": ["@af/workspace@1.read_file@1"]}),
            ("unknown_tool_version", {**base_read_operands, "tools": ["@af/workspace@1.read_file@2"]}),
            ("abs_binding_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "/README.md"}]}),
            ("parent_traversal_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "../Cargo.toml"}]}),
            ("backslash_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "src\\lib.rs"}]}),
            ("colon_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "C:foo"}]}),
            ("control_char_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "src/\x00a"}]}),
            ("leading_ws_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": " src/lib.rs"}]}),
            ("empty_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": ""}]}),
            ("overlong_path", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "a" * 4097}]}),
            ("extra_binding_key", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "README.md", "extra": True}]}),
            ("dup_tools_op", {**base_read_operands, "tools": [{"operation": "@af/workspace@1.read_file@1", "path": "README.md"}, {"operation": "@af/workspace@1.read_file@1", "path": "Cargo.toml"}]}),
            ("not_subset_of_accepts", {**base_read_operands, "accepts": []}),
            ("memory_with_accepts", {**base_read_operands, "memory": []}),
            ("readonly_false_with_ws_read", {**base_read_operands, "read_only": False, "workspace_access": "readwrite"}),
            ("write_tool_with_readonly", {"operation": "@std/agent@1.run@1", "read_only": True, "workspace_access": "readonly", "accepts": ["@std/exec@1.run@1"], "tools": ["@std/exec@1.run@1"]}),
            ("non_agent_with_tools", {"operation": "@af/git@1.read_files@1", "tools": []}),
            ("non_agent_with_accepts", {"operation": "@af/git@1.read_files@1", "accepts": []}),
            ("null_workspace_access", {**base_read_operands, "workspace_access": None, "accepts": [], "tools": []}),
        ]
        for label, bad_operands in tamper_cases:
            with self.subTest(tamper=label):
                bad_ir = _build_ir(
                    include_contract=True,
                    opcodes=[{"path": "step", "op": "call", "operands": bad_operands}],
                )
                with self.assertRaises(ValueError):
                    HARNESS.validate_and_hash_identity_ir(bad_ir, "compile")

    def test_bounded_diagnostics_and_report_fields_across_all_validators(self):
        sc01 = HARNESS.SCENARIOS[0]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        self.assertIsNotNone(suite01)
        huge_array = ["x" * 1000] * 5000
        huge_str = "z" * 100_000

        # 1. validate_check_output with huge array in schema (unit check)
        chk_res = HARNESS.validate_check_output(
            _make_cmd_result(
                json.dumps(
                    {
                        "schema": huge_array,
                        "source_digest": huge_array,
                        "error_count": huge_array,
                        "warning_count": huge_array,
                        "diagnostics": [],
                    }
                )
            ),
            suite01,
        )
        self.assertFalse(chk_res["passed"])
        self.assertLessEqual(len(chk_res["error"]), 500)
        self.assertLess(len(json.dumps(chk_res)), 2048)

        # 2. load_expected_suite with huge array/string in fixture schema, scenario, mocks_mode, name
        with tempfile.TemporaryDirectory() as tmp:
            bad_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, bad_dir)
            sim_path = bad_dir / sc01.sim
            sim_data = json.loads(sim_path.read_text(encoding="utf-8"))
            for field_name, bad_val in (
                ("schema", huge_array),
                ("scenario", huge_array),
                ("mocks_mode", huge_str),
            ):
                with self.subTest(fixture_field=field_name):
                    mutated = dict(sim_data)
                    mutated[field_name] = bad_val
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    exp_suite, summary = HARNESS.load_expected_suite(bad_dir, sc01, 1)
                    self.assertIsNone(exp_suite)
                    self.assertFalse(summary["passed"])
                    self.assertLessEqual(len(summary["error"]), 500)
                    self.assertLess(len(json.dumps(summary)), 2048)

            # Huge case name with bad status in fixture
            mutated_case = json.loads(json.dumps(sim_data))
            mutated_case["cases"][0]["name"] = huge_str
            mutated_case["cases"][0]["expect"]["status"] = huge_array
            sim_path.write_text(json.dumps(mutated_case), encoding="utf-8")
            exp_suite, summary = HARNESS.load_expected_suite(bad_dir, sc01, 1)
            self.assertIsNone(exp_suite)
            self.assertFalse(summary["passed"])
            self.assertLessEqual(len(summary["error"]), 500)
            self.assertLess(len(json.dumps(summary)), 2048)

        # 3. validate_compile_output with huge schema / source_map.schema / closure_digest
        valid_ir, ir_digest = _make_valid_identity_ir(sc01.afl)
        valid_closure, valid_closure_digest = _make_valid_lock_closure(
            suite01.workflow_sha256
        )
        base_compile = {
            "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
            "ir": valid_ir,
            "source_map": {
                "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                "source_digest": suite01.workflow_sha256,
                "ir_digest": ir_digest,
                "spans": {},
            },
            "source": suite01.workflow_source,
            "closure": valid_closure,
            "package_files": {},
            "closure_digest": valid_closure_digest,
        }
        for label, mutated_compile in (
            ("huge_schema", {**base_compile, "schema": huge_array}),
            (
                "huge_sm_schema",
                {
                    **base_compile,
                    "source_map": {**base_compile["source_map"], "schema": huge_array},
                },
            ),
            ("huge_closure_digest", {**base_compile, "closure_digest": huge_array}),
        ):
            with self.subTest(compile_case=label):
                res = HARNESS.validate_compile_output(
                    _make_cmd_result(json.dumps(mutated_compile)), suite01
                )
                self.assertFalse(res["passed"])
                self.assertLessEqual(len(res["error"]), 500)
                self.assertLess(len(json.dumps(res)), 2048)

        # 4. validate_scaffold_mocks_output with huge source & ir_digest
        scaf_res = HARNESS.validate_scaffold_mocks_output(
            _make_cmd_result(json.dumps([{"source": huge_array, "ir_digest": huge_array, "mocks": {}}])),
            sc01,
            ir_digest,
        )
        self.assertFalse(scaf_res["passed"])
        self.assertLessEqual(len(scaf_res["error"]), 500)
        self.assertLess(len(json.dumps(scaf_res)), 2048)

        # 5. validate_version with huge stdout (both unexpected and matching prefix)
        ver_bad_ok, ver_bad_line, ver_bad_err = HARNESS.validate_version(
            _make_cmd_result(huge_str)
        )
        self.assertFalse(ver_bad_ok)
        self.assertLessEqual(len(ver_bad_line), 128)
        self.assertLessEqual(len(ver_bad_err), 500)

        ver_long_ok, ver_long_line, ver_long_err = HARNESS.validate_version(
            _make_cmd_result("af 0.16.0 " + huge_str)
        )
        self.assertTrue(ver_long_ok)
        self.assertIsNone(ver_long_err)
        self.assertLessEqual(len(ver_long_line), 128)

        # 6. validate_pkg_lock_output, validate_trust_dev_init_output, validate_pin_output
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            work_dir = tmp_path / "work"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            state_dir = tmp_path / "state"
            state_dir.mkdir(mode=0o700)
            trust_file = tmp_path / "dev-trust.toml"
            trust_file.write_text(
                f'schema = "{huge_str}"\n[anchor]\nminimum_serial = 1\ntrust = ""\n',
                encoding="utf-8",
            )
            t_ok, t_err, _, _ = HARNESS.validate_trust_dev_init_output(
                _make_cmd_result(json.dumps({"trust": str(trust_file)})), trust_file
            )
            self.assertFalse(t_ok)
            self.assertLessEqual(len(t_err), 500)

            lock_path = work_dir / "afl.lock"
            lock_path.write_text(
                json.dumps(
                    {
                        "schema": huge_array,
                        "closure": valid_closure,
                        "closure_digest": valid_closure_digest,
                    }
                ),
                encoding="utf-8",
            )
            l_ok, l_err, _ = HARNESS.validate_pkg_lock_output(
                _make_cmd_result(
                    json.dumps({"lock": str(lock_path), "closure_digest": valid_closure_digest})
                ),
                work_dir,
                suite01.workflow_sha256,
            )
            self.assertFalse(l_ok)
            self.assertLessEqual(len(l_err), 500)

            p_ok, p_err, _ = HARNESS.validate_pin_output(
                _make_cmd_result(
                    json.dumps(
                        {
                            "pin_digest": "sha256:" + "a" * 64,
                            "pin": {
                                "schema": huge_array,
                                "source": str(work_dir / sc01.afl),
                                "env": str(work_dir / "afl.env.toml"),
                                "trust": str(trust_file),
                                "policy": str(work_dir / sc01.policy),
                                "source_digest": suite01.workflow_sha256,
                                "ir_digest": ir_digest,
                                "closure_digest": valid_closure_digest,
                                "environment_digest": "sha256:" + "b" * 64,
                                "trust_digest": "sha256:" + "c" * 64,
                                "trust_document_digest": "sha256:" + "d" * 64,
                                "policy_digest": "sha256:" + "e" * 64,
                            },
                        }
                    )
                ),
                sc01,
                work_dir,
                trust_file,
                state_dir,
                expected_source_digest=suite01.workflow_sha256,
                expected_env_digest="sha256:" + "b" * 64,
                expected_policy_digest="sha256:" + "e" * 64,
                expected_trust_document_digest="sha256:" + "d" * 64,
                expected_trust_digest="sha256:" + "c" * 64,
                expected_closure_digest=valid_closure_digest,
            )
            self.assertFalse(p_ok)
            self.assertLessEqual(len(p_err), 500)

        # 7. End-to-end subprocess checks under active PYTHONIOENCODING=ascii:
        #    (a) fake af returning 5 MB array in check.schema -> bounded stdout, --out, stderr
        #    (b) malformed fixture with 5 MB array in fixture.schema -> bounded stdout, --out, stderr
        ascii_env = self._make_verified_ascii_stdio_env()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_af = tmp_path / "fake-af"
            _write_fake_af_script(fake_af)

            bloated_check_af = tmp_path / "bloated-check-af"
            bloated_check_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
if len(args) >= 2 and args[:2] == ["lang", "check"]:
    print(json.dumps({{
        "schema": ["x" * 1000] * 5000,
        "source_digest": "sha256:" + "0" * 64,
        "error_count": 0,
        "warning_count": 0,
        "diagnostics": [],
    }}))
    sys.exit(0)
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=False)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            bloated_check_af.chmod(0o755)
            out_check = tmp_path / "check-report.json"
            proc_chk = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(bloated_check_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_check),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc_chk.returncode, 1)
            self.assertNotIn("Traceback", proc_chk.stderr)
            file_chk_raw = out_check.read_text(encoding="ascii")
            self.assertLess(len(proc_chk.stdout), 30_000)
            self.assertLess(len(file_chk_raw), 30_000)
            self.assertLess(len(proc_chk.stderr), 4_000)
            chk_stdout_doc = HARNESS.parse_json_strict(proc_chk.stdout, "stdout")
            chk_file_doc = HARNESS.parse_json_strict(file_chk_raw, "--out")
            chk_stderr_doc = HARNESS.parse_json_strict(proc_chk.stderr, "stderr")
            self.assertEqual(chk_stdout_doc, chk_file_doc)
            self.assertFalse(chk_file_doc["passed"])
            self.assertEqual(chk_stderr_doc["error"], "golden e2e harness failed")

            bad_suite_dir = tmp_path / "bad-suite"
            _copy_writable_tree(GOLDEN_DIR, bad_suite_dir)
            sim01_path = bad_suite_dir / sc01.sim
            sim01 = json.loads(sim01_path.read_text(encoding="utf-8"))
            sim01["schema"] = huge_array
            sim01_path.write_text(json.dumps(sim01), encoding="utf-8")
            out_fix = tmp_path / "fixture-report.json"
            proc_fix = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(fake_af),
                    "--suite-dir",
                    str(bad_suite_dir),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_fix),
                ],
                capture_output=True,
                text=True,
                encoding="ascii",
                errors="strict",
                env=ascii_env,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc_fix.returncode, 1)
            self.assertNotIn("Traceback", proc_fix.stderr)
            file_fix_raw = out_fix.read_text(encoding="ascii")
            self.assertLess(len(proc_fix.stdout), 30_000)
            self.assertLess(len(file_fix_raw), 30_000)
            self.assertLess(len(proc_fix.stderr), 4_000)
            fix_stdout_doc = HARNESS.parse_json_strict(proc_fix.stdout, "stdout")
            fix_file_doc = HARNESS.parse_json_strict(file_fix_raw, "--out")
            fix_stderr_doc = HARNESS.parse_json_strict(proc_fix.stderr, "stderr")
            self.assertEqual(fix_stdout_doc, fix_file_doc)
            self.assertFalse(fix_file_doc["passed"])
            self.assertEqual(fix_stderr_doc["error"], "golden e2e harness failed")

    def test_schema_strictness_tool_contract_binding_and_sourcemap_bounds(self):
        # 1. Fixture derivation binds expected_tool_contract directly from the .afl source.
        for sc in HARNESS.SCENARIOS:
            suite, summary = HARNESS.load_expected_suite(GOLDEN_DIR, sc, 1)
            self.assertIsNotNone(suite, summary)
            expected_tc = "afl.tools/1" if sc.id == "05-dev-issue-to-pr" else None
            self.assertEqual(suite.expected_tool_contract, expected_tc)

        # 2. Closed-key enforcement in load_expected_suite (top-level, trust, case, expect).
        sc01 = HARNESS.SCENARIOS[0]
        sc05 = HARNESS.SCENARIOS[4]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        suite05, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc05, 1)
        self.assertIsNotNone(suite01)
        self.assertIsNotNone(suite05)
        for label, mutate in (
            ("top_extra", lambda d: d.__setitem__("unexpected", 1)),
            ("trust_extra", lambda d: d["trust"].__setitem__("unexpected", 1)),
            ("case_extra", lambda d: d["cases"][0].__setitem__("unexpected", 1)),
            ("expect_extra", lambda d: d["cases"][0]["expect"].__setitem__("unexpected", 1)),
        ):
            with self.subTest(fixture_closed_key=label):
                with tempfile.TemporaryDirectory() as tmp:
                    bad_dir = Path(tmp) / "suite"
                    _copy_writable_tree(GOLDEN_DIR, bad_dir)
                    sim_path = bad_dir / sc01.sim
                    sim_doc = json.loads(sim_path.read_text(encoding="utf-8"))
                    mutate(sim_doc)
                    sim_path.write_text(json.dumps(sim_doc), encoding="utf-8")
                    s, summ = HARNESS.load_expected_suite(bad_dir, sc01, 1)
                    self.assertIsNone(s)
                    self.assertFalse(summ["passed"])
                    self.assertIn("keys mismatch", summ["error"] or "")

        # 3. validate_check_output rejects extra keys (including many long unexpected keys) with bounded error.
        chk_many_extra = {
            "schema": "afl/diagnostics@1",
            "source_digest": suite01.workflow_sha256,
            "error_count": 0,
            "warning_count": 0,
            "diagnostics": [],
            **{f"extra_{i:04d}_" + "k" * 80: i for i in range(200)},
        }
        chk_res = HARNESS.validate_check_output(
            _make_cmd_result(json.dumps(chk_many_extra)), suite01
        )
        self.assertFalse(chk_res["passed"])
        self.assertIn("top-level keys mismatch", chk_res["error"] or "")
        self.assertLessEqual(len(chk_res["error"]), 500)

        # 4. Source-map span bounds: line >= 1, col >= 1, byte_start <= byte_end, exact keys.
        def _compile_doc(
            suite: Any, ir_obj: dict[str, Any], ir_digest: str, spans: dict[str, Any]
        ) -> dict[str, Any]:
            closure, closure_digest = _make_valid_lock_closure(suite.workflow_sha256)
            return {
                "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
                "ir": ir_obj,
                "source_map": {
                    "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                    "source_digest": suite.workflow_sha256,
                    "ir_digest": ir_digest,
                    "spans": spans,
                },
                "source": suite.workflow_source,
                "closure": closure,
                "package_files": {},
                "closure_digest": closure_digest,
            }

        ir01, d01 = _make_valid_identity_ir(sc01.afl)
        valid_span = {
            "file": sc01.afl,
            "line": 1,
            "col": 1,
            "byte_start": 0,
            "byte_end": 5,
        }
        ok_span = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_compile_doc(suite01, ir01, d01, {"outputs": valid_span}))),
            suite01,
        )
        self.assertTrue(ok_span["passed"], ok_span)

        for label, bad_span in (
            ("line_zero", {**valid_span, "line": 0}),
            ("col_zero", {**valid_span, "col": 0}),
            ("line_bool", {**valid_span, "line": True}),
            ("col_bool", {**valid_span, "col": True}),
            ("byte_end_before_start", {**valid_span, "byte_start": 10, "byte_end": 5}),
            ("extra_span_key", {**valid_span, "extra": 1}),
        ):
            with self.subTest(bad_span=label):
                bad_res = HARNESS.validate_compile_output(
                    _make_cmd_result(
                        json.dumps(_compile_doc(suite01, ir01, d01, {"outputs": bad_span}))
                    ),
                    suite01,
                )
                self.assertFalse(bad_res["passed"], bad_res)
                self.assertIn("invalid source_map.spans", bad_res["error"] or "")

        # 5. Binding ir.tool_contract to the .afl fixture source:
        #    (a) 05-dev-issue-to-pr WITH tool_contract="afl.tools/1" passes.
        ir05_ok, d05_ok = _make_valid_identity_ir(sc05.afl, tool_contract="afl.tools/1")
        res05_ok = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_compile_doc(suite05, ir05_ok, d05_ok, {}))),
            suite05,
        )
        self.assertTrue(res05_ok["passed"], res05_ok)

        #    (b) 05-dev-issue-to-pr DROPPING tool_contract (even with empty calls and matching recomputed digest) MUST FAIL!
        ir05_dropped, d05_dropped = _make_valid_identity_ir(sc05.afl, tool_contract=None)
        res05_dropped = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_compile_doc(suite05, ir05_dropped, d05_dropped, {}))),
            suite05,
        )
        self.assertFalse(res05_dropped["passed"], res05_dropped)
        self.assertIn("workflow source tool_contract", res05_dropped["error"] or "")

        #    (c) 01-parallel-research ADDING unexpected tool_contract="afl.tools/1" (with matching recomputed digest) MUST FAIL!
        ir01_extra_tc, d01_extra_tc = _make_valid_identity_ir(sc01.afl, tool_contract="afl.tools/1")
        res01_extra_tc = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_compile_doc(suite01, ir01_extra_tc, d01_extra_tc, {}))),
            suite01,
        )
        self.assertFalse(res01_extra_tc["passed"], res01_extra_tc)
        self.assertIn("unexpected ir.tool_contract", res01_extra_tc["error"] or "")

        #    (d) End-to-end subprocess check: fake af strips tool_contract from 05-dev-issue-to-pr
        #        compile IR (and recomputes digest across compile/scaffold/simulation) -> MUST FAIL CLOSED!
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_af = tmp_path / "fake-af"
            _write_fake_af_script(fake_af)
            strip_tc_af = tmp_path / "strip-tc-af"
            strip_tc_af.write_text(
                f"""#!{sys.executable}
import hashlib, json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and len(args) >= 3 and args[:2] == ["lang", "compile"] and args[2] == "05-dev-issue-to-pr.afl":
    doc = json.loads(proc.stdout)
    ir = doc["ir"]
    ir.pop("tool_contract", None)
    ir["ir_digest"] = ""
    new_digest = "sha256:" + hashlib.sha256(
        json.dumps(ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    ).hexdigest()
    ir["ir_digest"] = new_digest
    doc["source_map"]["ir_digest"] = new_digest
    print(json.dumps(doc))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            strip_tc_af.chmod(0o755)
            out_path = tmp_path / "strip-tc-report.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(strip_tc_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_path),
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            rep = HARNESS.parse_json_strict(out_path.read_text(encoding="utf-8"), "--out")
            self.assertFalse(rep["passed"])
            sc05_rep = next(s for s in rep["scenarios"] if s["id"] == "05-dev-issue-to-pr")
            self.assertFalse(sc05_rep["compile"]["passed"])
            self.assertIn("workflow source tool_contract", sc05_rep["compile"]["error"] or "")

    def test_compile_and_json_validators_enforce_rust_int_range_bounds(self):
        sc01 = HARNESS.SCENARIOS[0]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        self.assertIsNotNone(suite01)
        u64_max = (1 << 64) - 1
        u64_over = 1 << 64
        i64_min = -(1 << 63)
        i64_under = -(1 << 63) - 1

        def _compile_with_ir(ir_obj: dict[str, Any]) -> dict[str, Any]:
            ir_copy = dict(ir_obj)
            ir_copy["ir_digest"] = ""
            # Compute matching digest using Python json.dumps (which accepts big ints)
            # to prove validator rejects out-of-range ints EVEN when ir_digest matches!
            raw_ir_bytes = json.dumps(
                ir_copy, separators=(",", ":"), ensure_ascii=False
            ).encode("utf-8")
            digest = HARNESS.sha256_bytes(raw_ir_bytes)
            ir_copy["ir_digest"] = digest
            closure, closure_digest = _make_valid_lock_closure(suite01.workflow_sha256)
            return {
                "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
                "ir": ir_copy,
                "source_map": {
                    "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                    "source_digest": suite01.workflow_sha256,
                    "ir_digest": digest,
                    "spans": {},
                },
                "source": suite01.workflow_source,
                "closure": closure,
                "package_files": {},
                "closure_digest": closure_digest,
            }

        base_ir, _ = _make_valid_identity_ir(sc01.afl)

        # 1. Exact boundary values (i64::MIN and u64::MAX) in input default, range, and opcode operand PASS.
        ok_ir = {
            **base_ir,
            "inputs": [
                {
                    "name": "x",
                    "type": {"kind": "int"},
                    "range": [i64_min, u64_max],
                    "within": None,
                    "default": {"v": u64_max, "neg": i64_min},
                }
            ],
            "opcodes": [
                {
                    "path": "outputs",
                    "op": "outputs",
                    "operands": [{"max_u64": u64_max, "min_i64": i64_min}],
                }
            ],
        }
        res_ok = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(_compile_with_ir(ok_ir))), suite01
        )
        self.assertTrue(res_ok["passed"], res_ok)

        # 2. u64::MAX + 1 and i64::MIN - 1 in input default, input range, and opcode operand FAIL
        #    even with matching recomputed digest.
        for label, bad_val in (("u64_over", u64_over), ("i64_under", i64_under)):
            for loc_name, mutated_ir in (
                (
                    "input_default",
                    {
                        **base_ir,
                        "inputs": [
                            {
                                "name": "x",
                                "type": {"kind": "int"},
                                "range": None,
                                "within": None,
                                "default": {"v": bad_val},
                            }
                        ],
                    },
                ),
                (
                    "input_range",
                    {
                        **base_ir,
                        "inputs": [
                            {
                                "name": "x",
                                "type": {"kind": "int"},
                                "range": [0, bad_val],
                                "within": None,
                                "default": None,
                            }
                        ],
                    },
                ),
                (
                    "opcode_operand",
                    {
                        **base_ir,
                        "opcodes": [
                            {"path": "outputs", "op": "outputs", "operands": [{"n": bad_val}]}
                        ],
                    },
                ),
            ):
                with self.subTest(bound=label, loc=loc_name):
                    res_bad = HARNESS.validate_compile_output(
                        _make_cmd_result(json.dumps(_compile_with_ir(mutated_ir))), suite01
                    )
                    self.assertFalse(res_bad["passed"], res_bad)
                    self.assertIn("outside Rust [i64::MIN, u64::MAX] range", res_bad["error"] or "")

        # 3. Direct validate_and_hash_identity_ir also rejects u64::MAX + 1 and i64::MIN - 1.
        bad_direct = {
            **base_ir,
            "opcodes": [{"path": "outputs", "op": "outputs", "operands": [{"n": u64_over}]}],
        }
        with self.assertRaisesRegex(ValueError, r"outside Rust \[i64::MIN, u64::MAX\] range"):
            HARNESS.validate_and_hash_identity_ir(bad_direct, "compile")

        # 4. scaffold-mocks rejects out-of-range ints inside mocks and non-object mock templates.
        _, valid_digest = _make_valid_identity_ir(sc01.afl)
        for label, bad_mocks in (
            ("u64_over", {"step_a": {"n": u64_over}}),
            ("i64_under", {"step_a": {"n": i64_under}}),
            ("non_dict_entry", {"step_a": "not-an-object"}),
        ):
            with self.subTest(scaffold_bad=label):
                scaf = HARNESS.validate_scaffold_mocks_output(
                    _make_cmd_result(
                        json.dumps([{"source": sc01.afl, "ir_digest": valid_digest, "mocks": bad_mocks}])
                    ),
                    sc01,
                    valid_digest,
                )
                self.assertFalse(scaf["passed"], scaf)

        # 5. load_expected_suite rejects out-of-range ints nested inside case inputs / outputs.
        with tempfile.TemporaryDirectory() as tmp:
            bad_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, bad_dir)
            sim_path = bad_dir / sc01.sim
            base_doc = json.loads(sim_path.read_text(encoding="utf-8"))
            for label, bad_val in (("u64_over", u64_over), ("i64_under", i64_under)):
                with self.subTest(fixture_int=label):
                    mutated = json.loads(json.dumps(base_doc))
                    mutated["cases"][0]["inputs"]["huge"] = bad_val
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    s, summ = HARNESS.load_expected_suite(bad_dir, sc01, 1)
                    self.assertIsNone(s)
                    self.assertFalse(summ["passed"])
                    self.assertIn("outside Rust [i64::MIN, u64::MAX] range", summ["error"] or "")

    def test_serde_json_float_serialization_and_ir_digest_matching(self):
        # 1. Verify exact Rust serde_json 1.0.151 (zmij 1.0.23) float spelling across all regimes.
        float_vectors = [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (-1.0, "-1.0"),
            (0.1, "0.1"),
            (1e-4, "0.0001"),
            (1e-5, "0.00001"),
            (1.5e-5, "0.000015"),
            (1e-6, "1e-6"),
            (1e-7, "1e-7"),
            (-1e-7, "-1e-7"),
            (1e-10, "1e-10"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1e21, "1e+21"),
            (-1.25e21, "-1.25e+21"),
            (5e-324, "5e-324"),
            (2.2250738585072004e-308, "2.2250738585072004e-308"),
            (5.444310685350916e14, "544431068535091.6"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
        ]
        for val, expected in float_vectors:
            with self.subTest(val=val):
                self.assertEqual(HARNESS._format_serde_json_float(val), expected)
                self.assertEqual(HARNESS._dumps_serde_json(val), expected)

        # 2. Prove Python json.dumps disagrees on 1e-7 / 1e-5 while validate_compile_output
        #    accepts a real Rust serde_json-digested IR containing 1e-7, 1e-5, -1e-7, 1e21, -0.0!
        self.assertEqual(json.dumps(1e-7), "1e-07")
        self.assertEqual(json.dumps(1e-5), "1e-05")
        sc01 = HARNESS.SCENARIOS[0]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        self.assertIsNotNone(suite01)

        # Construct the exact wire bytes that Rust serde_json::to_vec(&ir) produces (ir_digest="")
        rust_ir_empty_digest_json = (
            '{"schema":"afl/ir@7","afl_version":1,"workflow_id":"golden_01_parallel_research",'
            '"ir_digest":"","inputs":[],"outputs":[],"opcodes":[{"path":"outputs","op":"outputs",'
            '"operands":[{"tiny":1e-7,"neg_tiny":-1e-7,"five":0.00001,"big":1e+21,"neg_zero":-0.0,"zero":0.0}]}],'
            '"edges":[],"opt_mode":"none"}'
        )
        rust_digest = HARNESS.sha256_bytes(rust_ir_empty_digest_json.encode("utf-8"))
        # Confirm Python json.dumps on the parsed dict would have produced a DIFFERENT digest
        parsed_ir = json.loads(rust_ir_empty_digest_json)
        py_digest = HARNESS.sha256_bytes(
            json.dumps(parsed_ir, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        )
        self.assertNotEqual(rust_digest, py_digest)

        parsed_ir["ir_digest"] = rust_digest
        closure, closure_digest = _make_valid_lock_closure(suite01.workflow_sha256)
        compile_payload = {
            "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
            "ir": parsed_ir,
            "source_map": {
                "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                "source_digest": suite01.workflow_sha256,
                "ir_digest": rust_digest,
                "spans": {},
            },
            "source": suite01.workflow_source,
            "closure": closure,
            "package_files": {},
            "closure_digest": closure_digest,
        }
        res = HARNESS.validate_compile_output(
            _make_cmd_result(json.dumps(compile_payload)), suite01
        )
        self.assertTrue(res["passed"], res)
        self.assertEqual(res["ir_digest"], rust_digest)

        # 3. Iterative _dumps_serde_json handles depth 128 and rejects depth 129 cleanly without RecursionError.
        deep_ok: Any = 1
        for _ in range(HARNESS.MAX_JSON_DEPTH):
            deep_ok = [deep_ok]
        self.assertEqual(
            HARNESS._dumps_serde_json(deep_ok),
            "[" * HARNESS.MAX_JSON_DEPTH + "1" + "]" * HARNESS.MAX_JSON_DEPTH,
        )
        deep_bad = [deep_ok]
        with self.assertRaisesRegex(ValueError, "nesting depth"):
            HARNESS._dumps_serde_json(deep_bad)

    def test_load_expected_suite_deep_rust_contract_validation(self):
        sc01 = HARNESS.SCENARIOS[0]
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            base_doc = json.loads(sim_path.read_text(encoding="utf-8"))

            # 1. Positive: full valid fixture exercising EVERY optional trust, run_meta, mock,
            #    bytestore_fixtures, cumulative_diff_proofs, and expect field passes!
            rich_doc = json.loads(json.dumps(base_doc))
            rich_doc["policy"]["max_dev_rounds"] = 3
            rich_doc["policy"]["custom_str"] = "ok"
            rich_doc["trust"]["identity_directory"] = {"alice": "principal:alice@afactory.example"}
            rich_doc["trust"]["payee_directory"] = {"vendor": "principal:vendor@afactory.example"}
            rich_doc["trust"]["grant_delegations"] = {
                "notify_grant": {
                    "authority_group": "maintainers",
                    "allowed_ops": ["@std/notify@1.send@1"],
                    "max_sends": 2,
                    "scope_keys": ["issue_id"],
                }
            }
            c0 = rich_doc["cases"][0]
            c0["run_meta"]["requested_by"] = "principal:alice@afactory.example"
            c0["run_meta"]["requester_attestation"] = {
                "nonce": "n-1",
                "verified": True,
                "status": "ok",
            }
            c0["bytestore_fixtures"] = {"blob1": "abc"}
            diff_digest = "sha256:" + "a" * 64
            c0["cumulative_diff_proofs"] = {
                diff_digest: {
                    "schema": "afl/sim-cumulative-diff@2",
                    "repo": "PakhomovAlexander/afactory",
                    "base_sha": "sha1:" + "b" * 40,
                    "head_sha": "sha1:" + "c" * 40,
                    "objects": {
                        "sha1:" + "c" * 40: {"kind": "blob", "data": "aGVsbG8"}
                    },
                }
            }
            first_mock_key = next(iter(c0["mocks"]))
            c0["mocks"][first_mock_key]["latency_ms"] = 10
            c0["mocks"][first_mock_key]["present"] = True
            c0["mocks"][first_mock_key]["settled_observations"] = {"released": True}
            c0["mocks"][first_mock_key]["decision_proof"] = {
                "schema": "afl/sim-decision-proof@2",
                "signatures": {"principal:alice@afactory.example": "sig"},
            }
            c0["expect"]["audited_dropped_signers"] = {"gate": ["principal:bob@afactory.example"]}
            c0["expect"]["valid_quorum_count"] = 1
            c0["expect"]["events_observed"] = 2
            c0["expect"]["derived_for_batch"] = {}
            c0["expect"]["within_grant_limit"] = True
            rich_doc["cases"][1]["expect"]["events_observed"] = ["call_started"]
            rich_doc["cases"][1]["expect"]["within_grant_limit"] = 4
            sim_path.write_text(json.dumps(rich_doc), encoding="utf-8")
            s_ok, summ_ok = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(s_ok, summ_ok)
            self.assertTrue(summ_ok["passed"], summ_ok)

            # 2. Negative controls covering EVERY nested struct and optional field.
            neg_mutations: list[tuple[str, Any]] = [
                # run_meta
                ("run_meta_null", lambda d: d["cases"][0].__setitem__("run_meta", None)),
                ("run_meta_str", lambda d: d["cases"][0].__setitem__("run_meta", "bad")),
                ("run_meta_extra_key", lambda d: d["cases"][0]["run_meta"].__setitem__("extra", 1)),
                ("run_meta_missing_start_time", lambda d: d["cases"][0]["run_meta"].pop("start_time")),
                ("run_meta_bad_start_time", lambda d: d["cases"][0]["run_meta"].__setitem__("start_time", "not-rfc3339")),
                ("run_meta_start_time_null", lambda d: d["cases"][0]["run_meta"].__setitem__("start_time", None)),
                ("run_meta_bad_started_by", lambda d: d["cases"][0]["run_meta"].__setitem__("started_by", 123)),
                ("run_meta_started_by_null", lambda d: d["cases"][0]["run_meta"].__setitem__("started_by", None)),
                ("run_meta_bad_requested_by", lambda d: d["cases"][0]["run_meta"].__setitem__("requested_by", 123)),
                ("run_meta_att_str", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", "bad")),
                ("run_meta_att_extra", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": "x", "verified": True, "extra": 1})),
                ("run_meta_att_nonce_null", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": None, "verified": True})),
                ("run_meta_att_verified_null", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": "x", "verified": None})),
                ("run_meta_att_verified_int", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": "x", "verified": 1})),
                ("run_meta_att_bad_status", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": "x", "verified": True, "status": "bogus"})),
                ("run_meta_att_status_int", lambda d: d["cases"][0]["run_meta"].__setitem__("requester_attestation", {"nonce": "x", "verified": True, "status": 123})),
                # case fields: inputs, mocks, bytestore_fixtures, cumulative_diff_proofs
                ("inputs_string", lambda d: d["cases"][0].__setitem__("inputs", "not-a-dict")),
                ("inputs_null", lambda d: d["cases"][0].__setitem__("inputs", None)),
                ("mocks_null", lambda d: d["cases"][0].__setitem__("mocks", None)),
                ("mock_bad_selector", lambda d: d["cases"][0]["mocks"].__setitem__("bad selector!", {})),
                ("mock_epoch_overflow", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step@18446744073709551616", {})),
                ("mock_not_dict", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", "not-dict")),
                ("mock_latency_neg", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"latency_ms": -1})),
                ("mock_latency_str", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"latency_ms": "invalid"})),
                ("mock_present_int", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"present": 1})),
                ("mock_decision_proof_extra", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"decision_proof": {"schema": "afl/sim-decision-proof@2", "signatures": {}, "extra": 1}})),
                ("mock_decision_proof_sigs_null", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"decision_proof": {"schema": "afl/sim-decision-proof@2", "signatures": None}})),
                ("mock_settled_obs_int", lambda d: d["cases"][0]["mocks"].__setitem__("valid_step", {"settled_observations": {"a": 1}})),
                ("bytestore_null", lambda d: d["cases"][0].__setitem__("bytestore_fixtures", None)),
                ("bytestore_list", lambda d: d["cases"][0].__setitem__("bytestore_fixtures", [])),
                ("cum_diff_null", lambda d: d["cases"][0].__setitem__("cumulative_diff_proofs", None)),
                ("cum_diff_bad_key", lambda d: d["cases"][0].__setitem__("cumulative_diff_proofs", {"not-sha256": {}})),
                ("cum_diff_bad_schema", lambda d: d["cases"][0].__setitem__("cumulative_diff_proofs", {diff_digest: {"schema": "wrong", "repo": "r", "base_sha": "sha1:" + "a" * 40, "head_sha": "sha1:" + "b" * 40, "objects": {}}})),
                ("cum_diff_bad_kind", lambda d: d["cases"][0].__setitem__("cumulative_diff_proofs", {diff_digest: {"schema": "afl/sim-cumulative-diff@2", "repo": "r", "base_sha": "sha1:" + "a" * 40, "head_sha": "sha1:" + "b" * 40, "objects": {"sha1:" + "b" * 40: {"kind": "tag", "data": "AA"}}}})),
                # policy
                ("policy_null", lambda d: d.__setitem__("policy", None)),
                ("policy_max_dev_rounds_str", lambda d: d["policy"].__setitem__("max_dev_rounds", "2")),
                ("policy_max_dev_rounds_bool", lambda d: d["policy"].__setitem__("max_dev_rounds", True)),
                ("policy_max_dev_rounds_u64_gt_i64", lambda d: d["policy"].__setitem__("max_dev_rounds", (1 << 63))),
                ("policy_allowed_repos_str", lambda d: d["policy"].__setitem__("allowed_repos", "not-list")),
                ("policy_nested_obj", lambda d: d["policy"].__setitem__("weird", {"a": 1})),
                # trust
                ("trust_null", lambda d: d.__setitem__("trust", None)),
                ("trust_owners_null", lambda d: d["trust"].__setitem__("owners", None)),
                ("trust_owners_bad_principal", lambda d: d["trust"]["owners"].__setitem__("maintainers", ["not-a-principal"])),
                ("trust_id_dir_null", lambda d: d["trust"].__setitem__("identity_directory", None)),
                ("trust_id_dir_bad_princ", lambda d: d["trust"].__setitem__("identity_directory", {"a": "bad"})),
                ("trust_payee_dir_null", lambda d: d["trust"].__setitem__("payee_directory", None)),
                ("trust_deleg_null", lambda d: d["trust"].__setitem__("grant_delegations", None)),
                ("trust_deleg_zero_sends", lambda d: d["trust"].__setitem__("grant_delegations", {"g": {"authority_group": "m", "allowed_ops": ["op"], "max_sends": 0, "scope_keys": []}})),
                ("trust_deleg_extra_key", lambda d: d["trust"].__setitem__("grant_delegations", {"g": {"authority_group": "m", "allowed_ops": ["op"], "max_sends": 1, "scope_keys": [], "extra": 1}})),
                ("trust_deleg_empty_ops", lambda d: d["trust"].__setitem__("grant_delegations", {"g": {"authority_group": "m", "allowed_ops": [], "max_sends": 1, "scope_keys": []}})),
                # expect required & optional fields (non-null invalid values + non-Option nulls)
                ("expect_status_null", lambda d: d["cases"][0]["expect"].__setitem__("status", None)),
                ("expect_vqc_str", lambda d: d["cases"][0]["expect"].__setitem__("valid_quorum_count", "invalid")),
                ("expect_vqc_bool", lambda d: d["cases"][0]["expect"].__setitem__("valid_quorum_count", True)),
                ("expect_vqc_neg", lambda d: d["cases"][0]["expect"].__setitem__("valid_quorum_count", -1)),
                ("expect_ads_str", lambda d: d["cases"][0]["expect"].__setitem__("audited_dropped_signers", "invalid")),
                ("expect_ads_bad_val", lambda d: d["cases"][0]["expect"].__setitem__("audited_dropped_signers", {"step": [123]})),
                ("expect_ads_null_vec", lambda d: d["cases"][0]["expect"].__setitem__("audited_dropped_signers", {"step": None})),
                ("expect_events_str", lambda d: d["cases"][0]["expect"].__setitem__("events_observed", "invalid")),
                ("expect_events_bool", lambda d: d["cases"][0]["expect"].__setitem__("events_observed", True)),
                ("expect_events_neg", lambda d: d["cases"][0]["expect"].__setitem__("events_observed", -1)),
                ("expect_events_int_list", lambda d: d["cases"][0]["expect"].__setitem__("events_observed", [1])),
                ("expect_derived_str", lambda d: d["cases"][0]["expect"].__setitem__("derived_for_batch", "invalid")),
                ("expect_grant_str", lambda d: d["cases"][0]["expect"].__setitem__("within_grant_limit", "invalid")),
                ("expect_grant_neg", lambda d: d["cases"][0]["expect"].__setitem__("within_grant_limit", -1)),
                ("expect_reason_bad_str", lambda d: d["cases"][0]["expect"].__setitem__("reason", "unknown_reason")),
                ("expect_reason_int", lambda d: d["cases"][0]["expect"].__setitem__("reason", 123)),
                ("expect_error_code_int", lambda d: d["cases"][0]["expect"].__setitem__("error_code", 123)),
                ("expect_outputs_list", lambda d: d["cases"][0]["expect"].__setitem__("outputs", [])),
            ]
            for label, mutate in neg_mutations:
                with self.subTest(neg=label):
                    mutated = json.loads(json.dumps(base_doc))
                    mutate(mutated)
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    s_bad, summ_bad = HARNESS.load_expected_suite(work_dir, sc01, 1)
                    self.assertIsNone(s_bad, f"{label} unexpectedly passed")
                    self.assertFalse(summ_bad["passed"], f"{label} unexpectedly passed")
                    self.assertIsNotNone(summ_bad["error"])
                    self.assertLessEqual(len(summ_bad["error"]), 500)

    def test_fixture_option_null_serde_parity_matches_rust(self):
        # Rust serde accepts explicit JSON `null` as `None` for EVERY `Option<T>` field in
        # RunMeta, Attestation, Mock, and Expect, while rejecting `null` for non-Option fields.
        sc01 = HARNESS.SCENARIOS[0]
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            doc = json.loads(sim_path.read_text(encoding="utf-8"))

            c0 = doc["cases"][0]
            c0["run_meta"]["requested_by"] = None
            c0["run_meta"]["requester_attestation"] = None
            c1 = doc["cases"][1]
            c1["run_meta"]["requested_by"] = None
            c1["run_meta"]["requester_attestation"] = {
                "nonce": "n-null-status",
                "verified": True,
                "status": None,
            }

            first_mock_key = next(iter(c0["mocks"]))
            c0["mocks"][first_mock_key].update(
                {
                    "expect_input": None,
                    "expect_mounts": None,
                    "expect_filesystem": None,
                    "latency_ms": None,
                    "present": None,
                    "value": None,
                    "decision": None,
                    "signers": None,
                    "bound_payload_digest": None,
                    "decision_proof": None,
                    "error": None,
                    "settled_observations": None,
                }
            )
            c0["expect"].update(
                {
                    "reason": None,
                    "error_code": None,
                    "outputs": None,
                    "audited_dropped_signers": None,
                    "valid_quorum_count": None,
                    "events_observed": None,
                    "derived_for_batch": None,
                    "within_grant_limit": None,
                }
            )
            sim_path.write_text(json.dumps(doc), encoding="utf-8")
            suite, summary = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite, summary)
            self.assertTrue(summary["passed"], summary)
            self.assertIsNone(suite.cases[0].reason)
            self.assertIsNone(suite.cases[0].error_code)
            self.assertEqual(suite.cases[0].outputs, {})

    def test_scaffold_mocks_enforces_simulator_mock_schema(self):
        sc05 = HARNESS.SCENARIOS[4]
        _, valid_digest = _make_valid_identity_ir(sc05.afl, tool_contract="afl.tools/1")

        # 1. Positive: real scaffold-shaped entries including `decision: null`, `signers: []`,
        #    wildcard/epoch selectors (up to u64::MAX), and flattened step result fields PASS!
        valid_mocks = {
            "pr_pub/approve_pr": {"decision": None, "signers": []},
            "loop@*/advance_phase": {"committed": None, "version": None},
            "final_kv": {"found": None, "value": None, "version": None},
            "monitor_step#poll@0": {"latency_ms": 0, "present": None, "decision_proof": None},
            f"max_epoch@{HARNESS.U64_MAX}": {
                "expect_input": None,
                "expect_mounts": None,
                "expect_filesystem": None,
                "latency_ms": None,
                "bound_payload_digest": None,
                "error": None,
                "settled_observations": None,
            },
            "rm_wt": {},
        }
        ok_res = HARNESS.validate_scaffold_mocks_output(
            _make_cmd_result(
                json.dumps([{"source": sc05.afl, "ir_digest": valid_digest, "mocks": valid_mocks}])
            ),
            sc05,
            valid_digest,
        )
        self.assertTrue(ok_res["passed"], ok_res)

        # 2. Negative: malformed selectors and malformed simulator Mock fields FAIL CLOSED.
        bad_mock_cases: list[tuple[str, dict[str, Any]]] = [
            ("latency_str", {"step": {"latency_ms": "invalid"}}),
            ("latency_neg", {"step": {"latency_ms": -1}}),
            ("latency_bool", {"step": {"latency_ms": True}}),
            ("latency_u64_over", {"step": {"latency_ms": 1 << 64}}),
            ("present_int", {"step": {"present": 1}}),
            ("present_str", {"step": {"present": "true"}}),
            ("decision_int", {"step": {"decision": 123}}),
            ("signers_int_elem", {"step": {"signers": ["ok", 123]}}),
            ("expect_input_str", {"step": {"expect_input": "not-an-object"}}),
            ("settled_obs_int", {"step": {"settled_observations": {"a": 1}}}),
            (
                "decision_proof_extra_key",
                {
                    "step": {
                        "decision_proof": {
                            "schema": "afl/sim-decision-proof@2",
                            "signatures": {},
                            "extra": 1,
                        }
                    }
                },
            ),
            (
                "decision_proof_bad_schema",
                {"step": {"decision_proof": {"schema": "wrong", "signatures": {}}}},
            ),
            (
                "decision_proof_sigs_null",
                {
                    "step": {
                        "decision_proof": {
                            "schema": "afl/sim-decision-proof@2",
                            "signatures": None,
                        }
                    }
                },
            ),
            ("bad_selector_space", {"bad selector!": {}}),
            ("bad_selector_leading_zero", {"step@01": {}}),
            ("bad_selector_epoch_overflow", {f"step@{1 << 64}": {}}),
            ("bad_selector_giant_epoch", {"step@" + "9" * 5000: {}}),
        ]
        for label, bad_mocks in bad_mock_cases:
            with self.subTest(bad_scaffold=label):
                bad_res = HARNESS.validate_scaffold_mocks_output(
                    _make_cmd_result(
                        json.dumps(
                            [{"source": sc05.afl, "ir_digest": valid_digest, "mocks": bad_mocks}]
                        )
                    ),
                    sc05,
                    valid_digest,
                )
                self.assertFalse(bad_res["passed"], bad_res)
                self.assertIsNotNone(bad_res["error"])
                self.assertLessEqual(len(bad_res["error"]), 500)

        # 3. End-to-end subprocess negative control: malformed scaffold latency_ms="invalid" fails offline run.
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_af = tmp_path / "fake-af"
            _write_fake_af_script(fake_af)
            bad_scaf_af = tmp_path / "bad-scaf-af"
            bad_scaf_af.write_text(
                f"""#!{sys.executable}
import json, subprocess, sys
args = sys.argv[1:]
proc = subprocess.run([{str(fake_af)!r}, *args], capture_output=True, text=True)
if proc.returncode == 0 and len(args) >= 4 and args[:2] == ["lang", "test"] and "--scaffold-mocks" in args:
    doc = json.loads(proc.stdout)
    doc[0]["mocks"] = {{"step": {{"latency_ms": "invalid"}}}}
    print(json.dumps(doc))
    sys.exit(0)
sys.stdout.write(proc.stdout)
sys.stderr.write(proc.stderr)
sys.exit(proc.returncode)
""",
                encoding="utf-8",
            )
            bad_scaf_af.chmod(0o755)
            out_path = tmp_path / "bad-scaf-report.json"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT),
                    "--af-bin",
                    str(bad_scaf_af),
                    "--seeds",
                    "1",
                    "--redact",
                    "--out",
                    str(out_path),
                ],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            rep = HARNESS.parse_json_strict(out_path.read_text(encoding="utf-8"), "--out")
            self.assertFalse(rep["passed"])
            self.assertFalse(rep["scenarios"][0]["scaffold_mocks"]["passed"])
            self.assertIn("latency_ms", rep["scenarios"][0]["scaffold_mocks"]["error"] or "")

    def test_canonical_json_and_report_helpers_iterative_depth_bounds(self):
        # 1. RFC 8785 canonical JSON UTF-16-BE key ordering (U+10000 surrogate pair < U+E000) & scalar checks.
        jcs = HARNESS._canonical_json_bytes({"b": 1, "a": True, "\ue000": "bmp", "\U00010000": "supp"})
        self.assertEqual(
            jcs,
            '{"a":true,"b":1,"\U00010000":"supp","\ue000":"bmp"}'.encode("utf-8"),
        )

        # 2. Exact MAX_JSON_DEPTH = 128 boundary (including empty [] and {} containers!).
        def _nest_list(depth: int) -> Any:
            val: Any = []
            for _ in range(depth - 1):
                val = [val]
            return val

        def _nest_dict(depth: int) -> Any:
            val: Any = {}
            for _ in range(depth - 1):
                val = {"a": val}
            return val

        d = HARNESS.MAX_JSON_DEPTH
        # Depth 128 empty [] and {} PASS in both _canonical_json_bytes and _dumps_serde_json.
        self.assertEqual(HARNESS._canonical_json_bytes(_nest_list(d)), (b"[" * d) + (b"]" * d))
        self.assertEqual(
            HARNESS._canonical_json_bytes(_nest_dict(d)),
            (b'{"a":' * (d - 1)) + b"{}" + (b"}" * (d - 1)),
        )
        self.assertEqual(HARNESS._dumps_serde_json(_nest_list(d)), ("[" * d) + ("]" * d))
        self.assertEqual(
            HARNESS._dumps_serde_json(_nest_dict(d)),
            ('{"a":' * (d - 1)) + "{}" + ("}" * (d - 1)),
        )

        # Depth 129 and depth 500 empty [] and {} FAIL CLOSED cleanly without RecursionError!
        for bad_depth in (d + 1, 500):
            for label, val in (
                (f"list_{bad_depth}", _nest_list(bad_depth)),
                (f"dict_{bad_depth}", _nest_dict(bad_depth)),
            ):
                with self.subTest(serializer="canonical", case=label):
                    with self.assertRaisesRegex(ValueError, "nesting depth"):
                        HARNESS._canonical_json_bytes(val)
                with self.subTest(serializer="serde", case=label):
                    with self.assertRaisesRegex(ValueError, "nesting depth"):
                        HARNESS._dumps_serde_json(val)

        # 3. Iterative _sanitize_report_value and redact_value preserve depth 128, cap empty
        #    containers at depth 129 to "<max-depth-exceeded>", and handle depth 500 without RecursionError.
        san_128 = HARNESS._sanitize_report_value(_nest_list(d))
        cur = san_128
        for _ in range(d - 1):
            cur = cur[0]
        self.assertEqual(cur, [])

        san_129 = HARNESS._sanitize_report_value(_nest_list(d + 1))
        cur = san_129
        for _ in range(d):
            cur = cur[0]
        self.assertEqual(cur, "<max-depth-exceeded>")

        san_dict_129 = HARNESS._sanitize_report_value(_nest_dict(d + 1))
        cur = san_dict_129
        for _ in range(d):
            cur = cur["a"]
        self.assertEqual(cur, "<max-depth-exceeded>")

        red_500 = HARNESS.redact_value(_nest_dict(500))
        cur = red_500
        for _ in range(d):
            cur = cur["a"]
        self.assertEqual(cur, "<max-depth-exceeded>")

        # 4. Iterative _format_bounded_value handles deep structures cleanly without RecursionError.
        deep_400 = _nest_list(400)
        self.assertIn("<list len=1>", HARNESS._format_bounded_value(deep_400))
        self.assertIsInstance(
            HARNESS._format_bounded_value(deep_400, max_depth=300), str
        )

    def test_simulation_report_verifies_expect_quorum_dropped_signers_events_and_derived_for_batch(self):
        sc01 = HARNESS.SCENARIOS[0]
        _, valid_ir_digest = _make_valid_identity_ir(sc01.afl)

        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            base_doc = json.loads(sim_path.read_text(encoding="utf-8"))

            # 1. Fixture specifying valid_quorum_count, audited_dropped_signers, and events_observed.
            doc = copy.deepcopy(base_doc)
            doc["cases"][0]["expect"]["valid_quorum_count"] = 2
            doc["cases"][0]["expect"]["audited_dropped_signers"] = {
                "gate": ["principal:bob@afactory.example"]
            }
            doc["cases"][0]["expect"]["events_observed"] = ["call_started"]
            sim_path.write_text(json.dumps(doc), encoding="utf-8")
            suite, summ = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite, summ)
            self.assertEqual(suite.cases[0].valid_quorum_count, 2)
            self.assertEqual(
                suite.cases[0].audited_dropped_signers,
                {"gate": ["principal:bob@afactory.example"]},
            )
            self.assertEqual(suite.cases[0].events_observed_names, ("call_started",))

            # Matching report PASSES.
            rep_ok = _make_sim_report(sc01, suite, seeds=1, ir_digest=valid_ir_digest)
            rep_ok["suites"][0]["cases"][0]["valid_quorum_count"] = 2
            rep_ok["suites"][0]["cases"][0]["audited_dropped_signers"] = {
                "gate": ["principal:bob@afactory.example"]
            }
            res_ok = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_ok)), sc01, suite, 1, valid_ir_digest
            )
            self.assertTrue(res_ok["passed"], res_ok)

            # Mismatched valid_quorum_count while report claims passed=True FAILS CLOSED.
            rep_bad_vqc = copy.deepcopy(rep_ok)
            rep_bad_vqc["suites"][0]["cases"][0]["valid_quorum_count"] = 1
            res_bad_vqc = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_bad_vqc)), sc01, suite, 1, valid_ir_digest
            )
            self.assertFalse(res_bad_vqc["passed"], res_bad_vqc)
            self.assertTrue(
                any("valid_quorum_count mismatch" in e for e in res_bad_vqc["errors"]),
                res_bad_vqc["errors"],
            )

            # Mismatched audited_dropped_signers while report claims passed=True FAILS CLOSED.
            rep_bad_ads = copy.deepcopy(rep_ok)
            rep_bad_ads["suites"][0]["cases"][0]["audited_dropped_signers"] = {}
            res_bad_ads = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_bad_ads)), sc01, suite, 1, valid_ir_digest
            )
            self.assertFalse(res_bad_ads["passed"], res_bad_ads)
            self.assertTrue(
                any("audited_dropped_signers mismatch" in e for e in res_bad_ads["errors"]),
                res_bad_ads["errors"],
            )

            # Missing expected event kind while report claims passed=True FAILS CLOSED.
            rep_bad_ev = copy.deepcopy(rep_ok)
            rep_bad_ev["suites"][0]["cases"][0]["events"][0]["kind"] = "step_completed"
            res_bad_ev = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_bad_ev)), sc01, suite, 1, valid_ir_digest
            )
            self.assertFalse(res_bad_ev["passed"], res_bad_ev)
            self.assertTrue(
                any("events_observed mismatch" in e for e in res_bad_ev["errors"]),
                res_bad_ev["errors"],
            )

            # 2. Non-null expect.derived_for_batch: fixture parses, but report claiming passed=True FAILS.
            doc_dfb = copy.deepcopy(base_doc)
            doc_dfb["cases"][0]["expect"]["derived_for_batch"] = {}
            sim_path.write_text(json.dumps(doc_dfb), encoding="utf-8")
            suite_dfb, _ = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite_dfb)
            self.assertTrue(suite_dfb.cases[0].derived_for_batch_present)
            rep_dfb = _make_sim_report(sc01, suite_dfb, seeds=1, ir_digest=valid_ir_digest)
            res_dfb = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_dfb)), sc01, suite_dfb, 1, valid_ir_digest
            )
            self.assertFalse(res_dfb["passed"], res_dfb)
            self.assertTrue(
                any("derived_for_batch" in e for e in res_dfb["errors"]),
                res_dfb["errors"],
            )

            # 3. Explicit null for optional expect fields preserves Rust None semantics (matches any valid value).
            doc_null = copy.deepcopy(base_doc)
            doc_null["cases"][0]["expect"].update(
                {
                    "valid_quorum_count": None,
                    "audited_dropped_signers": None,
                    "events_observed": None,
                    "derived_for_batch": None,
                }
            )
            sim_path.write_text(json.dumps(doc_null), encoding="utf-8")
            suite_null, _ = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite_null)
            self.assertIsNone(suite_null.cases[0].valid_quorum_count)
            self.assertIsNone(suite_null.cases[0].audited_dropped_signers)
            rep_null = _make_sim_report(sc01, suite_null, seeds=1, ir_digest=valid_ir_digest)
            rep_null["suites"][0]["cases"][0]["valid_quorum_count"] = 7
            rep_null["suites"][0]["cases"][0]["audited_dropped_signers"] = {
                "gate": ["principal:eve@afactory.example"]
            }
            res_null = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_null)), sc01, suite_null, 1, valid_ir_digest
            )
            self.assertTrue(res_null["passed"], res_null)

    def test_bounded_diagnostics_on_huge_expect_error_code_mismatch(self):
        sc01 = HARNESS.SCENARIOS[0]
        _, valid_ir_digest = _make_valid_identity_ir(sc01.afl)

        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            doc = json.loads(sim_path.read_text(encoding="utf-8"))
            huge_code = "E" + ("9" * 10_000)
            doc["cases"][0]["expect"]["status"] = "failed"
            doc["cases"][0]["expect"]["error_code"] = huge_code
            doc["cases"][0]["expect"].pop("outputs", None)
            sim_path.write_text(json.dumps(doc), encoding="utf-8")

            suite, summ = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite, summ)
            rep = _make_sim_report(sc01, suite, seeds=1, ir_digest=valid_ir_digest)
            rep["suites"][0]["cases"][0]["error_code"] = "E0999"

            res = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep)), sc01, suite, 1, valid_ir_digest
            )
            self.assertFalse(res["passed"])
            self.assertTrue(any("error_code mismatch" in e for e in res["errors"]), res["errors"])
            self.assertTrue(
                all(len(e) <= HARNESS.MAX_ERROR_CHARS for e in res["errors"]),
                [len(e) for e in res["errors"]],
            )
            self.assertLessEqual(len(res["error"] or ""), 750)
            self.assertNotIn("9" * 500, res["error"] or "")
            serialized = HARNESS._dumps_ascii_json(res, indent=2)
            self.assertLess(len(serialized), 4_000)

    def test_json_negative_zero_token_parses_as_neg_zero_float_matching_serde_json(self):
        # 1. Raw JSON token `-0` parses as float(-0.0) while `0` parses as int(0).
        parsed = HARNESS.parse_json_strict('{"neg_zero_tok": -0, "pos_zero": 0, "neg_zero_flt": -0.0}', "neg0")
        self.assertIs(type(parsed["neg_zero_tok"]), float)
        self.assertEqual(math.copysign(1.0, parsed["neg_zero_tok"]), -1.0)
        self.assertIs(type(parsed["pos_zero"]), int)
        self.assertEqual(parsed["pos_zero"], 0)
        self.assertIs(type(parsed["neg_zero_flt"]), float)
        self.assertEqual(math.copysign(1.0, parsed["neg_zero_flt"]), -1.0)
        self.assertEqual(HARNESS._dumps_serde_json(parsed), '{"neg_zero_tok":-0.0,"pos_zero":0,"neg_zero_flt":-0.0}')

        # 2. End-to-end compile validation starting directly from raw JSON text containing `-0`
        #    in an IR operand, paired with the exact Rust serde_json digest computed over `-0.0`!
        sc01 = HARNESS.SCENARIOS[0]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        self.assertIsNotNone(suite01)
        rust_ir_empty_digest_json = (
            '{"schema":"afl/ir@7","afl_version":1,"workflow_id":"golden_01_parallel_research",'
            '"ir_digest":"","inputs":[],"outputs":[],"opcodes":[{"path":"outputs","op":"outputs",'
            '"operands":[{"neg_zero":-0.0,"pos_zero":0}]}],"edges":[],"opt_mode":"none"}'
        )
        rust_digest = HARNESS.sha256_bytes(rust_ir_empty_digest_json.encode("utf-8"))
        closure, closure_digest = _make_valid_lock_closure(suite01.workflow_sha256)
        raw_compile_json = (
            '{"schema":' + json.dumps(HARNESS.EXPECTED_COMPILATION_SCHEMA)
            + ',"ir":{"schema":"afl/ir@7","afl_version":1,"workflow_id":"golden_01_parallel_research",'
            + '"ir_digest":' + json.dumps(rust_digest)
            + ',"inputs":[],"outputs":[],"opcodes":[{"path":"outputs","op":"outputs",'
            + '"operands":[{"neg_zero":-0,"pos_zero":0}]}],"edges":[],"opt_mode":"none"}'
            + ',"source_map":{"schema":' + json.dumps(HARNESS.EXPECTED_SOURCEMAP_SCHEMA)
            + ',"source_digest":' + json.dumps(suite01.workflow_sha256)
            + ',"ir_digest":' + json.dumps(rust_digest)
            + ',"spans":{}}'
            + ',"source":' + json.dumps(suite01.workflow_source)
            + ',"closure":' + json.dumps(closure)
            + ',"package_files":{}'
            + ',"closure_digest":' + json.dumps(closure_digest)
            + '}'
        )
        self.assertIn('"neg_zero":-0,', raw_compile_json)
        res = HARNESS.validate_compile_output(_make_cmd_result(raw_compile_json), suite01)
        self.assertTrue(res["passed"], res)
        self.assertEqual(res["ir_digest"], rust_digest)

    def test_chrono_rfc3339_parity_and_started_by_principal_validation(self):
        from datetime import datetime, timezone

        # 1. Cross-check UTC epoch millis against stdlib datetime for standard & offset timestamps.
        for ts in (
            "1970-01-01T00:00:00Z",
            "2000-02-29T12:34:56.789Z",
            "2026-01-01T00:00:00+05:30",
            "2026-07-15T23:59:59.999-07:00",
        ):
            expected_ms = int(datetime.fromisoformat(ts).timestamp() * 1000)
            self.assertEqual(HARNESS._parse_chrono_rfc3339(ts, "ts"), expected_ms)

        # 2. Fixture run_meta.start_time accepts all valid chrono::DateTime::parse_from_rfc3339 forms.
        sc01 = HARNESS.SCENARIOS[0]
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            base_doc = json.loads(sim_path.read_text(encoding="utf-8"))

            for valid_ts in (
                "2026-01-01T00:00:00z",
                "2026-01-01t00:00:00z",
                "2026-01-01 00:00:00Z",
                "2016-12-31T23:59:60Z",
                "2016-12-31T23:59:60.123456789012Z",
                "2024-02-29T12:34:56+23:59",
                "2026-01-01T00:00:00\u221205:00",
                "0000-01-01T00:00:00Z",
            ):
                with self.subTest(valid_ts=valid_ts):
                    mutated = copy.deepcopy(base_doc)
                    mutated["cases"][0]["run_meta"]["start_time"] = valid_ts
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    s_ok, summ_ok = HARNESS.load_expected_suite(work_dir, sc01, 1)
                    self.assertIsNotNone(s_ok, summ_ok)
                    self.assertTrue(summ_ok["passed"], summ_ok)

            # 3. Invalid dates/times/offsets/digits are rejected.
            for invalid_ts in (
                "2026-02-30T00:00:00Z",
                "2026-02-29T00:00:00Z",
                "2016-12-31T23:59:61Z",
                "2026-01-01T24:00:00Z",
                "2026-01-01T00:60:00Z",
                "2026-01-01T00:00:00+24:00",
                "2026-01-01T00:00:00+00:60",
                "2026-01-01T00:00:00",
                "2026-01-01T00:00:00.Z",
                "\u0662\u0660\u0662\u0666-01-01T00:00:00Z",
            ):
                with self.subTest(invalid_ts=invalid_ts):
                    mutated = copy.deepcopy(base_doc)
                    mutated["cases"][0]["run_meta"]["start_time"] = invalid_ts
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    s_bad, summ_bad = HARNESS.load_expected_suite(work_dir, sc01, 1)
                    self.assertIsNone(s_bad, f"{invalid_ts} unexpectedly passed")
                    self.assertFalse(summ_bad["passed"])

            # 4. run_meta.started_by enforces simulator principal format (`principal:[a-z0-9_.@+-]+`).
            for bad_principal in ("alice", "principal:", "principal:Alice", "principal:a b", ""):
                with self.subTest(bad_started_by=bad_principal):
                    mutated = copy.deepcopy(base_doc)
                    mutated["cases"][0]["run_meta"]["started_by"] = bad_principal
                    sim_path.write_text(json.dumps(mutated), encoding="utf-8")
                    s_bad, summ_bad = HARNESS.load_expected_suite(work_dir, sc01, 1)
                    self.assertIsNone(s_bad, f"{bad_principal!r} unexpectedly passed")
                    self.assertFalse(summ_bad["passed"])
                    self.assertIn("started_by", summ_bad["error"] or "")

    def test_iterative_json_parser_and_emit_report_avoid_stdlib_json_recursion(self):
        # 1. Verify _dumps_ascii_json matches json.dumps(..., indent=2, ensure_ascii=True, allow_nan=False)
        #    and compact json.dumps(..., ensure_ascii=True, allow_nan=False) byte-for-byte on rich reports.
        sample = {
            "passed": False,
            "count": 42,
            "ratio": -0.25,
            "empty_list": [],
            "empty_dict": {},
            "unicode": "caf\u00e9 \U0001f600",
            "nested": [{"k": [True, False, None, "a\"b\\c\n"]}],
        }
        self.assertEqual(
            HARNESS._dumps_ascii_json(sample, indent=2),
            json.dumps(sample, indent=2, ensure_ascii=True, allow_nan=False),
        )
        self.assertEqual(
            HARNESS._dumps_ascii_json(sample),
            json.dumps(sample, ensure_ascii=True, allow_nan=False),
        )

        # 2. Prove BOTH parse_json_strict and _emit_report_and_stderr NEVER call recursive
        #    json.loads / json.dumps, enforce MAX_JSON_DEPTH=128 (including empty containers),
        #    and handle hostile 5000-deep JSON and 200-deep report dicts without RecursionError!
        def _nest_list(depth: int) -> Any:
            v: Any = []
            for _ in range(depth - 1):
                v = [v]
            return v

        def _nest_dict(depth: int) -> Any:
            v: Any = {}
            for _ in range(depth - 1):
                v = {"a": v}
            return v

        d = HARNESS.MAX_JSON_DEPTH
        with (
            mock.patch("json.loads", side_effect=AssertionError("json.loads must not be called")),
            mock.patch("json.dumps", side_effect=AssertionError("json.dumps must not be called")),
        ):
            # Parser: depth 128 empty [] and {} pass; depth 129 and depth 5000 fail cleanly.
            self.assertEqual(HARNESS.parse_json_strict("[" * d + "]" * d, "l128"), _nest_list(d))
            self.assertEqual(
                HARNESS.parse_json_strict('{"a":' * (d - 1) + "{}" + "}" * (d - 1), "d128"),
                _nest_dict(d),
            )
            for bad_raw, needle in (
                ("[" * (d + 1) + "]" * (d + 1), "JSON nesting depth exceeds maximum"),
                ('{"a":' * d + "{}" + "}" * d, "JSON nesting depth exceeds maximum"),
                ("[" * 5000 + "]" * 5000, "JSON nesting depth exceeds maximum"),
                ('{"a": 1, "a": 2}', "duplicate JSON object key"),
                ("[1,]", "malformed JSON"),
                ('{"a": 1,}', "malformed JSON"),
                ("01", "malformed JSON"),
                ("-01", "malformed JSON"),
                ("NaN", "non-finite JSON constant"),
                ("Infinity", "non-finite JSON constant"),
                ("-Infinity", "non-finite JSON constant"),
                ('"\n"', "unescaped control character"),
                ('"\\ud800"', "unpaired UTF-16 surrogate"),
            ):
                with self.subTest(bad_json=bad_raw[:32]):
                    with self.assertRaisesRegex(ValueError, needle):
                        HARNESS.parse_json_strict(bad_raw, "neg")

            # Serializer: depth 128 empty [] and {} pass; depth 129 fails cleanly.
            self.assertEqual(HARNESS._dumps_ascii_json(_nest_list(d)), "[" * d + "]" * d)
            self.assertEqual(
                HARNESS._dumps_ascii_json(_nest_dict(d)),
                '{"a": ' * (d - 1) + "{}" + "}" * (d - 1),
            )
            with self.assertRaisesRegex(ValueError, "JSON nesting depth exceeds maximum"):
                HARNESS._dumps_ascii_json(_nest_list(d + 1))
            with self.assertRaisesRegex(ValueError, "JSON nesting depth exceeds maximum"):
                HARNESS._dumps_ascii_json(_nest_dict(d + 1))

            # _emit_report_and_stderr on a 200-deep hostile report dict emits pure-ASCII JSON
            # to stdout, --out, AND stderr without touching json.dumps or hitting RecursionError!
            with tempfile.TemporaryDirectory() as tmp:
                out_file = Path(tmp) / "deep-emit.json"
                stdout_buf = io.StringIO()
                stderr_buf = io.StringIO()
                deep_report = {
                    "mode": "offline",
                    "passed": False,
                    "errors": ["deep-check"],
                    "payload": _nest_list(200),
                }
                with contextlib.redirect_stdout(stdout_buf), contextlib.redirect_stderr(stderr_buf):
                    rc = HARNESS._emit_report_and_stderr(
                        deep_report,
                        out_path_str=str(out_file),
                        redact=True,
                        failure_exit_code=1,
                    )
                self.assertEqual(rc, 1)
                self.assertTrue(out_file.is_file())
                out_text = out_file.read_text(encoding="ascii")
                self.assertTrue(stdout_buf.getvalue().isascii())
                self.assertTrue(stderr_buf.getvalue().isascii())
                parsed_out = HARNESS.parse_json_strict(out_text, "--out")
                self.assertEqual(
                    HARNESS.parse_json_strict(stdout_buf.getvalue(), "stdout"), parsed_out
                )
                parsed_err = HARNESS.parse_json_strict(stderr_buf.getvalue(), "stderr")
                self.assertEqual(parsed_err["error"], "golden e2e harness failed")
                self.assertFalse(parsed_out["passed"])

    def test_sourcemap_spans_validated_against_source_bytes_utf8_and_line_col(self):
        sc01 = HARNESS.SCENARIOS[0]
        suite01, _ = HARNESS.load_expected_suite(GOLDEN_DIR, sc01, 1)
        self.assertIsNotNone(suite01)
        ir01, d01 = _make_valid_identity_ir(sc01.afl)

        # Build a multi-line, multi-byte UTF-8 source ("afl 1\n// café 😀\nworkflow x {}\n")
        utf8_src = "afl 1\n// caf\u00e9 \U0001f600 ok\nworkflow x {}\n"
        utf8_bytes = utf8_src.encode("utf-8")
        utf8_digest = HARNESS.sha256_bytes(utf8_bytes)
        pkg_src = "afl 1\n// pkg\n"
        pkg_bytes = pkg_src.encode("utf-8")

        def _compile_for(
            source_text: str,
            spans: dict[str, Any],
            *,
            suite: Any = None,
            package_files: dict[str, str] | None = None,
        ) -> dict[str, Any]:
            src_digest = HARNESS.sha256_bytes(source_text.encode("utf-8"))
            closure, closure_digest = _make_valid_lock_closure(src_digest)
            return {
                "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
                "ir": ir01,
                "source_map": {
                    "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                    "source_digest": src_digest,
                    "ir_digest": d01,
                    "spans": spans,
                },
                "source": source_text,
                "closure": closure,
                "package_files": {} if package_files is None else package_files,
                "closure_digest": closure_digest,
            }

        # Offset right after "afl 1\n// café 😀 " -> line 2, col 11 (char count, NOT UTF-8 byte count 15!)
        ok_start = utf8_bytes.index(b"ok")
        ok_end = ok_start + 2
        # Offset of "workflow" -> line 3, col 1
        wf_start = utf8_bytes.index(b"workflow")
        wf_end = wf_start + len(b"workflow")
        # Offset inside 4-byte emoji 😀 (continuation byte)
        emoji_start = utf8_bytes.index("\U0001f600".encode("utf-8"))
        mid_emoji = emoji_start + 1

        # 1. Positive controls: exact UTF-8 char column, line 3 col 1, EOF empty span, and package_files span.
        valid_spans = {
            "after_emoji": {
                "file": "utf8.afl",
                "line": 2,
                "col": 11,
                "byte_start": ok_start,
                "byte_end": ok_end,
            },
            "wf": {
                "file": "utf8.afl",
                "line": 3,
                "col": 1,
                "byte_start": wf_start,
                "byte_end": wf_end,
            },
            "eof": {
                "file": "utf8.afl",
                "line": 4,
                "col": 1,
                "byte_start": len(utf8_bytes),
                "byte_end": len(utf8_bytes),
            },
            "pkg_span": {
                "file": "pkg/helper.afl",
                "line": 2,
                "col": 1,
                "byte_start": len(b"afl 1\n"),
                "byte_end": len(pkg_bytes),
            },
        }
        ok_res = HARNESS.validate_compile_output(
            _make_cmd_result(
                json.dumps(
                    _compile_for(utf8_src, valid_spans, package_files={"pkg/helper.afl": pkg_src})
                )
            ),
            None,
        )
        self.assertTrue(ok_res["passed"], ok_res)

        # 2. Negative controls against utf8_src (matching source & IR digests).
        bad_utf8_spans: list[tuple[str, dict[str, Any]]] = [
            (
                "beyond_eof_both",
                {
                    "file": "utf8.afl",
                    "line": 1,
                    "col": 1,
                    "byte_start": len(utf8_bytes) + 1,
                    "byte_end": len(utf8_bytes) + 5,
                },
            ),
            (
                "beyond_eof_end",
                {
                    "file": "utf8.afl",
                    "line": 1,
                    "col": 1,
                    "byte_start": 0,
                    "byte_end": len(utf8_bytes) + 1,
                },
            ),
            (
                "mid_utf8_start",
                {
                    "file": "utf8.afl",
                    "line": 2,
                    "col": 9,
                    "byte_start": mid_emoji,
                    "byte_end": ok_end,
                },
            ),
            (
                "mid_utf8_end",
                {
                    "file": "utf8.afl",
                    "line": 2,
                    "col": 9,
                    "byte_start": emoji_start,
                    "byte_end": mid_emoji,
                },
            ),
            (
                "line_999999",
                {
                    "file": "utf8.afl",
                    "line": 999999,
                    "col": 1,
                    "byte_start": 0,
                    "byte_end": 5,
                },
            ),
            (
                "line_2_at_byte_0",
                {
                    "file": "utf8.afl",
                    "line": 2,
                    "col": 1,
                    "byte_start": 0,
                    "byte_end": 5,
                },
            ),
            (
                "byte_col_instead_of_char_col",
                {
                    "file": "utf8.afl",
                    "line": 2,
                    "col": 15,  # byte column instead of Unicode scalar column 11
                    "byte_start": ok_start,
                    "byte_end": ok_end,
                },
            ),
            (
                "empty_file",
                {
                    "file": "",
                    "line": 1,
                    "col": 1,
                    "byte_start": 0,
                    "byte_end": 5,
                },
            ),
        ]
        for label, bad_loc in bad_utf8_spans:
            with self.subTest(bad_span=label):
                res = HARNESS.validate_compile_output(
                    _make_cmd_result(json.dumps(_compile_for(utf8_src, {"bad": bad_loc}))),
                    None,
                )
                self.assertFalse(res["passed"], res)
                self.assertIn("invalid source_map.spans", res["error"] or "")

        # 3. With expected_suite, unknown span file (not fixture .afl and not in package_files) fails.
        res_unknown_file = HARNESS.validate_compile_output(
            _make_cmd_result(
                json.dumps(
                    _compile_for(
                        suite01.workflow_source,
                        {
                            "bad": {
                                "file": "other.afl",
                                "line": 1,
                                "col": 1,
                                "byte_start": 0,
                                "byte_end": 5,
                            }
                        },
                    )
                )
            ),
            suite01,
        )
        self.assertFalse(res_unknown_file["passed"], res_unknown_file)
        self.assertIn("unknown file", res_unknown_file["error"] or "")

    def test_simulation_report_verifies_numeric_events_observed_monitor_event_count(self):
        sc01 = HARNESS.SCENARIOS[0]
        _, valid_ir_digest = _make_valid_identity_ir(sc01.afl)

        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            sim_path = work_dir / sc01.sim
            base_doc = json.loads(sim_path.read_text(encoding="utf-8"))

            # 1. Fixture expecting numeric events_observed = 2.
            doc2 = copy.deepcopy(base_doc)
            doc2["cases"][0]["expect"]["events_observed"] = 2
            sim_path.write_text(json.dumps(doc2), encoding="utf-8")
            suite2, summ2 = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite2, summ2)
            self.assertEqual(suite2.cases[0].events_observed_count, 2)
            self.assertIsNone(suite2.cases[0].events_observed_names)

            def _rep_with_monitor_events(n: int) -> dict[str, Any]:
                rep = _make_sim_report(sc01, suite2, seeds=1, ir_digest=valid_ir_digest)
                evs = rep["suites"][0]["cases"][0]["events"]
                seq = len(evs)
                for idx in range(n):
                    evs.append(
                        {
                            "sequence": seq + idx,
                            "boot_ms": 20 + idx * 10,
                            "step": f"watch@{idx}",
                            "kind": "monitor_event",
                        }
                    )
                return rep

            # Exact count (2) PASSES.
            res_ok = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(_rep_with_monitor_events(2))),
                sc01,
                suite2,
                1,
                valid_ir_digest,
            )
            self.assertTrue(res_ok["passed"], res_ok)

            # Wrong counts (0, 1, 3) FAIL CLOSED even when report claims passed=True!
            for bad_count in (0, 1, 3):
                with self.subTest(expected=2, actual=bad_count):
                    res_bad = HARNESS.validate_simulation_report(
                        _make_cmd_result(json.dumps(_rep_with_monitor_events(bad_count))),
                        sc01,
                        suite2,
                        1,
                        valid_ir_digest,
                    )
                    self.assertFalse(res_bad["passed"], res_bad)
                    self.assertTrue(
                        any("events_observed count mismatch" in e for e in res_bad["errors"]),
                        res_bad["errors"],
                    )

            # 2. Fixture expecting numeric events_observed = 0 passes at 0 and fails at 1.
            doc0 = copy.deepcopy(base_doc)
            doc0["cases"][0]["expect"]["events_observed"] = 0
            sim_path.write_text(json.dumps(doc0), encoding="utf-8")
            suite0, _ = HARNESS.load_expected_suite(work_dir, sc01, 1)
            self.assertIsNotNone(suite0)
            self.assertEqual(suite0.cases[0].events_observed_count, 0)
            rep_zero = _make_sim_report(sc01, suite0, seeds=1, ir_digest=valid_ir_digest)
            self.assertTrue(
                HARNESS.validate_simulation_report(
                    _make_cmd_result(json.dumps(rep_zero)), sc01, suite0, 1, valid_ir_digest
                )["passed"]
            )
            rep_one = copy.deepcopy(rep_zero)
            rep_one["suites"][0]["cases"][0]["events"].append(
                {"sequence": 2, "boot_ms": 20, "step": "watch@0", "kind": "monitor_event"}
            )
            res_zero_bad = HARNESS.validate_simulation_report(
                _make_cmd_result(json.dumps(rep_one)), sc01, suite0, 1, valid_ir_digest
            )
            self.assertFalse(res_zero_bad["passed"], res_zero_bad)
            self.assertTrue(
                any("events_observed count mismatch" in e for e in res_zero_bad["errors"]),
                res_zero_bad["errors"],
            )

    def test_tool_contract_extractor_matches_afl_lexer_and_parser_rules(self):
        # 1. Positive direct lexer/parser header checks (including adjacent string literal).
        for label, src, expected in (
            ("adjacent_quote", 'afl 1\ntool_contract"afl.tools/1"\nworkflow x {}\n', "afl.tools/1"),
            (
                "comments_and_blank_lines",
                '// header comment\n\nafl 1 // version\n\n// gap\ntool_contract"afl.tools/1" // trailing\nworkflow x {}\n',
                "afl.tools/1",
            ),
            ("crlf_adjacent", 'afl 1\r\ntool_contract"afl.tools/1"\r\nworkflow x {}\r\n', "afl.tools/1"),
            ("eof_after_contract", 'afl 1\ntool_contract"afl.tools/1"', "afl.tools/1"),
            ("spaced_contract", 'afl 1\ntool_contract \t "afl.tools/1"\nworkflow x {}\n', "afl.tools/1"),
            ("no_contract", "afl 1\n// comment\nworkflow x {}\n", None),
            ("bare_afl_1_eof", "afl 1", None),
        ):
            with self.subTest(valid_header=label):
                self.assertEqual(HARNESS._extract_source_tool_contract(src), expected)

        # 2. Negative header checks rejected by AFL lexer/parser.
        for label, bad_src in (
            ("wrong_contract", 'afl 1\ntool_contract"afl.tools/2"\n'),
            ("newline_before_string", 'afl 1\ntool_contract\n"afl.tools/1"\n'),
            ("comment_newline_before_string", 'afl 1\ntool_contract // c\n"afl.tools/1"\n'),
            ("missing_newline_after_afl_1", 'afl 1 tool_contract "afl.tools/1"\n'),
            ("missing_newline_after_contract", 'afl 1\ntool_contract"afl.tools/1" workflow x {}\n'),
            ("unsupported_version", "afl 2\nworkflow x {}\n"),
            ("unterminated_string", 'afl 1\ntool_contract"afl.tools/1\n'),
        ):
            with self.subTest(invalid_header=label):
                with self.assertRaises(ValueError):
                    HARNESS._extract_source_tool_contract(bad_src)

        # 3. Fixture-to-compile integration: fixture with `afl 1\ntool_contract"afl.tools/1"\n`
        #    extracts expected_tool_contract="afl.tools/1" and passes compile validation!
        sc05 = HARNESS.SCENARIOS[4]
        with tempfile.TemporaryDirectory() as tmp:
            work_dir = Path(tmp) / "suite"
            _copy_writable_tree(GOLDEN_DIR, work_dir)
            afl_path = work_dir / sc05.afl
            orig_afl = afl_path.read_text(encoding="utf-8")
            adj_afl = orig_afl.replace('tool_contract "afl.tools/1"', 'tool_contract"afl.tools/1"', 1)
            self.assertNotEqual(adj_afl, orig_afl)
            afl_path.write_text(adj_afl, encoding="utf-8")

            suite, summ = HARNESS.load_expected_suite(work_dir, sc05, 1)
            self.assertIsNotNone(suite, summ)
            self.assertEqual(suite.expected_tool_contract, "afl.tools/1")

            ir05, d05 = _make_valid_identity_ir(sc05.afl, tool_contract="afl.tools/1")
            closure, closure_digest = _make_valid_lock_closure(suite.workflow_sha256)
            compile_doc = {
                "schema": HARNESS.EXPECTED_COMPILATION_SCHEMA,
                "ir": ir05,
                "source_map": {
                    "schema": HARNESS.EXPECTED_SOURCEMAP_SCHEMA,
                    "source_digest": suite.workflow_sha256,
                    "ir_digest": d05,
                    "spans": {
                        "header": {
                            "file": sc05.afl,
                            "line": 1,
                            "col": 1,
                            "byte_start": 0,
                            "byte_end": 5,
                        }
                    },
                },
                "source": suite.workflow_source,
                "closure": closure,
                "package_files": {},
                "closure_digest": closure_digest,
            }
            comp_res = HARNESS.validate_compile_output(
                _make_cmd_result(json.dumps(compile_doc)), suite
            )
            self.assertTrue(comp_res["passed"], comp_res)


if __name__ == "__main__":
    unittest.main()
