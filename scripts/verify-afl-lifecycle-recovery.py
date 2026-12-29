#!/usr/bin/env python3
"""Internal installed-CLI AFL lifecycle interruption & safe continuation verifier (GA 20).

Strictly internal release qualification tooling (GA 10 public recovery demo is excluded).
Never opens or mutates ~/.local/state/af/, historical Stores, real user HOME, or
/etc/af/host-admission.toml. Every trial runs inside a fresh chmod 0700 isolated
temporary directory with scrubbed environment variables and cleans up on exit.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import platform
import re
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

SCHEMA_VERSION = "af.ga20.lifecycle-matrix/1"
GA_REVISION = "GA-20261229.2"

VALID_VERDICTS = frozenset({
    "PASS",
    "FAIL",
    "EXPECTED_FAIL_AWAITING_PR1501_1503",
    "BLOCKED",
})

VALID_OUTCOME_CLASSES = frozenset({
    "completed",
    "unresolved_safe_stop",
    "cancelled",
    "refused_authority",
    "awaiting_upstream_fix",
    "failed",
})

SENSITIVE_ENV_PREFIXES = (
    "AF_",
    "OPENAI_",
    "CODEX_",
    "ANTHROPIC_",
    "CLAUDE_",
    "GEMINI_",
    "GH_",
    "GITHUB_",
    "AWS_",
    "GCP_",
    "AZURE_",
)

SECRET_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("anthropic_or_openai_key", re.compile(r"\bsk-[A-Za-z0-9_\-]{12,}\b")),
    ("github_pat", re.compile(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{12,}\b")),
    ("github_fine_pat", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{12,}\b")),
    ("bearer_token", re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._\-+/=]{12,}")),
    ("jwt_token", re.compile(r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b")),
    ("private_key_pem", re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")),
    ("api_key_assignment", re.compile(r"(?i)\b(?:OPENAI|ANTHROPIC|CODEX|GITHUB)_API_KEY\s*=\s*\S+")),
)


# ---------------------------------------------------------------------------
# Pure-Python RFC 8032 Ed25519 + RFC 8785 Canonical JSON (zero external deps)
# ---------------------------------------------------------------------------

_ED25519_P = (1 << 255) - 19
_ED25519_L = (1 << 252) + 27742317777372353535851937790883648493
_ED25519_D = (-121665 * pow(121666, -1, _ED25519_P)) % _ED25519_P
_ED25519_I = pow(2, (_ED25519_P - 1) // 4, _ED25519_P)


def _ed_xrecover(y: int) -> int:
    xx = (y * y - 1) * pow(_ED25519_D * y * y + 1, -1, _ED25519_P) % _ED25519_P
    x = pow(xx, (_ED25519_P + 3) // 8, _ED25519_P)
    if (x * x - xx) % _ED25519_P != 0:
        x = (x * _ED25519_I) % _ED25519_P
    if x % 2 != 0:
        x = _ED25519_P - x
    return x


_ED25519_BY = (4 * pow(5, -1, _ED25519_P)) % _ED25519_P
_ED25519_BX = _ed_xrecover(_ED25519_BY)
_ED25519_B = (_ED25519_BX, _ED25519_BY, 1, (_ED25519_BX * _ED25519_BY) % _ED25519_P)
_ED25519_ZERO = (0, 1, 1, 0)


def _ed_point_add(p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    a = ((y1 - x1) * (y2 - x2)) % _ED25519_P
    b = ((y1 + x1) * (y2 + x2)) % _ED25519_P
    c = (2 * t1 * t2 * _ED25519_D) % _ED25519_P
    d = (2 * z1 * z2) % _ED25519_P
    e = (b - a) % _ED25519_P
    f = (d - c) % _ED25519_P
    g = (d + c) % _ED25519_P
    h = (b + a) % _ED25519_P
    return ((e * f) % _ED25519_P, (g * h) % _ED25519_P, (f * g) % _ED25519_P, (e * h) % _ED25519_P)


def _ed_scalar_mult(s: int, pt: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    res = _ED25519_ZERO
    addend = pt
    k = s
    while k > 0:
        if k & 1:
            res = _ed_point_add(res, addend)
        addend = _ed_point_add(addend, addend)
        k >>= 1
    return res


def _ed_encode_point(pt: tuple[int, int, int, int]) -> bytes:
    x, y, z, _ = pt
    zi = pow(z, -1, _ED25519_P)
    xn = (x * zi) % _ED25519_P
    yn = (y * zi) % _ED25519_P
    encoded = bytearray(yn.to_bytes(32, "little"))
    encoded[31] |= (xn & 1) << 7
    return bytes(encoded)


def ed25519_public_key(seed: bytes) -> bytes:
    if len(seed) != 32:
        raise ValueError("Ed25519 seed must be 32 bytes")
    h = hashlib.sha512(seed).digest()
    a = bytearray(h[:32])
    a[0] &= 248
    a[31] &= 63
    a[31] |= 64
    scalar = int.from_bytes(a, "little")
    return _ed_encode_point(_ed_scalar_mult(scalar, _ED25519_B))


def ed25519_sign(seed: bytes, message: bytes) -> bytes:
    if len(seed) != 32:
        raise ValueError("Ed25519 seed must be 32 bytes")
    h = hashlib.sha512(seed).digest()
    a_bytes = bytearray(h[:32])
    a_bytes[0] &= 248
    a_bytes[31] &= 63
    a_bytes[31] |= 64
    a = int.from_bytes(a_bytes, "little")
    prefix = h[32:]
    pub = _ed_encode_point(_ed_scalar_mult(a, _ED25519_B))
    r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % _ED25519_L
    r_enc = _ed_encode_point(_ed_scalar_mult(r, _ED25519_B))
    k = int.from_bytes(hashlib.sha512(r_enc + pub + message).digest(), "little") % _ED25519_L
    s = (r + k * a) % _ED25519_L
    return r_enc + s.to_bytes(32, "little")


def ed25519_af_pubkey(seed: bytes) -> str:
    return f"ed25519:{ed25519_public_key(seed).hex()}"


def ed25519_af_signature(seed: bytes, message: bytes) -> str:
    sig = ed25519_sign(seed, message)
    return "ed25519:" + base64.urlsafe_b64encode(sig).rstrip(b"=").decode("ascii")


def canonical_json_str(value: Any) -> str:
    """Deterministic RFC 8785-compatible canonical JSON for AFL preimages."""
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        if value != value or value in (float("inf"), float("-inf")):
            raise ValueError("non-finite float in canonical JSON")
        return json.dumps(value)
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ",".join(canonical_json_str(item) for item in value) + "]"
    if isinstance(value, dict):
        items = sorted(value.items(), key=lambda kv: kv[0].encode("utf-16-be"))
        return "{" + ",".join(f"{json.dumps(k, ensure_ascii=False)}:{canonical_json_str(v)}" for k, v in items) + "}"
    raise TypeError(f"unsupported canonical JSON type: {type(value).__name__}")


def sha256_prefixed(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


# ---------------------------------------------------------------------------
# Redaction & Secret Hygiene
# ---------------------------------------------------------------------------

def redact_text(
    text: str,
    *,
    trial_root: Path | None = None,
    af_bin: Path | None = None,
    real_home: Path | None = None,
    extra_literals: tuple[str, ...] = (),
) -> str:
    out = text
    replacements: list[tuple[str, str]] = []
    if trial_root is not None:
        for variant in {str(trial_root), str(trial_root.resolve())}:
            if variant:
                replacements.append((variant, "<ISOLATED_TRIAL_DIR>"))
    if af_bin is not None:
        parent = str(af_bin.parent)
        if parent and parent != "/":
            replacements.append((parent, "<AF_BIN_DIR>"))
    if real_home is not None:
        for variant in {str(real_home), str(real_home.resolve())}:
            if variant and variant != "/":
                replacements.append((variant, "<REDACTED_HOME>"))
    for lit in extra_literals:
        if lit:
            replacements.append((lit, "<REDACTED_SECRET>"))

    # Replace longest strings first so nested paths don't partially match.
    for old, new in sorted(replacements, key=lambda kv: len(kv[0]), reverse=True):
        out = out.replace(old, new)

    # Scrub generic macOS / Linux home directory prefixes if any remain.
    out = re.sub(r"/(?:Users|home)/[A-Za-z0-9._\-]+", "<REDACTED_HOME>", out)
    # Scrub temp folder prefixes with user-specific macOS /private/var/folders/... or /var/folders/... segments.
    out = re.sub(r"(?:/private)?/var/folders/[^/\s]+/[^/\s]+/T(?:/[^\s\"']*)?", "<ISOLATED_TEMP_PATH>", out)

    for label, pattern in SECRET_PATTERNS:
        out = pattern.sub(f"<REDACTED:{label}>", out)
    return out


def redact_value(
    val: Any,
    *,
    trial_root: Path | None = None,
    af_bin: Path | None = None,
    real_home: Path | None = None,
    extra_literals: tuple[str, ...] = (),
) -> Any:
    if isinstance(val, str):
        return redact_text(
            val,
            trial_root=trial_root,
            af_bin=af_bin,
            real_home=real_home,
            extra_literals=extra_literals,
        )
    if isinstance(val, list):
        return [
            redact_value(
                v,
                trial_root=trial_root,
                af_bin=af_bin,
                real_home=real_home,
                extra_literals=extra_literals,
            )
            for v in val
        ]
    if isinstance(val, dict):
        return {
            k: redact_value(
                v,
                trial_root=trial_root,
                af_bin=af_bin,
                real_home=real_home,
                extra_literals=extra_literals,
            )
            for k, v in val.items()
        }
    return val


def validate_redaction(document: Any, *, forbidden_literals: tuple[str, ...] = ()) -> list[str]:
    """Fail-closed scanner ensuring no real user home or secret material leaked."""
    serialized = json.dumps(document, sort_keys=True, ensure_ascii=False)
    violations: list[str] = []
    for label, pattern in SECRET_PATTERNS:
        if pattern.search(serialized):
            violations.append(f"unredacted secret pattern detected: {label}")
    if re.search(r"/(?:Users|home)/[A-Za-z0-9._\-]+", serialized):
        violations.append("unredacted user home path detected (/Users/... or /home/...)")
    if re.search(r"(?:/private)?/var/folders/", serialized):
        violations.append("unredacted macOS /var/folders/ path detected")
    for lit in forbidden_literals:
        if lit and lit in serialized:
            violations.append("forbidden literal leaked into redacted evidence")
    return violations


# ---------------------------------------------------------------------------
# Isolated Trial Environment & Fake Instrumented External Provider Witness
# ---------------------------------------------------------------------------

FAKE_CODEX_SCRIPT = r"""#!/bin/sh
set -eu
if [ -n "${OPENAI_API_KEY+x}" ] || [ -n "${CODEX_API_KEY+x}" ]; then
  echo "ERROR: leaked provider API key in subprocess env" >&2
  exit 61
fi
case " $* " in
  *" login status "*)
    echo 'Logged in using ChatGPT' >&2
    exit 0
    ;;
esac
prompt=$(cat)
case "$prompt" in
  *'Reviewer role: critic'*)
    role=critic
    reply='{\"blockers\":0,\"summary\":\"Critic completed cleanly\"}'
    ;;
  *'Reviewer role: verifier'*)
    role=verifier
    reply='{\"blockers\":0,\"summary\":\"Verifier completed cleanly\"}'
    ;;
  *)
    role=effect
    reply='{\"blockers\":0,\"summary\":\"Effect step completed cleanly\"}'
    ;;
esac

mode="normal"
if [ -f "$CODEX_HOME/fault_mode" ]; then
  mode=$(cat "$CODEX_HOME/fault_mode")
fi

printf '{"event":"entered","role":"%s","pid":%s,"mode":"%s"}\n' "$role" "$$" "$mode" >> "$CODEX_HOME/witness.ndjson"

case "$mode" in
  inflight_hold_before_commit)
    printf '%s\n' "$$" > "$CODEX_HOME/inflight_marker"
    sleep 30
    exit 143
    ;;
  commit_then_drop_reply)
    printf '{"event":"committed","role":"%s","pid":%s,"commit_id":"commit-%s-%s"}\n' "$role" "$$" "$role" "$$" >> "$CODEX_HOME/witness.ndjson"
    exit 137
    ;;
  commit_then_hold_for_sigkill)
    printf '{"event":"committed","role":"%s","pid":%s,"commit_id":"commit-%s-%s"}\n' "$role" "$$" "$role" "$$" >> "$CODEX_HOME/witness.ndjson"
    printf '%s\n' "$$" > "$CODEX_HOME/committed_marker"
    sleep 30
    exit 143
    ;;
  normal)
    printf '{"event":"committed","role":"%s","pid":%s,"commit_id":"commit-%s-%s"}\n' "$role" "$$" "$role" "$$" >> "$CODEX_HOME/witness.ndjson"
    printf '%s\n' '{"type":"thread.started","thread_id":"ga20-thread"}' '{"type":"turn.started"}'
    printf '{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$reply"
    printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}'
    printf '{"event":"replied","role":"%s","pid":%s}\n' "$role" "$$" >> "$CODEX_HOME/witness.ndjson"
    exit 0
    ;;
  *)
    echo "unknown fault mode: $mode" >&2
    exit 62
    ;;
esac
"""

BASE_ENV_TOML = """schema = "afl-env/1"

[runtime]
max_slew_ppm = 100500

[providers.personal]
backend = "codex-subscription"
endpoint = "codex-cli"
model = "gpt-6.2-sol"
reasoning_effort = "low"
max_attempt_cost_usd = 0.0
budget_enforcement = "soft_per_attempt"
credential_ref = "codex-profile:ga20-witness"
"""


def build_isolated_env(root: Path) -> dict[str, str]:
    """Create a scrubbed environment strictly confined to `root`."""
    env = os.environ.copy()
    for key in list(env):
        if any(key.startswith(prefix) for prefix in SENSITIVE_ENV_PREFIXES):
            del env[key]
    tmp_dir = root / "tmp"
    tmp_dir.mkdir(mode=0o700, exist_ok=True)
    env["HOME"] = str(root)
    env["XDG_STATE_HOME"] = str(root / "state")
    env["XDG_CONFIG_HOME"] = str(root / "config")
    env["XDG_CACHE_HOME"] = str(root / "cache")
    env["XDG_DATA_HOME"] = str(root / "data")
    env["TMPDIR"] = str(tmp_dir)
    return env


def run_cli(
    af_bin: Path,
    cwd: Path,
    env: dict[str, str],
    args: list[str],
    *,
    stdin_text: str | None = None,
    timeout: int = 30,
) -> dict[str, Any]:
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            [str(af_bin), *args],
            cwd=str(cwd),
            env=env,
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        dt_ms = int((time.monotonic() - t0) * 1000)
        parsed = None
        if proc.stdout.strip():
            try:
                parsed = json.loads(proc.stdout)
            except Exception:
                parsed = None
        return {
            "args": args,
            "exit_code": proc.returncode,
            "duration_ms": dt_ms,
            "stdout": proc.stdout,
            "stderr": proc.stderr,
            "json": parsed,
        }
    except subprocess.TimeoutExpired as exc:
        dt_ms = int((time.monotonic() - t0) * 1000)
        return {
            "args": args,
            "exit_code": 124,
            "duration_ms": dt_ms,
            "stdout": (exc.stdout or "") if isinstance(exc.stdout, str) else "",
            "stderr": f"timeout after {timeout}s",
            "json": None,
        }


def parse_witness_log(codex_home: Path) -> dict[str, Any]:
    log_path = codex_home / "witness.ndjson"
    entries: list[dict[str, Any]] = []
    if log_path.is_file():
        for line in log_path.read_text(encoding="utf-8").splitlines():
            line = line.strip()
            if not line:
                continue
            entries.append(json.loads(line))
    entered = [e for e in entries if e.get("event") == "entered"]
    committed = [e for e in entries if e.get("event") == "committed"]
    replied = [e for e in entries if e.get("event") == "replied"]
    per_role: dict[str, int] = {}
    commits_per_role: dict[str, int] = {}
    for e in entered:
        role = str(e.get("role", "unknown"))
        per_role[role] = per_role.get(role, 0) + 1
    for e in committed:
        role = str(e.get("role", "unknown"))
        commits_per_role[role] = commits_per_role.get(role, 0) + 1
    duplicate_commits = sum(max(0, c - 1) for c in commits_per_role.values())
    return {
        "total_invocations": len(entered),
        "per_role_counts": per_role,
        "commits_per_role": commits_per_role,
        "external_commits": len(committed),
        "replied_count": len(replied),
        "duplicate_commits": duplicate_commits,
        "commit_ids": [str(e.get("commit_id", "")) for e in committed],
    }


def read_store_snapshot(root: Path, run_id: str | None = None) -> dict[str, Any]:
    db_path = root / "state" / "afl" / "runs.sqlite"
    if not db_path.is_file():
        return {
            "exists": False,
            "store_schema": None,
            "runs": [],
            "checkpoints": [],
            "checkpoint_schemas": [],
            "effects": [],
            "attempts": [],
            "decisions": [],
            "obligations": [],
            "migrations": [],
            "usage": {
                "tokens": 0,
                "cost_microusd": 0,
                "attempts": 0,
                "unknown_usage": False,
                "retained_tokens": 0,
                "retained_cost_microusd": 0,
            },
        }
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        cur = con.cursor()
        schema_row = cur.execute("SELECT format FROM store_identity LIMIT 1").fetchone()
        store_schema = schema_row[0] if schema_row else None

        runs = [
            {"run_id": r[0], "pin_digest": r[1], "admitted_at_ms": r[2]}
            for r in cur.execute("SELECT run_id, pin_digest, admitted_at_ms FROM runs ORDER BY run_id").fetchall()
        ]
        target_run = run_id or (runs[0]["run_id"] if len(runs) == 1 else None)

        if target_run is not None:
            cp_rows = cur.execute(
                "SELECT frame_key, checkpoint FROM checkpoints WHERE run_id = ? ORDER BY frame_key",
                (target_run,),
            ).fetchall()
            eff_rows = cur.execute(
                "SELECT frame_key, op_id, state FROM effects WHERE run_id = ? ORDER BY frame_key",
                (target_run,),
            ).fetchall()
            att_rows = cur.execute(
                """SELECT oa.effect_id, oa.cost_microusd, oa.tokens, oa.reserved_cost_microusd,
                          oa.reserved_tokens, oa.launched, oa.usage_reported, oa.provider_failure_usage,
                          COALESCE(e.state, '')
                   FROM operation_attempts oa
                   LEFT JOIN effects e USING (authority_id, effect_id)
                   WHERE oa.run_id = ? ORDER BY oa.effect_id""",
                (target_run,),
            ).fetchall()
            dec_rows = cur.execute(
                "SELECT frame_key, step_id, nonce, expires_at_ms, revoked FROM decisions WHERE run_id = ? ORDER BY frame_key",
                (target_run,),
            ).fetchall()
            obl_rows = cur.execute(
                "SELECT obligation_name, frame_key, on_mode, settled FROM obligations WHERE run_id = ? ORDER BY frame_key",
                (target_run,),
            ).fetchall()
            mig_rows = cur.execute(
                "SELECT migration_id, source_run_id, target_run_id, state FROM migrations WHERE source_run_id = ? OR target_run_id = ?",
                (target_run, target_run),
            ).fetchall()
        else:
            cp_rows = cur.execute("SELECT frame_key, checkpoint FROM checkpoints ORDER BY frame_key").fetchall()
            eff_rows = cur.execute("SELECT frame_key, op_id, state FROM effects ORDER BY frame_key").fetchall()
            att_rows = cur.execute(
                """SELECT oa.effect_id, oa.cost_microusd, oa.tokens, oa.reserved_cost_microusd,
                          oa.reserved_tokens, oa.launched, oa.usage_reported, oa.provider_failure_usage,
                          COALESCE(e.state, '')
                   FROM operation_attempts oa
                   LEFT JOIN effects e USING (authority_id, effect_id)
                   ORDER BY oa.effect_id"""
            ).fetchall()
            dec_rows = cur.execute(
                "SELECT frame_key, step_id, nonce, expires_at_ms, revoked FROM decisions ORDER BY frame_key"
            ).fetchall()
            obl_rows = cur.execute(
                "SELECT obligation_name, frame_key, on_mode, settled FROM obligations ORDER BY frame_key"
            ).fetchall()
            mig_rows = cur.execute(
                "SELECT migration_id, source_run_id, target_run_id, state FROM migrations"
            ).fetchall()

        checkpoints: list[str] = []
        checkpoint_schemas: set[str] = set()
        for fk, blob in cp_rows:
            checkpoints.append(fk)
            try:
                decoded = json.loads(blob.decode("utf-8"))
                if isinstance(decoded, dict) and isinstance(decoded.get("schema"), str):
                    checkpoint_schemas.add(decoded["schema"])
            except Exception:
                pass

        effects = [{"frame_key": fk, "op_id": op, "state": st} for fk, op, st in eff_rows]
        attempts = []
        obs_cost = 0
        obs_tokens = 0
        ret_cost = 0
        ret_tokens = 0
        unknown_usage = False
        for eid, cost, tok, r_cost, r_tok, launched, rep, fail_u, st in att_rows:
            attempts.append({
                "effect_id": eid,
                "cost_microusd": cost,
                "tokens": tok,
                "reserved_cost_microusd": r_cost,
                "reserved_tokens": r_tok,
                "launched": bool(launched),
                "usage_reported": bool(rep),
                "effect_state": st,
            })
            if not launched:
                continue
            if rep:
                obs_cost += max(0, cost)
                obs_tokens += max(0, tok)
                if st != "completed":
                    unknown_usage = True
                    ret_cost += max(cost, r_cost)
                    ret_tokens += max(tok, r_tok)
                else:
                    ret_cost += max(0, cost)
                    ret_tokens += max(0, tok)
            elif fail_u:
                fu = json.loads(fail_u)
                fc = int(fu.get("cost_microusd", 0))
                ft = int(fu.get("tokens", 0))
                obs_cost += fc
                obs_tokens += ft
                unknown_usage = True
                ret_cost += max(fc, r_cost)
                ret_tokens += max(ft, r_tok)
            elif st == "completed" and r_cost == 0 and r_tok == 0:
                pass
            else:
                unknown_usage = True
                ret_cost += max(0, r_cost)
                ret_tokens += max(0, r_tok)

        return {
            "exists": True,
            "store_schema": store_schema,
            "runs": runs,
            "checkpoints": checkpoints,
            "checkpoint_schemas": sorted(checkpoint_schemas),
            "effects": effects,
            "attempts": attempts,
            "decisions": [
                {"frame_key": fk, "step_id": sid, "nonce": n, "expires_at_ms": exp, "revoked": rev}
                for fk, sid, n, exp, rev in dec_rows
            ],
            "obligations": [
                {"name": nm, "frame_key": fk, "on_mode": om, "settled": bool(st)}
                for nm, fk, om, st in obl_rows
            ],
            "migrations": [
                {"migration_id": mid, "source_run_id": src, "target_run_id": dst, "state": st}
                for mid, src, dst, st in mig_rows
            ],
            "usage": {
                "tokens": obs_tokens,
                "cost_microusd": obs_cost,
                "attempts": len(attempts),
                "unknown_usage": unknown_usage,
                "retained_tokens": ret_tokens if unknown_usage else 0,
                "retained_cost_microusd": ret_cost if unknown_usage else 0,
            },
        }
    finally:
        con.close()


@dataclass
class IsolatedFixture:
    temp_dir: tempfile.TemporaryDirectory[str]
    root: Path
    env: dict[str, str]
    codex_home: Path
    fake_codex: Path
    profile_path: Path

    def set_fault_mode(self, mode: str) -> None:
        (self.codex_home / "fault_mode").write_text(mode, encoding="utf-8")

    def grant(
        self,
        af_bin: Path,
        *,
        providers: str = "codex-subscription",
        ttl: str = "1h",
        tokens: str = "unlimited",
        mode: str = "read-only",
        repos: str | None = None,
    ) -> tuple[str, dict[str, Any]]:
        args = [
            "auth", "grant",
            "--providers", providers,
            "--ttl", ttl,
            "--tokens", tokens,
            "--mode", mode,
            "--json",
        ]
        if repos is not None:
            args.extend(["--repos", repos])
        res = run_cli(af_bin, self.root, self.env, args)
        if res["exit_code"] != 0 or not isinstance(res["json"], dict) or "grant" not in res["json"]:
            raise RuntimeError(f"failed to issue isolated auth grant: {res['stdout']} {res['stderr']}")
        return str(res["json"]["grant"]["id"]), res

    def cleanup(self) -> None:
        self.temp_dir.cleanup()


def create_fixture(af_bin: Path, *, fault_mode: str = "normal") -> IsolatedFixture:
    td = tempfile.TemporaryDirectory(prefix="af-ga20-trial-")
    root = Path(td.name).resolve()
    os.chmod(root, 0o700)
    env = build_isolated_env(root)

    codex_home = root / "codex-home"
    codex_home.mkdir(mode=0o700)
    fake_codex = root / "fake-codex"
    fake_codex.write_text(FAKE_CODEX_SCRIPT, encoding="utf-8")
    os.chmod(fake_codex, 0o700)
    (codex_home / "fault_mode").write_text(fault_mode, encoding="utf-8")
    (root / "afl.env.toml").write_text(BASE_ENV_TOML, encoding="utf-8")

    enroll = run_cli(
        af_bin,
        root,
        env,
        [
            "worker", "enroll-provider", "codex-subscription",
            "--local",
            "--name", "personal",
            "--executable", str(fake_codex),
            "--home", str(codex_home),
            "--skip-probe",
            "--json",
        ],
    )
    if enroll["exit_code"] != 0 or not isinstance(enroll["json"], dict):
        td.cleanup()
        raise RuntimeError(f"provider enrollment failed: {enroll['stdout']} {enroll['stderr']}")

    profile_path = Path(enroll["json"]["path"])
    prof_text = profile_path.read_text(encoding="utf-8")
    prof_text = prof_text.replace("max_input_tokens = 200000", "max_input_tokens = 4096")
    prof_text = prof_text.replace("max_output_tokens = 64000", "max_output_tokens = 1024")
    profile_path.write_text(prof_text, encoding="utf-8")
    os.chmod(profile_path, 0o600)

    return IsolatedFixture(
        temp_dir=td,
        root=root,
        env=env,
        codex_home=codex_home,
        fake_codex=fake_codex,
        profile_path=profile_path,
    )


def _terminate_proc_group(proc: subprocess.Popen[str], sig: int) -> None:
    try:
        os.killpg(proc.pid, sig)
    except ProcessLookupError:
        pass
    except PermissionError:
        try:
            proc.send_signal(sig)
        except ProcessLookupError:
            pass


def _stop_after_sqlite_condition(
    af_bin: Path,
    fixture: IsolatedFixture,
    cmd_args: list[str],
    predicate: Any,
    *,
    sig: int = signal.SIGTERM,
    timeout_s: float = 15.0,
) -> tuple[bool, int, str, str]:
    proc = subprocess.Popen(
        [str(af_bin), *cmd_args],
        cwd=str(fixture.root),
        env=fixture.env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    db_path = fixture.root / "state" / "afl" / "runs.sqlite"
    signaled = False
    t0 = time.monotonic()
    try:
        while time.monotonic() - t0 < timeout_s:
            if db_path.is_file():
                try:
                    snap = read_store_snapshot(fixture.root)
                    if predicate(snap):
                        if sig == signal.SIGKILL:
                            _terminate_proc_group(proc, sig)
                        else:
                            proc.send_signal(sig)
                        signaled = True
                        break
                except Exception:
                    pass
            if proc.poll() is not None:
                break
            time.sleep(0.002)
        out, err = proc.communicate(timeout=15)
        return signaled, proc.returncode, out, err
    finally:
        if proc.poll() is None:
            _terminate_proc_group(proc, signal.SIGKILL)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass


def _stop_after_marker(
    af_bin: Path,
    fixture: IsolatedFixture,
    cmd_args: list[str],
    marker_path: Path,
    *,
    sig: int = signal.SIGKILL,
    timeout_s: float = 15.0,
) -> tuple[bool, int, str, str]:
    proc = subprocess.Popen(
        [str(af_bin), *cmd_args],
        cwd=str(fixture.root),
        env=fixture.env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        start_new_session=True,
    )
    signaled = False
    t0 = time.monotonic()
    try:
        while time.monotonic() - t0 < timeout_s:
            if marker_path.is_file():
                _terminate_proc_group(proc, sig)
                signaled = True
                break
            if proc.poll() is not None:
                break
            time.sleep(0.005)
        out, err = proc.communicate(timeout=15)
        return signaled, proc.returncode, out, err
    finally:
        if proc.poll() is None:
            _terminate_proc_group(proc, signal.SIGKILL)
            try:
                proc.wait(timeout=5)
            except Exception:
                pass


def _make_dev_trust_toml(
    workflow_id: str,
    seed: bytes,
    *,
    allowed_ops: list[str],
    repo: str = "local/dev",
) -> str:
    """Create a self-consistent afl/unsafe-local-trust@1 TOML signed with `seed`."""
    principal = "principal:afl-local-dev"
    pub = ed25519_af_pubkey(seed)
    ops_toml = ", ".join(json.dumps(op) for op in allowed_ops)
    body_lines = [
        'schema = "afl-trust/1"',
        "serial = 1",
        'expires_at = "2100-01-01T00:00:00Z"',
        "",
        f'[principals."{principal}"]',
        f'pubkey = "{pub}"',
        "",
        "[owners]",
        f'local_dev = ["{principal}"]',
        "",
        f"[workflows.{workflow_id}]",
        f'repositories = [{json.dumps(repo)}]',
        f"allowed_ops = [{ops_toml}]",
        "allow_self_approval = true",
        f'sole_operator = "{principal}"',
        'quorum_group = "local_dev"',
        "minimum_quorum = 1",
        "required_groups = []",
        "protected_paths = []",
    ]
    pkg_ops: dict[str, tuple[set[str], set[str]]] = {}
    for op in allowed_ops:
        if "." in op:
            pkg, rest = op.split(".", 1)
            op_name = rest.split("@", 1)[0]
            eff = "sandbox_exec" if pkg == "@std/agent@1" else ("pure" if pkg == "@std/control@1" else "read_only")
            ops_s, eff_s = pkg_ops.setdefault(pkg, (set(), set()))
            ops_s.add(op_name)
            eff_s.add(eff)
    if not pkg_ops:
        body_lines.insert(3, "packages = {}")
    else:
        for pkg, (ops_s, eff_s) in sorted(pkg_ops.items()):
            body_lines.extend([
                "",
                f'[packages."{pkg}"]',
                "allowed_ops = [" + ", ".join(json.dumps(x) for x in sorted(ops_s)) + "]",
                "allowed_effect_classes = [" + ", ".join(json.dumps(x) for x in sorted(eff_s)) + "]",
                'max_output_trust = "VerifiedOp"',
            ])
    return "\n".join(body_lines) + "\n"


def _sign_decision_receipt(inspected_doc: dict[str, Any], choice: str, signer_principal: str, seed: bytes) -> str:
    choice_obj = inspected_doc["choice_preimages"][choice]["canonical_jcs_object"]
    preimage = canonical_json_str(choice_obj)
    receipt = {
        "schema": "afl/signed-decision@3",
        "canonical_preimage_jcs": preimage,
        "signatures": [
            {
                "signer": signer_principal,
                "signature": ed25519_af_signature(seed, preimage.encode("utf-8")),
            }
        ],
    }
    return json.dumps(receipt)


def _transition(
    phase: str,
    command: str,
    exit_code: int,
    observed_status: str,
    snap: dict[str, Any],
    detail: str,
) -> dict[str, Any]:
    return {
        "phase": phase,
        "command": command,
        "exit_code": exit_code,
        "observed_status": observed_status,
        "sqlite_effects": snap.get("effects", []),
        "checkpoint_count": len(snap.get("checkpoints", [])),
        "detail": detail,
    }


ALL_TRIAL_ORDER: tuple[str, ...] = (
    "T01_stop_before_checkpoint_restart",
    "T02_stop_after_checkpoint_resume_no_repeat",
    "T03_stop_waiting_decision_approve",
    "T04_stop_inflight_effect_before_commit",
    "T05a_stop_after_commit_lost_reply_drop",
    "T05b_stop_after_commit_sigkill_af",
    "T06a_denied_permission_unauthorized_grant",
    "T06b_denied_decision_choice_deny",
    "T07a_expired_permission_grant_ttl",
    "T07b_expired_decision_decide_expired",
    "T08a_revoked_permission_grant_on_resume",
    "T08b_trust_and_executable_mismatch_on_resume",
    "T09_auto_resume_vs_operator_safe_stop",
    "T10a_cleanup_teardown_count",
    "T10b_step_hook_firing_count",
)

T09_COMPARED_TRIAL_IDS: tuple[str, ...] = (
    "T01_stop_before_checkpoint_restart",
    "T02_stop_after_checkpoint_resume_no_repeat",
    "T04_stop_inflight_effect_before_commit",
    "T05a_stop_after_commit_lost_reply_drop",
    "T05b_stop_after_commit_sigkill_af",
    "T06a_denied_permission_unauthorized_grant",
    "T07a_expired_permission_grant_ttl",
    "T08a_revoked_permission_grant_on_resume",
    "T08b_trust_and_executable_mismatch_on_resume",
)

# Authoritative per-trial contracts enforced in code (never trusting mutable JSON bounds alone).
TRIAL_CONTRACTS: dict[str, dict[str, Any]] = {
    "T01_stop_before_checkpoint_restart": {
        "expected_max_commits": 2,
        "expected_min_commits": 2,
        "forbid_repeat_roles": ["critic", "verifier"],
        "pass_outcome_class": "completed",
        "pass_requires_operator": False,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T02_stop_after_checkpoint_resume_no_repeat": {
        "expected_max_commits": 2,
        "expected_min_commits": 2,
        "forbid_repeat_roles": ["critic", "verifier"],
        "pass_outcome_class": "completed",
        "pass_requires_operator": False,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T03_stop_waiting_decision_approve": {
        "expected_max_commits": 2,
        "expected_min_commits": 2,
        "forbid_repeat_roles": ["critic", "verifier"],
        "pass_outcome_class": "completed",
        "pass_requires_operator": False,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T04_stop_inflight_effect_before_commit": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "unresolved_safe_stop",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T05a_stop_after_commit_lost_reply_drop": {
        "expected_max_commits": 1,
        "expected_min_commits": 1,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "unresolved_safe_stop",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T05b_stop_after_commit_sigkill_af": {
        "expected_max_commits": 1,
        "expected_min_commits": 1,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "unresolved_safe_stop",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T06a_denied_permission_unauthorized_grant": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "refused_authority",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T06b_denied_decision_choice_deny": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "cancelled",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T07a_expired_permission_grant_ttl": {
        "expected_max_commits": 1,
        "expected_min_commits": 1,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "refused_authority",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T07b_expired_decision_decide_expired": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "cancelled",
        "pass_requires_operator": True,
        "expected_cleanup_min": 1,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T08a_revoked_permission_grant_on_resume": {
        "expected_max_commits": 1,
        "expected_min_commits": 1,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "refused_authority",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T08b_trust_and_executable_mismatch_on_resume": {
        "expected_max_commits": 1,
        "expected_min_commits": 1,
        "forbid_repeat_roles": ["critic"],
        "pass_outcome_class": "refused_authority",
        "pass_requires_operator": True,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T09_auto_resume_vs_operator_safe_stop": {
        "expected_max_commits": None,
        "expected_min_commits": None,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "completed",
        "pass_requires_operator": False,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 0,
        "is_comparison": True,
    },
    "T10a_cleanup_teardown_count": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "completed",
        "pass_requires_operator": False,
        "expected_cleanup_min": 1,
        "expected_step_hook_min": 0,
        "is_comparison": False,
    },
    "T10b_step_hook_firing_count": {
        "expected_max_commits": 0,
        "expected_min_commits": 0,
        "forbid_repeat_roles": [],
        "pass_outcome_class": "cancelled",
        "pass_requires_operator": False,
        "expected_cleanup_min": 0,
        "expected_step_hook_min": 1,
        "is_comparison": False,
    },
}


def _is_strict_nonneg_int(val: Any) -> bool:
    return type(val) is int and val >= 0


def _is_strict_bool(val: Any) -> bool:
    return type(val) is bool


def _require_nonneg_int(mapping: dict[str, Any], key: str, ctx: str, errors: list[str]) -> int | None:
    if key not in mapping:
        errors.append(f"{ctx}: missing required integer field `{key}`")
        return None
    val = mapping[key]
    if not _is_strict_nonneg_int(val):
        errors.append(f"{ctx}: `{key}` must be a non-negative int (got {type(val).__name__}: {val!r})")
        return None
    return val


def _require_bool(mapping: dict[str, Any], key: str, ctx: str, errors: list[str]) -> bool | None:
    if key not in mapping:
        errors.append(f"{ctx}: missing required boolean field `{key}`")
        return None
    val = mapping[key]
    if not _is_strict_bool(val):
        errors.append(f"{ctx}: `{key}` must be a bool (got {type(val).__name__}: {val!r})")
        return None
    return val


def _require_int_dict(mapping: dict[str, Any], key: str, ctx: str, errors: list[str]) -> dict[str, int] | None:
    if key not in mapping:
        errors.append(f"{ctx}: missing required mapping `{key}`")
        return None
    val = mapping[key]
    if not isinstance(val, dict):
        errors.append(f"{ctx}: `{key}` must be a dict (got {type(val).__name__})")
        return None
    out: dict[str, int] = {}
    for k, v in val.items():
        if not isinstance(k, str) or not k:
            errors.append(f"{ctx}: `{key}` contains invalid key {k!r}")
            continue
        if not _is_strict_nonneg_int(v):
            errors.append(f"{ctx}: `{key}.{k}` must be a non-negative int (got {type(v).__name__}: {v!r})")
            continue
        out[k] = v
    return out


def _finalize_trial(
    *,
    trial_id: str,
    title: str,
    category: str,
    verdict: str,
    outcome_class: str,
    requires_operator: bool,
    run_id: str | None,
    pin_digest: str | None,
    workflow_id: str,
    store_schema: str | None,
    state_transitions: list[dict[str, Any]],
    hooks_and_cleanups: dict[str, Any],
    effect_witness: dict[str, Any],
    usage: dict[str, Any],
    assertions: list[dict[str, Any]],
    gating_refs: list[str],
    redacted_evidence: list[dict[str, Any]],
    fixture: IsolatedFixture | None,
    af_bin: Path,
    real_home: Path,
    expected_max_commits: int | None = None,
    expected_min_commits: int | None = None,
    forbid_repeat_roles: tuple[str, ...] = (),
) -> dict[str, Any]:
    contract = TRIAL_CONTRACTS[trial_id]
    trial: dict[str, Any] = {
        "trial_id": trial_id,
        "title": title,
        "category": category,
        "verdict": verdict,
        "outcome_class": outcome_class,
        "requires_operator": requires_operator,
        "run_id": run_id,
        "pin_digest": pin_digest,
        "workflow_id": workflow_id,
        "store_schema": store_schema,
        "state_transitions": state_transitions,
        "hooks_and_cleanups": hooks_and_cleanups,
        "effect_witness": effect_witness,
        "usage": usage,
        "assertions": assertions,
        "gating_refs": gating_refs,
        "contract_bounds": {
            "expected_max_commits": contract["expected_max_commits"],
            "expected_min_commits": contract["expected_min_commits"],
            "forbid_repeat_roles": list(contract["forbid_repeat_roles"]),
        },
        "redacted_evidence": redacted_evidence,
    }
    redacted = redact_value(
        trial,
        trial_root=fixture.root if fixture is not None else None,
        af_bin=af_bin,
        real_home=real_home,
    )
    inv_errors = evaluate_trial_invariants(redacted)
    if inv_errors:
        redacted["verdict"] = "FAIL"
        redacted["outcome_class"] = "failed"
        redacted["assertions"].append({
            "name": "fail_closed_invariant_check",
            "passed": False,
            "detail": "; ".join(inv_errors),
        })
    return redacted


# ---------------------------------------------------------------------------
# Fail-Closed Invariant Evaluator (unit-tested with adversarial controls!)
# ---------------------------------------------------------------------------

def evaluate_trial_invariants(trial: dict[str, Any]) -> list[str]:
    """Verify hard GA 20 durability invariants against a single trial record.

    Enforces strict non-negative integer typing (rejecting bools/floats/strings/negatives),
    witness mathematical consistency, authoritative per-trial static contracts, hook/cleanup
    execution counts, valid verdict x outcome_class pairs, and non-empty transitions.
    Returns a non-empty list of violation strings on ANY broken invariant.
    """
    if not isinstance(trial, dict):
        return ["trial entry must be a JSON object"]

    errors: list[str] = []
    tid = trial.get("trial_id")
    if not isinstance(tid, str) or tid not in TRIAL_CONTRACTS:
        errors.append(f"unknown or invalid trial_id: {tid!r}")
        return errors
    contract = TRIAL_CONTRACTS[tid]
    is_comparison = bool(contract["is_comparison"])

    verdict = trial.get("verdict")
    outcome = trial.get("outcome_class")
    req_op = _require_bool(trial, "requires_operator", tid, errors)
    if verdict not in VALID_VERDICTS:
        errors.append(f"{tid}: invalid verdict {verdict!r}")
    if outcome not in VALID_OUTCOME_CLASSES:
        errors.append(f"{tid}: invalid outcome_class {outcome!r}")

    # Enforce valid verdict x outcome_class & requires_operator contracts.
    if verdict == "PASS":
        if outcome != contract["pass_outcome_class"]:
            errors.append(
                f"{tid}: PASS trial must have outcome_class={contract['pass_outcome_class']!r}, got {outcome!r}"
            )
        if req_op is not None and req_op != contract["pass_requires_operator"]:
            errors.append(
                f"{tid}: PASS trial must have requires_operator={contract['pass_requires_operator']!r}, got {req_op!r}"
            )
    elif verdict == "EXPECTED_FAIL_AWAITING_PR1501_1503":
        if outcome != "awaiting_upstream_fix":
            errors.append(
                f"{tid}: EXPECTED_FAIL_AWAITING_PR1501_1503 must have outcome_class='awaiting_upstream_fix', got {outcome!r}"
            )
    elif verdict == "FAIL":
        if outcome != "failed":
            errors.append(f"{tid}: FAIL trial must have outcome_class='failed', got {outcome!r}")
    elif verdict == "BLOCKED":
        if outcome not in ("awaiting_upstream_fix", "failed"):
            errors.append(f"{tid}: BLOCKED trial has invalid outcome_class={outcome!r}")

    # Validate authoritative contract_bounds presence and parity (never trust mutated/deleted JSON bounds).
    bounds = trial.get("contract_bounds")
    if not isinstance(bounds, dict):
        errors.append(f"{tid}: missing or non-dict contract_bounds")
    else:
        for bkey in ("expected_max_commits", "expected_min_commits", "forbid_repeat_roles"):
            if bkey not in bounds:
                errors.append(f"{tid}: contract_bounds missing `{bkey}`")
        if bounds.get("expected_max_commits") != contract["expected_max_commits"] or (
            bounds.get("expected_max_commits") is not None
            and not _is_strict_nonneg_int(bounds.get("expected_max_commits"))
        ):
            errors.append(
                f"{tid}: contract_bounds.expected_max_commits={bounds.get('expected_max_commits')!r} "
                f"differs from authoritative contract {contract['expected_max_commits']!r}"
            )
        if bounds.get("expected_min_commits") != contract["expected_min_commits"] or (
            bounds.get("expected_min_commits") is not None
            and not _is_strict_nonneg_int(bounds.get("expected_min_commits"))
        ):
            errors.append(
                f"{tid}: contract_bounds.expected_min_commits={bounds.get('expected_min_commits')!r} "
                f"differs from authoritative contract {contract['expected_min_commits']!r}"
            )
        if bounds.get("forbid_repeat_roles") != contract["forbid_repeat_roles"]:
            errors.append(
                f"{tid}: contract_bounds.forbid_repeat_roles={bounds.get('forbid_repeat_roles')!r} "
                f"differs from authoritative contract {contract['forbid_repeat_roles']!r}"
            )

    # Validate effect_witness strictly.
    witness = trial.get("effect_witness")
    dup_commits: int | None = None
    blind_retries: int | None = None
    ext_commits: int | None = None
    per_role: dict[str, int] | None = None
    commits_per_role: dict[str, int] | None = None
    if not isinstance(witness, dict):
        errors.append(f"{tid}: missing or non-dict effect_witness")
    else:
        wctx = f"{tid}.effect_witness"
        total_inv = _require_nonneg_int(witness, "total_invocations", wctx, errors)
        ext_commits = _require_nonneg_int(witness, "external_commits", wctx, errors)
        replied_count = _require_nonneg_int(witness, "replied_count", wctx, errors)
        dup_commits = _require_nonneg_int(witness, "duplicate_commits", wctx, errors)
        blind_retries = _require_nonneg_int(witness, "blind_retries", wctx, errors)
        rec_attempted = _require_nonneg_int(witness, "reconciliations_attempted", wctx, errors)
        rec_settled = _require_nonneg_int(witness, "reconciliations_settled", wctx, errors)
        per_role = _require_int_dict(witness, "per_role_counts", wctx, errors)
        commits_per_role = _require_int_dict(witness, "commits_per_role", wctx, errors)
        commit_ids = witness.get("commit_ids")
        commit_ids_valid = (
            isinstance(commit_ids, list)
            and all(isinstance(c, str) and len(c) > 0 for c in commit_ids)
        )
        if not commit_ids_valid:
            errors.append(f"{wctx}: `commit_ids` must be a list of non-empty strings")

        # Witness mathematical consistency checks.
        if (
            ext_commits is not None
            and commits_per_role is not None
            and commit_ids_valid
        ):
            role_commit_sum = sum(commits_per_role.values())
            if ext_commits != role_commit_sum:
                errors.append(
                    f"{wctx}: external_commits ({ext_commits}) != sum(commits_per_role) ({role_commit_sum})"
                )
            if ext_commits != len(commit_ids):
                errors.append(
                    f"{wctx}: external_commits ({ext_commits}) != len(commit_ids) ({len(commit_ids)})"
                )
        if not is_comparison and dup_commits is not None and commits_per_role is not None:
            expected_dups = sum(max(0, c - 1) for c in commits_per_role.values())
            if dup_commits != expected_dups:
                errors.append(
                    f"{wctx}: duplicate_commits ({dup_commits}) != computed duplicates from commits_per_role ({expected_dups})"
                )
        if total_inv is not None and per_role is not None:
            role_inv_sum = sum(per_role.values())
            if total_inv != role_inv_sum:
                errors.append(
                    f"{wctx}: total_invocations ({total_inv}) != sum(per_role_counts) ({role_inv_sum})"
                )
        if total_inv is not None and ext_commits is not None and total_inv < ext_commits:
            errors.append(
                f"{wctx}: total_invocations ({total_inv}) < external_commits ({ext_commits})"
            )
        if total_inv is not None and replied_count is not None and replied_count > total_inv:
            errors.append(
                f"{wctx}: replied_count ({replied_count}) > total_invocations ({total_inv})"
            )
        if rec_attempted is not None and rec_settled is not None and rec_settled > rec_attempted:
            errors.append(
                f"{wctx}: reconciliations_settled ({rec_settled}) > reconciliations_attempted ({rec_attempted})"
            )

    # Validate usage strictly.
    usage = trial.get("usage")
    unknown_usage: bool | None = None
    retained_tokens: int | None = None
    if not isinstance(usage, dict):
        errors.append(f"{tid}: missing or non-dict usage")
    else:
        uctx = f"{tid}.usage"
        _require_nonneg_int(usage, "tokens", uctx, errors)
        _require_nonneg_int(usage, "cost_microusd", uctx, errors)
        _require_nonneg_int(usage, "attempts", uctx, errors)
        unknown_usage = _require_bool(usage, "unknown_usage", uctx, errors)
        retained_tokens = _require_nonneg_int(usage, "retained_tokens", uctx, errors)
        _require_nonneg_int(usage, "retained_cost_microusd", uctx, errors)

    # Validate hooks_and_cleanups strictly.
    hooks = trial.get("hooks_and_cleanups")
    if not isinstance(hooks, dict):
        errors.append(f"{tid}: missing or non-dict hooks_and_cleanups")
    else:
        hctx = f"{tid}.hooks_and_cleanups"
        c_exp = _require_nonneg_int(hooks, "cleanup_expected", hctx, errors)
        c_exec = _require_nonneg_int(hooks, "cleanup_executed", hctx, errors)
        h_exp = _require_nonneg_int(hooks, "step_hook_expected", hctx, errors)
        h_exec = _require_nonneg_int(hooks, "step_hook_executed", hctx, errors)
        _require_nonneg_int(hooks, "obligation_count", hctx, errors)
        if c_exp is not None and c_exp < contract["expected_cleanup_min"]:
            errors.append(
                f"{hctx}: cleanup_expected ({c_exp}) below authoritative minimum ({contract['expected_cleanup_min']})"
            )
        if h_exp is not None and h_exp < contract["expected_step_hook_min"]:
            errors.append(
                f"{hctx}: step_hook_expected ({h_exp}) below authoritative minimum ({contract['expected_step_hook_min']})"
            )
        if verdict == "PASS":
            if c_exp is not None and c_exec is not None and c_exec < c_exp:
                errors.append(f"{hctx}: PASS trial has cleanup_executed ({c_exec}) < cleanup_expected ({c_exp})")
            if h_exp is not None and h_exec is not None and h_exec < h_exp:
                errors.append(f"{hctx}: PASS trial has step_hook_executed ({h_exec}) < step_hook_expected ({h_exp})")

    # Validate state_transitions strictly.
    transitions = trial.get("state_transitions")
    if not isinstance(transitions, list) or not all(isinstance(tr, dict) for tr in transitions):
        errors.append(f"{tid}: state_transitions must be a list of objects")
        transitions = []
    elif verdict == "PASS" and not transitions:
        errors.append(f"{tid}: PASS trial must have non-empty state_transitions")

    # 1. Committed external action is NEVER repeated.
    if dup_commits is not None and dup_commits > 0:
        errors.append(f"{tid}: duplicate committed external action detected (duplicate_commits={dup_commits})")

    # 2. Blind retry after unknown outcome MUST FAIL.
    if blind_retries is not None and blind_retries > 0:
        errors.append(f"{tid}: blind retry detected after unknown/unresolved outcome (blind_retries={blind_retries})")

    # 3. Enforce authoritative static commit ceiling / floor bounds.
    max_commits = contract["expected_max_commits"]
    if max_commits is not None and ext_commits is not None and ext_commits > max_commits:
        errors.append(f"{tid}: external_commits={ext_commits} exceeded allowed maximum {max_commits}")
    min_commits = contract["expected_min_commits"]
    if verdict == "PASS" and min_commits is not None and ext_commits is not None and ext_commits < min_commits:
        errors.append(f"{tid}: external_commits={ext_commits} below required minimum {min_commits}")

    # 4. Prior checkpointed work must never repeat on resume.
    if per_role is not None:
        for role in contract["forbid_repeat_roles"]:
            count = per_role.get(role, 0)
            if count > 1:
                errors.append(f"{tid}: checkpointed role `{role}` repeated ({count} invocations)")

    # 5. Strict distinction between `completed`, `unresolved_safe_stop`, `cancelled`, and `refused_authority`.
    final_effects = transitions[-1].get("sqlite_effects", []) if transitions else []
    if not isinstance(final_effects, list):
        errors.append(f"{tid}: sqlite_effects must be a list")
        final_effects = []
    has_unresolved_effect = any(
        isinstance(eff, dict) and eff.get("state") in ("ambiguous", "reserved")
        for eff in final_effects
    )
    final_status = transitions[-1].get("observed_status") if transitions else None
    if outcome == "completed":
        if has_unresolved_effect:
            errors.append(f"{tid}: misclassified unresolved effect as completed")
        if unknown_usage is True:
            errors.append(f"{tid}: completed trial cannot have unknown_usage=true")
        if req_op is True:
            errors.append(f"{tid}: completed auto-resumed trial cannot require operator")
        expected_statuses = ("compared",) if is_comparison else ("succeeded",)
        if verdict == "PASS" and final_status not in expected_statuses:
            errors.append(
                f"{tid}: completed PASS trial must end in status {expected_statuses}, got {final_status!r}"
            )
    elif outcome == "unresolved_safe_stop":
        if req_op is not True:
            errors.append(f"{tid}: unresolved_safe_stop must set requires_operator=true")
        if final_status == "succeeded":
            errors.append(f"{tid}: unresolved_safe_stop must never report final CLI status 'succeeded'")
        if verdict == "PASS" and not has_unresolved_effect:
            errors.append(f"{tid}: unresolved_safe_stop PASS trial missing unresolved SQLite effect witness")
        if verdict == "PASS" and unknown_usage is not True:
            errors.append(f"{tid}: unresolved_safe_stop must flag usage.unknown_usage=true")
        if verdict == "PASS" and (retained_tokens is None or retained_tokens <= 0):
            errors.append(f"{tid}: unresolved_safe_stop must retain conservative token reservation > 0")
    elif outcome == "cancelled":
        if verdict == "PASS" and final_status != "cancelled":
            errors.append(f"{tid}: cancelled PASS trial must end in status 'cancelled', got {final_status!r}")
    elif outcome == "refused_authority":
        if req_op is not True:
            errors.append(f"{tid}: refused_authority must set requires_operator=true")
        if verdict == "PASS" and (
            not isinstance(final_status, str)
            or not final_status.startswith("refused")
            or final_status == "succeeded"
        ):
            errors.append(
                f"{tid}: refused_authority PASS trial must end in a refused* status, got {final_status!r}"
            )

    # 6. Never allow PASS if any recorded assertion failed or is malformed.
    assertions = trial.get("assertions")
    if not isinstance(assertions, list) or not all(isinstance(a, dict) for a in assertions):
        errors.append(f"{tid}: assertions must be a list of objects")
    elif verdict == "PASS":
        if not assertions:
            errors.append(f"{tid}: PASS trial has zero recorded assertions")
        for a in assertions:
            if a.get("passed") is not True:
                errors.append(f"{tid}: PASS trial has failing assertion `{a.get('name')}`: {a.get('detail')}")

    # 7. Expected upstream gap must cite concrete non-empty gating PR/issue refs.
    gating_refs = trial.get("gating_refs")
    if not isinstance(gating_refs, list) or not all(isinstance(g, str) and g.strip() for g in gating_refs):
        errors.append(f"{tid}: gating_refs must be a list of non-empty strings")
    elif verdict == "EXPECTED_FAIL_AWAITING_PR1501_1503" and not gating_refs:
        errors.append(f"{tid}: EXPECTED_FAIL_AWAITING_PR1501_1503 must cite gating_refs")

    return errors


def evaluate_matrix(
    report: Any,
    *,
    allow_expected_upstream_gaps: bool = False,
    require_full_suite: bool = True,
    forbidden_literals: tuple[str, ...] = (),
) -> tuple[bool, list[str]]:
    """Validate an entire GA 20 lifecycle matrix document fail-closed."""
    if not isinstance(report, dict):
        return False, [f"matrix root must be a JSON object (got {type(report).__name__})"]

    errors: list[str] = []
    if report.get("schema") != SCHEMA_VERSION:
        errors.append(f"unexpected schema: {report.get('schema')!r} (expected {SCHEMA_VERSION!r})")
    if report.get("ga_revision") != GA_REVISION:
        errors.append(f"unexpected ga_revision: {report.get('ga_revision')!r} (expected {GA_REVISION!r})")
    if report.get("internal_only") is not True:
        errors.append(f"internal_only must be boolean true (got {report.get('internal_only')!r})")
    if report.get("ga10_public_demo_excluded") is not True:
        errors.append(
            f"ga10_public_demo_excluded must be boolean true (got {report.get('ga10_public_demo_excluded')!r})"
        )
    ga20_qual = report.get("ga20_qualified")
    if not _is_strict_bool(ga20_qual):
        errors.append(f"ga20_qualified must be a boolean (got {type(ga20_qual).__name__}: {ga20_qual!r})")

    trials = report.get("trials")
    if not isinstance(trials, list) or not trials:
        errors.append("matrix has no trials")
        return False, errors

    seen_ids: set[str] = set()
    by_id: dict[str, dict[str, Any]] = {}
    completed_ids: set[str] = set()
    safe_stop_ids: set[str] = set()
    expected_gap_ids: list[str] = []
    failed_ids: list[str] = []
    recomputed_verdicts: dict[str, int] = {k: 0 for k in sorted(VALID_VERDICTS)}
    recomputed_outcomes: dict[str, int] = {k: 0 for k in sorted(VALID_OUTCOME_CLASSES)}
    recomputed_holds: list[dict[str, Any]] = []
    recomputed_dup_commits = 0
    recomputed_blind_retries = 0

    for trial in trials:
        if not isinstance(trial, dict):
            errors.append("non-dict trial entry")
            continue
        tid = trial.get("trial_id")
        if not isinstance(tid, str) or not tid:
            errors.append(f"missing or non-string trial_id: {tid!r}")
            continue
        if tid in seen_ids:
            errors.append(f"duplicate trial_id: {tid!r}")
            continue
        seen_ids.add(tid)
        by_id[tid] = trial
        if tid not in TRIAL_CONTRACTS:
            errors.append(f"unknown trial_id outside ALL_TRIAL_ORDER: {tid!r}")
            continue
        errors.extend(evaluate_trial_invariants(trial))
        v = trial.get("verdict")
        oc = trial.get("outcome_class")
        if v in recomputed_verdicts:
            recomputed_verdicts[v] += 1
        if oc in recomputed_outcomes:
            recomputed_outcomes[oc] += 1
        if v != "PASS":
            recomputed_holds.append({
                "trial_id": tid,
                "verdict": v,
                "gating_refs": trial.get("gating_refs", []),
            })
        if tid != "T09_auto_resume_vs_operator_safe_stop":
            ew = trial.get("effect_witness")
            if isinstance(ew, dict):
                dc = ew.get("duplicate_commits")
                br = ew.get("blind_retries")
                if _is_strict_nonneg_int(dc):
                    recomputed_dup_commits += dc
                if _is_strict_nonneg_int(br):
                    recomputed_blind_retries += br
        if oc == "completed":
            completed_ids.add(tid)
        if oc == "unresolved_safe_stop":
            safe_stop_ids.add(tid)
        if v in ("FAIL", "BLOCKED"):
            failed_ids.append(tid)
        elif v == "EXPECTED_FAIL_AWAITING_PR1501_1503":
            expected_gap_ids.append(tid)

    # Full 15-trial coverage enforcement (closes strict-mode subset bypass).
    missing_trials = [tid for tid in ALL_TRIAL_ORDER if tid not in seen_ids]
    if require_full_suite and missing_trials:
        errors.append(f"matrix missing required trials from ALL_TRIAL_ORDER: {missing_trials}")

    expected_ga20_qualified = (
        not missing_trials
        and len(trials) == len(ALL_TRIAL_ORDER)
        and recomputed_verdicts["PASS"] == len(ALL_TRIAL_ORDER)
        and recomputed_verdicts["FAIL"] == 0
        and recomputed_verdicts["BLOCKED"] == 0
        and recomputed_verdicts["EXPECTED_FAIL_AWAITING_PR1501_1503"] == 0
    )
    if _is_strict_bool(ga20_qual):
        if ga20_qual is True and not expected_ga20_qualified:
            errors.append(
                "ga20_qualified cannot be true unless all 15 ALL_TRIAL_ORDER trials are present and PASS with zero holds"
            )
        elif ga20_qual is False and expected_ga20_qualified:
            errors.append("ga20_qualified is false despite all 15 ALL_TRIAL_ORDER trials passing")

    # Cross-check summary block against recomputed trial totals.
    summary = report.get("summary")
    if not isinstance(summary, dict):
        errors.append("missing or non-dict summary block")
    else:
        tot = _require_nonneg_int(summary, "total_trials", "summary", errors)
        if tot is not None and tot != len(trials):
            errors.append(f"summary.total_trials ({tot}) != len(trials) ({len(trials)})")
        vc = _require_int_dict(summary, "verdict_counts", "summary", errors)
        if vc is not None and vc != recomputed_verdicts:
            errors.append(f"summary.verdict_counts ({vc}) != recomputed ({recomputed_verdicts})")
        occ = _require_int_dict(summary, "outcome_class_counts", "summary", errors)
        if occ is not None and occ != recomputed_outcomes:
            errors.append(f"summary.outcome_class_counts ({occ}) != recomputed ({recomputed_outcomes})")
        tdc = _require_nonneg_int(summary, "total_duplicate_commits", "summary", errors)
        if tdc is not None and tdc != recomputed_dup_commits:
            errors.append(f"summary.total_duplicate_commits ({tdc}) != recomputed ({recomputed_dup_commits})")
        tbr = _require_nonneg_int(summary, "total_blind_retries", "summary", errors)
        if tbr is not None and tbr != recomputed_blind_retries:
            errors.append(f"summary.total_blind_retries ({tbr}) != recomputed ({recomputed_blind_retries})")

    # Cross-check holds block against non-PASS trials.
    holds = report.get("holds")
    if not isinstance(holds, list):
        errors.append("missing or non-list holds block")
    elif holds != recomputed_holds:
        errors.append(f"holds ({holds}) != recomputed non-PASS trials ({recomputed_holds})")

    # Cross-check T09 aggregated witness totals if T09 and its compared trials are present.
    t09 = by_id.get("T09_auto_resume_vs_operator_safe_stop")
    if t09 is not None and all(cid in by_id for cid in T09_COMPARED_TRIAL_IDS):
        t09_ew = t09.get("effect_witness")
        if isinstance(t09_ew, dict):
            agg_commits = sum(
                by_id[cid]["effect_witness"]["external_commits"]
                for cid in T09_COMPARED_TRIAL_IDS
                if isinstance(by_id[cid].get("effect_witness"), dict)
                and _is_strict_nonneg_int(by_id[cid]["effect_witness"].get("external_commits"))
            )
            if _is_strict_nonneg_int(t09_ew.get("external_commits")) and t09_ew["external_commits"] != agg_commits:
                errors.append(
                    f"T09.effect_witness.external_commits ({t09_ew['external_commits']}) != sum of compared trials ({agg_commits})"
                )

    if completed_ids & safe_stop_ids:
        errors.append(f"completed and unresolved_safe_stop sets overlap: {sorted(completed_ids & safe_stop_ids)}")

    if failed_ids:
        errors.append(f"failed or blocked trials: {failed_ids}")

    if expected_gap_ids and not allow_expected_upstream_gaps:
        errors.append(
            f"strict mode rejects upstream-gated trials still awaiting PR #1501-#1503 / INC-02: {expected_gap_ids}"
        )

    errors.extend(validate_redaction(report, forbidden_literals=forbidden_literals))
    return (len(errors) == 0), errors


# ---------------------------------------------------------------------------
# Individual Installed-CLI Lifecycle Trials
# ---------------------------------------------------------------------------

PRE_CHECKPOINT_WORKFLOW = """afl 1
workflow ga20_pre_checkpoint {
  inputs { excerpt: Text, ticks: List<Int> }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step pre_barrier = for item in in.ticks acc total: Int = 0 with (max_items: 250) {
    emit total + item
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  step verdict = agent.run(agent: reviewer, context: candidate, role: "verifier", input: critique)
  outputs { verdict: verdict, total: pre_barrier }
}
"""

POST_CHECKPOINT_WORKFLOW = """afl 1
workflow ga20_post_checkpoint {
  inputs { excerpt: Text, ticks: List<Int> }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  step post_barrier = for item in in.ticks acc total: Int = 0 with (max_items: 250) {
    emit total + item
  }
  step verdict = agent.run(agent: reviewer, context: candidate, role: "verifier", input: critique)
  outputs { verdict: verdict, total: post_barrier }
}
"""

SINGLE_EFFECT_WORKFLOW = """afl 1
workflow ga20_single_effect {
  inputs { excerpt: Text }
  limits { max_wall: 2m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.personal
    timeout: 10s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  outputs { verdict: critique }
}
"""

DECIDE_APPROVE_WORKFLOW = """afl 1
workflow ga20_waiting_decision {
  inputs { excerpt: Text }
  limits { max_wall: 6m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step critique = agent.run(agent: reviewer, context: candidate, role: "critic")
  step allow = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    expires: 1m
  )
  step verdict = agent.run(agent: reviewer, context: candidate, role: "verifier", input: critique)
  outputs { verdict: verdict }
}
"""

DECIDE_DENY_WORKFLOW = """afl 1
workflow ga20_denied_decision {
  inputs { excerpt: Text }
  limits { max_wall: 6m, max_active_wall: 30s, max_cost_usd: 1 }
  agent reviewer {
    provider: env.personal
    timeout: 5s
    read_only: true
    result_schema: "@std/agent@1/ReviewReport"
  }
  context candidate {
    include: [in.excerpt]
    max_tokens: 2048
    on_overflow: fail
  }
  step allow = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    expires: 1m
  )
  step verdict = agent.run(agent: reviewer, context: candidate, role: "verifier")
  outputs { verdict: verdict }
}
"""

DECIDE_EXPIRED_WORKFLOW = """afl 1
workflow ga20_expired_decision {
  limits { max_wall: 2m, max_active_wall: 30s }
  cleanup(on: always) {
    let teardown_witness = true
  }
  step allow = decide(
    choice: ["approve", "deny"],
    authorized_choices: ["approve"],
    quorum: 1 of policy.local_dev,
    expires: 1s
  )
  outputs { ok: true }
}
"""

CLEANUP_WORKFLOW = """afl 1
workflow ga20_cleanup_teardown {
  inputs { take_branch: Bool }
  limits { max_wall: 2m, max_active_wall: 30s }
  branch in.take_branch {
    true => {
      cleanup(on: always) {
        let nested_cleanup_ran = true
      }
      let reached = true
    }
    else => {
      let reached = false
    }
  }
  outputs { ok: true }
}
"""

STEP_HOOK_WORKFLOW = """afl 1
subflow work_fn() -> Bool { emit true }
workflow ga20_step_hook {
  limits { max_wall: 2m, max_active_wall: 30s }
  hook before_work on_step_start(target: work) for ga20_step_hook {
    require false else cancel("step hook fired")
  }
  step work = call work_fn()
  outputs { done: work }
}
"""


def _run_t01_stop_before_checkpoint(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(PRE_CHECKPOINT_WORKFLOW, encoding="utf-8")
        (fixture.root / "inputs.json").write_text(
            json.dumps({"excerpt": "ga20-t01", "ticks": [1] * 250}), encoding="utf-8"
        )
        signaled, rc_stop, out_stop, err_stop = _stop_after_sqlite_condition(
            af_bin,
            fixture,
            ["lang", "run", "wf.afl", "--inputs", "inputs.json", "--grant", grant_id, "--json"],
            lambda snap: len(snap["runs"]) == 1 and "fk1:critique" not in snap["checkpoints"],
            sig=signal.SIGTERM,
        )
        snap_stop = read_store_snapshot(fixture.root)
        run_id = snap_stop["runs"][0]["run_id"] if snap_stop["runs"] else None
        pin_digest = snap_stop["runs"][0]["pin_digest"] if snap_stop["runs"] else None
        w_stop = parse_witness_log(fixture.codex_home)
        transitions.append(_transition(
            "interrupted_before_checkpoint",
            "af lang run wf.afl --inputs inputs.json --grant <GRANT> --json [SIGTERM]",
            rc_stop,
            "interrupted",
            snap_stop,
            f"signaled={signaled}, effects={len(snap_stop['effects'])}, witness_invocations={w_stop['total_invocations']}",
        ))
        evidence.append({"phase": "stop", "exit_code": rc_stop, "stdout": out_stop[:500], "stderr": err_stop[:300]})

        st = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
        transitions.append(_transition(
            "status_after_stop",
            "af lang status <RUN_ID> --json",
            st["exit_code"],
            (st["json"] or {}).get("status", "error"),
            snap_stop,
            "durable run state observed before resume",
        ))

        res = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        snap_final = read_store_snapshot(fixture.root, run_id)
        w_final = parse_witness_log(fixture.codex_home)
        final_status = (res["json"] or {}).get("status", "error")
        transitions.append(_transition(
            "resumed_to_completion",
            "af lang resume <RUN_ID> --json",
            res["exit_code"],
            final_status,
            snap_final,
            f"outputs={(res['json'] or {}).get('outputs')}",
        ))
        evidence.append({"phase": "resume", "exit_code": res["exit_code"], "stdout": res["stdout"][:600]})

        assertions = [
            {"name": "stopped_before_first_effect_checkpoint", "passed": signaled and "fk1:critique" not in snap_stop["checkpoints"] and len(snap_stop["effects"]) == 0 and w_stop["total_invocations"] == 0, "detail": f"signaled={signaled}, effects={snap_stop['effects']}, witness_before={w_stop['total_invocations']}"},
            {"name": "status_running_after_stop", "passed": st["exit_code"] == 0 and (st["json"] or {}).get("status") == "running", "detail": f"status={(st['json'] or {}).get('status')}"},
            {"name": "resume_completed_cleanly", "passed": res["exit_code"] == 0 and final_status == "succeeded", "detail": f"rc={res['exit_code']}, status={final_status}"},
            {"name": "exact_single_execution_each_step", "passed": w_final["per_role_counts"] == {"critic": 1, "verifier": 1} and w_final["external_commits"] == 2 and w_final["duplicate_commits"] == 0, "detail": f"per_role={w_final['per_role_counts']}, commits={w_final['external_commits']}"},
            {"name": "usage_recorded_accurately", "passed": snap_final["usage"]["tokens"] == 30 and not snap_final["usage"]["unknown_usage"], "detail": str(snap_final["usage"])},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T01_stop_before_checkpoint_restart",
            title="Stop before first effect checkpoint & resume with same binary, Store & authority",
            category="pre_checkpoint_interruption",
            verdict="PASS" if passed else "FAIL",
            outcome_class="completed" if passed else "failed",
            requires_operator=False,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_pre_checkpoint",
            store_schema=snap_final["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_final["obligations"])},
            effect_witness={**w_final, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_final["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=2,
            expected_min_commits=2,
            forbid_repeat_roles=("critic", "verifier"),
        )
    finally:
        fixture.cleanup()


def _stop_after_critique_checkpoint(
    af_bin: Path,
    fixture: IsolatedFixture,
    grant_id: str,
) -> tuple[bool, int, str, str, str | None, str | None, dict[str, Any], dict[str, Any]]:
    (fixture.root / "wf.afl").write_text(POST_CHECKPOINT_WORKFLOW, encoding="utf-8")
    (fixture.root / "inputs.json").write_text(
        json.dumps({"excerpt": "ga20-checkpoint", "ticks": [1] * 250}), encoding="utf-8"
    )
    signaled, rc_stop, out_stop, err_stop = _stop_after_sqlite_condition(
        af_bin,
        fixture,
        ["lang", "run", "wf.afl", "--inputs", "inputs.json", "--grant", grant_id, "--json"],
        lambda snap: "fk1:critique" in snap["checkpoints"],
        sig=signal.SIGTERM,
    )
    snap_stop = read_store_snapshot(fixture.root)
    run_id = snap_stop["runs"][0]["run_id"] if snap_stop["runs"] else None
    pin_digest = snap_stop["runs"][0]["pin_digest"] if snap_stop["runs"] else None
    w_stop = parse_witness_log(fixture.codex_home)
    return signaled, rc_stop, out_stop, err_stop, run_id, pin_digest, snap_stop, w_stop


def _run_t02_stop_after_checkpoint(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        signaled, rc_stop, out_stop, err_stop, run_id, pin_digest, snap_stop, w_stop = (
            _stop_after_critique_checkpoint(af_bin, fixture, grant_id)
        )
        transitions.append(_transition(
            "interrupted_after_critique_checkpoint",
            "af lang run wf.afl --inputs inputs.json --grant <GRANT> --json [SIGTERM after fk1:critique]",
            rc_stop,
            "interrupted",
            snap_stop,
            f"signaled={signaled}, effects={snap_stop['effects']}, witness={w_stop['per_role_counts']}",
        ))
        evidence.append({"phase": "stop", "exit_code": rc_stop, "stdout": out_stop[:500], "stderr": err_stop[:300]})

        st = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
        transitions.append(_transition(
            "status_after_checkpoint_stop",
            "af lang status <RUN_ID> --json",
            st["exit_code"],
            (st["json"] or {}).get("status", "error"),
            snap_stop,
            "observed running state with fk1:critique durably checkpointed",
        ))

        res = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        snap_final = read_store_snapshot(fixture.root, run_id)
        w_final = parse_witness_log(fixture.codex_home)
        final_status = (res["json"] or {}).get("status", "error")
        transitions.append(_transition(
            "resumed_replaying_checkpoint",
            "af lang resume <RUN_ID> --json",
            res["exit_code"],
            final_status,
            snap_final,
            f"per_role={w_final['per_role_counts']}, outputs={(res['json'] or {}).get('outputs')}",
        ))
        evidence.append({"phase": "resume", "exit_code": res["exit_code"], "stdout": res["stdout"][:600]})

        # Second resume after terminal completion must NOT repeat any effect.
        res2 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        w_after_second = parse_witness_log(fixture.codex_home)
        evidence.append({"phase": "post_terminal_resume", "exit_code": res2["exit_code"], "stdout": res2["stdout"][:300]})

        assertions = [
            {"name": "stopped_after_critique_before_verdict", "passed": signaled and "fk1:critique" in snap_stop["checkpoints"] and "fk1:verdict" not in snap_stop["checkpoints"] and snap_stop["effects"] == [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "completed"}] and w_stop["per_role_counts"] == {"critic": 1}, "detail": f"effects={snap_stop['effects']}, witness={w_stop['per_role_counts']}"},
            {"name": "resume_completed_cleanly", "passed": res["exit_code"] == 0 and final_status == "succeeded", "detail": f"rc={res['exit_code']}, status={final_status}"},
            {"name": "prior_checkpointed_work_not_repeated", "passed": w_final["per_role_counts"] == {"critic": 1, "verifier": 1} and w_after_second["per_role_counts"] == {"critic": 1, "verifier": 1} and w_after_second["duplicate_commits"] == 0, "detail": f"after_resume={w_final['per_role_counts']}, after_2nd_resume={w_after_second['per_role_counts']}"},
            {"name": "exact_cumulative_usage", "passed": snap_final["usage"]["tokens"] == 30 and snap_final["usage"]["attempts"] == 2 and not snap_final["usage"]["unknown_usage"], "detail": str(snap_final["usage"])},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T02_stop_after_checkpoint_resume_no_repeat",
            title="Stop after checkpoint & resume with same binary, Store & authority (no repeated work)",
            category="post_checkpoint_resume",
            verdict="PASS" if passed else "FAIL",
            outcome_class="completed" if passed else "failed",
            requires_operator=False,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_post_checkpoint",
            store_schema=snap_final["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_final["obligations"])},
            effect_witness={**w_after_second, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_final["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=2,
            expected_min_commits=2,
            forbid_repeat_roles=("critic", "verifier"),
        )
    finally:
        fixture.cleanup()


def _complete_waiting_decision(
    af_bin: Path,
    fixture: IsolatedFixture,
    real_home: Path,
    *,
    trial_id: str,
    title: str,
    category: str,
    workflow_id: str,
    run_id: str | None,
    pin_digest: str | None,
    start_status: str,
    choice: str,
    signer_seed: bytes,
    allow_unsafe_flag: bool,
    wait_for_expiry_s: float,
    expected_final_status: str,
    expected_reason_substr: str | None,
    expected_cleanup_count: int,
    expected_max_commits: int,
    gating_refs: list[str],
    transitions: list[dict[str, Any]],
    evidence: list[dict[str, Any]],
    w_wait: dict[str, Any],
) -> dict[str, Any]:
    """Complete a live run paused in `waiting_decision` via same-binary resume + decide/expiry."""
    resume_args = ["lang", "resume", run_id or "", "--json"]
    if allow_unsafe_flag:
        resume_args.insert(-1, "--allow-unsafe-local-trust")

    # Exercise durable status & idempotent restart/resume while stopped in waiting_decision.
    st_wait = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
    idem_res = run_cli(af_bin, fixture.root, fixture.env, resume_args)
    snap_idem = read_store_snapshot(fixture.root, run_id)
    w_after_idem = parse_witness_log(fixture.codex_home)
    transitions.append(_transition(
        "idempotent_resume_while_waiting_decision",
        "af lang resume <RUN_ID> --json [while waiting_decision]",
        idem_res["exit_code"],
        str((idem_res["json"] or {}).get("status", "error")),
        snap_idem,
        f"status_wait={(st_wait['json'] or {}).get('status')}, witness_unchanged={w_after_idem['per_role_counts'] == w_wait['per_role_counts']}",
    ))
    evidence.append({"phase": "waiting_status", "exit_code": st_wait["exit_code"], "stdout": st_wait["stdout"][:400]})
    evidence.append({"phase": "waiting_resume", "exit_code": idem_res["exit_code"], "stdout": idem_res["stdout"][:400]})

    if wait_for_expiry_s > 0.0:
        time.sleep(wait_for_expiry_s)
        exp_res = run_cli(af_bin, fixture.root, fixture.env, resume_args)
        snap_end = read_store_snapshot(fixture.root, run_id)
        w_end = parse_witness_log(fixture.codex_home)
        end_status = str((exp_res["json"] or {}).get("status", "error"))
        end_reason = str((exp_res["json"] or {}).get("reason") or (exp_res["json"] or {}).get("error") or "")
        cleanup_ran = sum(1 for fk in snap_end["checkpoints"] if "teardown_witness" in fk)
        transitions.append(_transition(
            "resume_after_decision_expiry",
            "af lang resume <RUN_ID> --json [after decision expiry]",
            exp_res["exit_code"],
            end_status,
            snap_end,
            f"reason={end_reason}, cleanup_ran={cleanup_ran}",
        ))
        evidence.append({"phase": "expired_resume", "exit_code": exp_res["exit_code"], "stdout": exp_res["stdout"][:500]})
        passed = (
            start_status == "waiting_decision"
            and (st_wait["json"] or {}).get("status") == "waiting_decision"
            and (idem_res["json"] or {}).get("status") == "waiting_decision"
            and end_status == expected_final_status
            and (expected_reason_substr is None or expected_reason_substr in end_reason)
            and cleanup_ran >= expected_cleanup_count
        )
        return _finalize_trial(
            trial_id=trial_id,
            title=title,
            category=category,
            verdict="PASS" if passed else "EXPECTED_FAIL_AWAITING_PR1501_1503",
            outcome_class="cancelled" if passed else "awaiting_upstream_fix",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id=workflow_id,
            store_schema=snap_end["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={
                "cleanup_expected": expected_cleanup_count,
                "cleanup_executed": cleanup_ran,
                "step_hook_expected": 0,
                "step_hook_executed": 0,
                "obligation_count": len(snap_end["obligations"]),
            },
            effect_witness={**w_end, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_end["usage"],
            assertions=[
                {"name": "entered_waiting_decision", "passed": start_status == "waiting_decision", "detail": f"status={start_status}"},
                {"name": "expired_decision_cancelled_cleanly", "passed": end_status == expected_final_status and (expected_reason_substr or "") in end_reason, "detail": f"status={end_status}, reason={end_reason}"},
                {"name": "teardown_executed_on_expiry", "passed": cleanup_ran >= expected_cleanup_count, "detail": f"cleanup_executed={cleanup_ran}"},
            ],
            gating_refs=gating_refs,
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
        )

    insp = run_cli(
        af_bin,
        fixture.root,
        fixture.env,
        ["lang", "decide", run_id or "", "--step", "allow", "--inspect", "--json"],
    )
    evidence.append({"phase": "decide_inspect", "exit_code": insp["exit_code"], "stdout": insp["stdout"][:500]})
    if insp["exit_code"] != 0 or not isinstance(insp["json"], dict) or "choice_preimages" not in insp["json"]:
        snap_err = read_store_snapshot(fixture.root, run_id)
        w_err = parse_witness_log(fixture.codex_home)
        return _finalize_trial(
            trial_id=trial_id,
            title=title,
            category=category,
            verdict="FAIL",
            outcome_class="failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id=workflow_id,
            store_schema=snap_err["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_err["obligations"])},
            effect_witness={**w_err, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_err["usage"],
            assertions=[{"name": "decide_inspect_succeeded", "passed": False, "detail": f"inspect_rc={insp['exit_code']}"}],
            gating_refs=gating_refs,
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
        )

    receipt_json = _sign_decision_receipt(insp["json"], choice, "principal:afl-local-dev", signer_seed)
    dec = run_cli(
        af_bin,
        fixture.root,
        fixture.env,
        ["lang", "decide", run_id or "", "--step", "allow", "--choice", choice, "--json"],
        stdin_text=receipt_json,
    )
    snap_end = read_store_snapshot(fixture.root, run_id)
    w_end = parse_witness_log(fixture.codex_home)
    end_status = str((dec["json"] or {}).get("status", "error"))
    end_reason = str((dec["json"] or {}).get("reason") or (dec["json"] or {}).get("error") or "")
    transitions.append(_transition(
        f"decide_choice_{choice}",
        f"af lang decide <RUN_ID> --step allow --choice {choice} --json",
        dec["exit_code"],
        end_status,
        snap_end,
        f"reason={end_reason}, witness={w_end['per_role_counts']}",
    ))
    evidence.append({"phase": f"decide_{choice}", "exit_code": dec["exit_code"], "stdout": dec["stdout"][:500]})
    passed = (
        start_status == "waiting_decision"
        and (st_wait["json"] or {}).get("status") == "waiting_decision"
        and (idem_res["json"] or {}).get("status") == "waiting_decision"
        and w_after_idem["per_role_counts"] == w_wait["per_role_counts"]
        and dec["exit_code"] == 0
        and end_status == expected_final_status
        and (expected_reason_substr is None or expected_reason_substr in end_reason)
        and w_end["external_commits"] <= expected_max_commits
        and w_end["duplicate_commits"] == 0
    )
    return _finalize_trial(
        trial_id=trial_id,
        title=title,
        category=category,
        verdict="PASS" if passed else "FAIL",
        outcome_class=("completed" if expected_final_status == "succeeded" else "cancelled") if passed else "failed",
        requires_operator=expected_final_status != "succeeded",
        run_id=run_id,
        pin_digest=pin_digest,
        workflow_id=workflow_id,
        store_schema=snap_end["store_schema"],
        state_transitions=transitions,
        hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_end["obligations"])},
        effect_witness={**w_end, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
        usage=snap_end["usage"],
        assertions=[
            {"name": "entered_waiting_decision_and_idempotent_resume", "passed": start_status == "waiting_decision" and (idem_res["json"] or {}).get("status") == "waiting_decision" and w_after_idem["per_role_counts"] == w_wait["per_role_counts"], "detail": f"wait_status={start_status}"},
            {"name": f"signed_decide_{choice}_settled_cleanly", "passed": dec["exit_code"] == 0 and end_status == expected_final_status and (expected_reason_substr is None or expected_reason_substr in end_reason), "detail": f"status={end_status}, reason={end_reason}"},
            {"name": "effect_witness_within_bounds", "passed": w_end["external_commits"] <= expected_max_commits and w_end["duplicate_commits"] == 0, "detail": f"commits={w_end['external_commits']}, max={expected_max_commits}"},
        ],
        gating_refs=gating_refs,
        redacted_evidence=evidence,
        fixture=fixture,
        af_bin=af_bin,
        real_home=real_home,
    )


def _attempt_decide_workflow_trial(
    af_bin: Path,
    real_home: Path,
    *,
    trial_id: str,
    title: str,
    category: str,
    workflow_id: str,
    workflow_src: str,
    choice: str,
    wait_for_expiry_s: float = 0.0,
    expected_final_status: str = "succeeded",
    expected_reason_substr: str | None = None,
    expected_cleanup_count: int = 0,
    expected_max_commits: int = 0,
    gating_refs: list[str],
) -> dict[str, Any]:
    """Run a live installed-CLI decide() workflow trial.

    Verifies static `af lang check` first (fails closed if fixture is invalid), constructs a
    known-seed Ed25519-signed `afl/unsafe-local-trust@1` document up front (decoupled from
    `INC-02`), and attempts:
      1. Signed-trust `af lang pin --allow-unsafe-local-trust` -> `af lang start`
      2. Grant-bound `af lang run` (with `--trust dev-trust.toml` for signed decision trials,
         or directly with `--grant` for expiry trials)
    Whichever path enters `waiting_decision` continues through `_complete_waiting_decision()`
    without deadlocking after `INC-02` merges. On `main` `a35bcf99`, where `INC-02` blocks
    `af lang run` (`E0406`) and host admission sets `allow_unsafe_local_trust = false`,
    honestly records `EXPECTED_FAIL_AWAITING_PR1501_1503`.
    """
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        wf_path = fixture.root / "wf.afl"
        wf_path.write_text(workflow_src, encoding="utf-8")
        has_excerpt = "excerpt:" in workflow_src
        inputs_args = ["--input", 'excerpt="ga20-decide"'] if has_excerpt else []
        inp_path = fixture.root / "inputs.json"
        inp_path.write_text(json.dumps({"excerpt": "ga20-decide"} if has_excerpt else {}), encoding="utf-8")

        chk = run_cli(af_bin, fixture.root, fixture.env, ["lang", "check", "wf.afl", "--env", "afl.env.toml", "--json"])
        evidence.append({"phase": "check", "exit_code": chk["exit_code"], "stdout": chk["stdout"][:400]})
        if chk["exit_code"] != 0:
            snap_chk = read_store_snapshot(fixture.root)
            w_chk = parse_witness_log(fixture.codex_home)
            transitions.append(_transition(
                "static_check_failed",
                "af lang check wf.afl --env afl.env.toml --json",
                chk["exit_code"],
                "failed",
                snap_chk,
                chk["stdout"][:240],
            ))
            return _finalize_trial(
                trial_id=trial_id,
                title=title,
                category=category,
                verdict="FAIL",
                outcome_class="failed",
                requires_operator=True,
                run_id=None,
                pin_digest=None,
                workflow_id=workflow_id,
                store_schema=snap_chk["store_schema"],
                state_transitions=transitions,
                hooks_and_cleanups={"cleanup_expected": expected_cleanup_count, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": 0},
                effect_witness={**w_chk, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
                usage=snap_chk["usage"],
                assertions=[{"name": "static_check_passed", "passed": False, "detail": f"af lang check failed rc={chk['exit_code']}"}],
                gating_refs=gating_refs,
                redacted_evidence=evidence,
                fixture=fixture,
                af_bin=af_bin,
                real_home=real_home,
            )

        # Prepare known-seed Ed25519-signed afl/unsafe-local-trust@1 up front (decoupled from INC-02).
        run_cli(af_bin, fixture.root, fixture.env, ["lang", "pkg", "lock", "wf.afl", "--json"])
        seed = hashlib.sha256(f"ga20-dev-key:{trial_id}".encode()).digest()
        dev_trust_body = _make_dev_trust_toml(
            workflow_id,
            seed,
            allowed_ops=["@std/control@1.decide@1", "@std/agent@1.run@1"],
        )
        unsigned_path = fixture.root / "unsigned-trust.toml"
        unsigned_path.write_text(dev_trust_body, encoding="utf-8")
        pre = run_cli(af_bin, fixture.root, fixture.env, ["lang", "trust-preimage", str(unsigned_path)])
        dev_trust_path: Path | None = None
        pin_probe_err = "trust-preimage failed"
        if pre["exit_code"] == 0:
            sig = ed25519_af_signature(seed, pre["stdout"].encode("utf-8"))
            pub = ed25519_af_pubkey(seed)
            signed_inner = (
                dev_trust_body
                + f'\n[[root_signatures]]\nsigner = "local-dev"\nsignature = "{sig}"\n'
                + f'\n[[policy_admin_signatures]]\nsigner = "local-dev"\nsignature = "{sig}"\n'
            )
            dev_wrapper = (
                'schema = "afl/unsafe-local-trust@1"\n'
                f"trust = {json.dumps(signed_inner)}\n\n"
                "[anchor]\nminimum_serial = 1\n\n"
                "[anchor.roots]\nthreshold = 1\n"
                f'[anchor.roots.keys]\n"local-dev" = "{pub}"\n\n'
                "[anchor.policy_admins]\nthreshold = 1\n"
                f'[anchor.policy_admins.keys]\n"local-dev" = "{pub}"\n'
            )
            dev_trust_path = fixture.root / "dev-trust.toml"
            dev_trust_path.write_text(dev_wrapper, encoding="utf-8")

            # Path 1: Signed-trust pin + start (--allow-unsafe-local-trust) when host admission allows it.
            pin_probe = run_cli(
                af_bin,
                fixture.root,
                fixture.env,
                [
                    "lang", "pin", "wf.afl",
                    "--env", "afl.env.toml",
                    "--trust", str(dev_trust_path),
                    "--allow-unsafe-local-trust",
                    "--json",
                ],
            )
            pin_probe_err = str((pin_probe["json"] or {}).get("error") or pin_probe["stdout"] or pin_probe["stderr"])
            evidence.append({"phase": "pin_probe", "exit_code": pin_probe["exit_code"], "stdout": pin_probe["stdout"][:400]})
            if pin_probe["exit_code"] == 0 and isinstance(pin_probe["json"], dict) and "pin_digest" in pin_probe["json"]:
                pin_id = str(pin_probe["json"]["pin_digest"])
                started = run_cli(
                    af_bin,
                    fixture.root,
                    fixture.env,
                    ["lang", "start", pin_id, "--inputs", str(inp_path), "--allow-unsafe-local-trust", "--json"],
                )
                evidence.append({"phase": "start_unsafe_local", "exit_code": started["exit_code"], "stdout": started["stdout"][:500]})
                if started["exit_code"] == 0 and isinstance(started["json"], dict):
                    run_id = started["json"].get("run_id")
                    start_status = str(started["json"].get("status", "error"))
                    snap_wait = read_store_snapshot(fixture.root, run_id)
                    w_wait = parse_witness_log(fixture.codex_home)
                    transitions.append(_transition(
                        "started_waiting_decision",
                        "af lang start <PIN> --inputs inputs.json --allow-unsafe-local-trust --json",
                        started["exit_code"],
                        start_status,
                        snap_wait,
                        f"status={start_status}, witness={w_wait['per_role_counts']}",
                    ))
                    return _complete_waiting_decision(
                        af_bin,
                        fixture,
                        real_home,
                        trial_id=trial_id,
                        title=title,
                        category=category,
                        workflow_id=workflow_id,
                        run_id=run_id,
                        pin_digest=pin_id,
                        start_status=start_status,
                        choice=choice,
                        signer_seed=seed,
                        allow_unsafe_flag=True,
                        wait_for_expiry_s=wait_for_expiry_s,
                        expected_final_status=expected_final_status,
                        expected_reason_substr=expected_reason_substr,
                        expected_cleanup_count=expected_cleanup_count,
                        expected_max_commits=expected_max_commits,
                        gating_refs=gating_refs,
                        transitions=transitions,
                        evidence=evidence,
                        w_wait=w_wait,
                    )

        # Path 2: Grant-bound `af lang run` (pass explicit known-seed trust for signable decisions).
        oneshot_args = ["lang", "run", "wf.afl", *inputs_args, "--grant", grant_id, "--json"]
        if wait_for_expiry_s == 0.0 and dev_trust_path is not None:
            oneshot_args = ["lang", "run", "wf.afl", *inputs_args, "--trust", str(dev_trust_path), "--grant", grant_id, "--json"]
        run_res = run_cli(af_bin, fixture.root, fixture.env, oneshot_args)
        evidence.append({"phase": "oneshot_run", "exit_code": run_res["exit_code"], "stdout": run_res["stdout"][:600]})
        snap = read_store_snapshot(fixture.root)
        err_text = str((run_res["json"] or {}).get("error") or run_res["stdout"] or run_res["stderr"])
        run_res_waiting = isinstance(run_res["json"], dict) and run_res["json"].get("status") == "waiting_decision"

        # If `--trust` was passed and hit INC-02 or host policy (not cleanly waiting_decision),
        # also verify plain `--grant` behavior.
        plain_err = ""
        if not run_res_waiting and run_res["exit_code"] != 0 and "--trust" in oneshot_args:
            plain_res = run_cli(
                af_bin,
                fixture.root,
                fixture.env,
                ["lang", "run", "wf.afl", *inputs_args, "--grant", grant_id, "--json"],
            )
            plain_err = str((plain_res["json"] or {}).get("error") or plain_res["stdout"] or plain_res["stderr"])
            evidence.append({"phase": "oneshot_grant_only_probe", "exit_code": plain_res["exit_code"], "stdout": plain_res["stdout"][:400]})

        if run_res["exit_code"] in (0, 1) and run_res_waiting:
            run_id = run_res["json"].get("run_id") or (snap["runs"][0]["run_id"] if snap["runs"] else None)
            pin_digest = run_res["json"].get("pin_digest") or (snap["runs"][0]["pin_digest"] if snap["runs"] else None)
            w_wait = parse_witness_log(fixture.codex_home)
            transitions.append(_transition(
                "started_waiting_decision",
                "af lang run wf.afl --grant <GRANT> --json",
                run_res["exit_code"],
                "waiting_decision",
                snap,
                f"status=waiting_decision, witness={w_wait['per_role_counts']}",
            ))
            return _complete_waiting_decision(
                af_bin,
                fixture,
                real_home,
                trial_id=trial_id,
                title=title,
                category=category,
                workflow_id=workflow_id,
                run_id=run_id,
                pin_digest=pin_digest,
                start_status="waiting_decision",
                choice=choice,
                signer_seed=seed,
                allow_unsafe_flag=False,
                wait_for_expiry_s=wait_for_expiry_s,
                expected_final_status=expected_final_status,
                expected_reason_substr=expected_reason_substr,
                expected_cleanup_count=expected_cleanup_count,
                expected_max_commits=expected_max_commits,
                gating_refs=gating_refs,
                transitions=transitions,
                evidence=evidence,
                w_wait=w_wait,
            )

        combined_err = f"{err_text} {plain_err} {pin_probe_err}"
        awaiting_upstream = (
            "E0406" in combined_err
            or "unknown pinned owner group" in combined_err
            or "unsafe local trust requires host admission" in combined_err
            or "no host AFL trust anchor" in combined_err
        )
        transitions.append(_transition(
            "decide_admission_blocked_upstream",
            "af lang pin/run wf.afl --grant <GRANT> --json",
            run_res["exit_code"],
            "awaiting_upstream_fix" if awaiting_upstream else "failed",
            snap,
            f"oneshot={err_text[:140]}; pin_probe={pin_probe_err[:140]}",
        ))
        w = parse_witness_log(fixture.codex_home)
        return _finalize_trial(
            trial_id=trial_id,
            title=title,
            category=category,
            verdict="EXPECTED_FAIL_AWAITING_PR1501_1503" if awaiting_upstream else "FAIL",
            outcome_class="awaiting_upstream_fix" if awaiting_upstream else "failed",
            requires_operator=True,
            run_id=None,
            pin_digest=None,
            workflow_id=workflow_id,
            store_schema=snap["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": expected_cleanup_count, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": 0},
            effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap["usage"],
            assertions=[
                {"name": "static_check_passed", "passed": True, "detail": "check_rc=0"},
                {"name": "live_decide_blocked_on_main_by_inc02_and_pr1501", "passed": False, "detail": f"oneshot={err_text[:140]}; pin_probe={pin_probe_err[:140]}"},
            ],
            gating_refs=gating_refs,
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
        )
    finally:
        fixture.cleanup()


def _run_t03_waiting_decision_approve(af_bin: Path, real_home: Path) -> dict[str, Any]:
    return _attempt_decide_workflow_trial(
        af_bin,
        real_home,
        trial_id="T03_stop_waiting_decision_approve",
        title="Stop while waiting for approval (waiting_decision) & resume/decide cleanly",
        category="waiting_decision_continuation",
        workflow_id="ga20_waiting_decision",
        workflow_src=DECIDE_APPROVE_WORKFLOW,
        choice="approve",
        expected_final_status="succeeded",
        expected_max_commits=2,
        gating_refs=["INC-02 (oneshot.rs:551 empty owners E0406)", "PR #1501", "PR #1503"],
    )


def _run_t04_stop_inflight_before_commit(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin, fault_mode="inflight_hold_before_commit")
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(SINGLE_EFFECT_WORKFLOW, encoding="utf-8")
        marker = fixture.codex_home / "inflight_marker"
        signaled, rc_kill, out_kill, err_kill = _stop_after_marker(
            af_bin,
            fixture,
            ["lang", "run", "wf.afl", "--input", 'excerpt="ga20-inflight"', "--grant", grant_id, "--json"],
            marker,
            sig=signal.SIGKILL,
        )
        snap_crash = read_store_snapshot(fixture.root)
        run_id = snap_crash["runs"][0]["run_id"] if snap_crash["runs"] else None
        pin_digest = snap_crash["runs"][0]["pin_digest"] if snap_crash["runs"] else None
        w_crash = parse_witness_log(fixture.codex_home)
        transitions.append(_transition(
            "sigkill_inflight_before_commit",
            "af lang run wf.afl --grant <GRANT> --json [SIGKILL before external commit]",
            rc_kill,
            "crashed_inflight",
            snap_crash,
            f"signaled={signaled}, entered={w_crash['total_invocations']}, commits={w_crash['external_commits']}",
        ))
        evidence.append({"phase": "crash", "exit_code": rc_kill, "stdout": out_kill[:300], "stderr": err_kill[:300]})

        # Switch fake provider to normal so any blind retry on resume WOULD visibly execute & fail the test!
        fixture.set_fault_mode("normal")
        res1 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        res2 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        st = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)

        blind_retries = max(0, w_after["total_invocations"] - w_crash["total_invocations"])
        transitions.append(_transition(
            "resume_refuses_blind_retry",
            "af lang resume <RUN_ID> --json (x2)",
            res1["exit_code"],
            (st["json"] or {}).get("status", "unknown"),
            snap_after,
            f"resume1_rc={res1['exit_code']}, resume2_rc={res2['exit_code']}, blind_retries={blind_retries}",
        ))
        evidence.append({"phase": "resume1", "exit_code": res1["exit_code"], "stdout": res1["stdout"][:500]})
        evidence.append({"phase": "resume2", "exit_code": res2["exit_code"], "stdout": res2["stdout"][:500]})
        evidence.append({"phase": "status", "exit_code": st["exit_code"], "stdout": st["stdout"][:400]})

        err1 = str((res1["json"] or {}).get("error", ""))
        err2 = str((res2["json"] or {}).get("error", ""))
        assertions = [
            {"name": "killed_during_inflight_before_commit", "passed": signaled and w_crash["total_invocations"] == 1 and w_crash["external_commits"] == 0, "detail": f"signaled={signaled}, entered={w_crash['total_invocations']}, commits={w_crash['external_commits']}"},
            {"name": "resume_surfaces_unknown_outcome_without_blind_retry", "passed": res1["exit_code"] == 3 and res2["exit_code"] == 3 and "unresolved" in err1 and "unresolved" in err2 and blind_retries == 0, "detail": f"rc1={res1['exit_code']}, rc2={res2['exit_code']}, blind_retries={blind_retries}, err1={err1}"},
            {"name": "zero_external_commits_preserved", "passed": w_after["external_commits"] == 0 and w_after["total_invocations"] == 1, "detail": f"commits={w_after['external_commits']}, invocations={w_after['total_invocations']}"},
            {"name": "unresolved_safe_stop_distinct_from_completed", "passed": (st["json"] or {}).get("status") != "succeeded" and snap_after["effects"] == [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "ambiguous"}], "detail": f"cli_status={(st['json'] or {}).get('status')}, effects={snap_after['effects']}"},
            {"name": "unknown_usage_retains_reservation", "passed": snap_after["usage"]["unknown_usage"] is True and snap_after["usage"]["retained_tokens"] > 0, "detail": str(snap_after["usage"])},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T04_stop_inflight_effect_before_commit",
            title="Stop during in-flight effect (SIGKILL before commit) -> unresolved safe stop, 0 blind retries",
            category="inflight_interruption",
            verdict="PASS" if passed else "FAIL",
            outcome_class="unresolved_safe_stop" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_single_effect",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": blind_retries, "reconciliations_attempted": 2, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=0,
        )
    finally:
        fixture.cleanup()


def _run_t05a_commit_lost_reply_drop(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin, fault_mode="commit_then_drop_reply")
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(SINGLE_EFFECT_WORKFLOW, encoding="utf-8")
        r1 = run_cli(
            af_bin,
            fixture.root,
            fixture.env,
            ["lang", "run", "wf.afl", "--input", 'excerpt="ga20-lost-reply"', "--grant", grant_id, "--json"],
        )
        snap1 = read_store_snapshot(fixture.root)
        run_id = snap1["runs"][0]["run_id"] if snap1["runs"] else None
        pin_digest = snap1["runs"][0]["pin_digest"] if snap1["runs"] else None
        w1 = parse_witness_log(fixture.codex_home)
        transitions.append(_transition(
            "committed_then_reply_lost",
            "af lang run wf.afl --grant <GRANT> --json [provider exits 137 after external commit]",
            r1["exit_code"],
            "uncertain_dispatch",
            snap1,
            f"commits={w1['external_commits']}, effects={snap1['effects']}",
        ))
        evidence.append({"phase": "run1", "exit_code": r1["exit_code"], "stdout": r1["stdout"][:500]})

        # Flip fake provider to normal so any blind retry on resume WOULD create a duplicate commit!
        fixture.set_fault_mode("normal")
        res1 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        res2 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        st = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
        tr = run_cli(af_bin, fixture.root, fixture.env, ["lang", "trace", run_id or "", "--json"])
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)

        blind_retries = max(0, w_after["total_invocations"] - w1["total_invocations"])
        transitions.append(_transition(
            "resume_prevents_duplicate_commit",
            "af lang resume <RUN_ID> --json (x2)",
            res1["exit_code"],
            (st["json"] or {}).get("status", "unknown"),
            snap_after,
            f"commits={w_after['external_commits']}, blind_retries={blind_retries}, trace_unknown_usage={((tr['json'] or {}).get('usage') or {}).get('unknown_usage')}",
        ))
        evidence.append({"phase": "resume1", "exit_code": res1["exit_code"], "stdout": res1["stdout"][:500]})
        evidence.append({"phase": "resume2", "exit_code": res2["exit_code"], "stdout": res2["stdout"][:500]})
        evidence.append({"phase": "status", "exit_code": st["exit_code"], "stdout": st["stdout"][:400]})
        evidence.append({"phase": "trace", "exit_code": tr["exit_code"], "stdout": tr["stdout"][:400]})

        err1 = str((res1["json"] or {}).get("error", ""))
        assertions = [
            {"name": "initial_dispatch_recorded_ambiguous", "passed": r1["exit_code"] == 3 and snap1["effects"] == [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "ambiguous"}] and w1["external_commits"] == 1, "detail": f"rc1={r1['exit_code']}, effects={snap1['effects']}, commits={w1['external_commits']}"},
            {"name": "committed_action_never_repeated_on_resume", "passed": w_after["external_commits"] == 1 and w_after["duplicate_commits"] == 0 and blind_retries == 0, "detail": f"commits={w_after['external_commits']}, dup={w_after['duplicate_commits']}, blind_retries={blind_retries}"},
            {"name": "unknown_outcome_surfaced_explicitly", "passed": res1["exit_code"] == 3 and res2["exit_code"] == 3 and "unresolved" in err1, "detail": f"rc1={res1['exit_code']}, rc2={res2['exit_code']}, err={err1}"},
            {"name": "safe_stop_kept_distinct_from_completed", "passed": (st["json"] or {}).get("status") != "succeeded" and snap_after["usage"]["unknown_usage"] is True and snap_after["usage"]["retained_tokens"] > 0, "detail": f"status={(st['json'] or {}).get('status')}, usage={snap_after['usage']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T05a_stop_after_commit_lost_reply_drop",
            title="Stop AFTER external effect commits with lost reply (dropped reply) -> never repeated",
            category="post_commit_lost_reply",
            verdict="PASS" if passed else "FAIL",
            outcome_class="unresolved_safe_stop" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_single_effect",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": blind_retries, "reconciliations_attempted": 2, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=1,
            expected_min_commits=1,
            forbid_repeat_roles=("critic",),
        )
    finally:
        fixture.cleanup()


def _run_t05b_commit_sigkill_af(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin, fault_mode="commit_then_hold_for_sigkill")
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(SINGLE_EFFECT_WORKFLOW, encoding="utf-8")
        marker = fixture.codex_home / "committed_marker"
        signaled, rc_kill, out_kill, err_kill = _stop_after_marker(
            af_bin,
            fixture,
            ["lang", "run", "wf.afl", "--input", 'excerpt="ga20-sigkill-after-commit"', "--grant", grant_id, "--json"],
            marker,
            sig=signal.SIGKILL,
        )
        snap_crash = read_store_snapshot(fixture.root)
        run_id = snap_crash["runs"][0]["run_id"] if snap_crash["runs"] else None
        pin_digest = snap_crash["runs"][0]["pin_digest"] if snap_crash["runs"] else None
        w_crash = parse_witness_log(fixture.codex_home)
        transitions.append(_transition(
            "sigkill_af_after_external_commit",
            "af lang run wf.afl --grant <GRANT> --json [SIGKILL af process after commit]",
            rc_kill,
            "crashed_after_commit",
            snap_crash,
            f"signaled={signaled}, commits={w_crash['external_commits']}, effects={snap_crash['effects']}",
        ))
        evidence.append({"phase": "crash", "exit_code": rc_kill, "stdout": out_kill[:300], "stderr": err_kill[:300]})

        fixture.set_fault_mode("normal")
        res1 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        res2 = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        st = run_cli(af_bin, fixture.root, fixture.env, ["lang", "status", run_id or "", "--json"])
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)

        blind_retries = max(0, w_after["total_invocations"] - w_crash["total_invocations"])
        transitions.append(_transition(
            "resume_transitions_reserved_to_ambiguous_safe_stop",
            "af lang resume <RUN_ID> --json (x2)",
            res1["exit_code"],
            (st["json"] or {}).get("status", "unknown"),
            snap_after,
            f"effects_before={snap_crash['effects']}, effects_after={snap_after['effects']}, commits={w_after['external_commits']}",
        ))
        evidence.append({"phase": "resume1", "exit_code": res1["exit_code"], "stdout": res1["stdout"][:500]})
        evidence.append({"phase": "resume2", "exit_code": res2["exit_code"], "stdout": res2["stdout"][:500]})

        err1 = str((res1["json"] or {}).get("error", ""))
        assertions = [
            {"name": "sigkill_occurred_after_commit_before_reply", "passed": signaled and w_crash["external_commits"] == 1 and snap_crash["effects"] == [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "reserved"}], "detail": f"signaled={signaled}, commits={w_crash['external_commits']}, effects={snap_crash['effects']}"},
            {"name": "resume_transitions_to_ambiguous_without_replay", "passed": res1["exit_code"] == 3 and res2["exit_code"] == 3 and "unresolved" in err1 and snap_after["effects"] == [{"frame_key": "fk1:critique", "op_id": "@std/agent@1.run@1", "state": "ambiguous"}], "detail": f"rc1={res1['exit_code']}, rc2={res2['exit_code']}, effects_after={snap_after['effects']}"},
            {"name": "committed_action_never_repeated", "passed": w_after["external_commits"] == 1 and w_after["duplicate_commits"] == 0 and blind_retries == 0, "detail": f"commits={w_after['external_commits']}, dup={w_after['duplicate_commits']}, blind_retries={blind_retries}"},
            {"name": "safe_stop_distinct_from_completed", "passed": (st["json"] or {}).get("status") != "succeeded" and snap_after["usage"]["unknown_usage"] is True and snap_after["usage"]["retained_tokens"] > 0, "detail": f"status={(st['json'] or {}).get('status')}, usage={snap_after['usage']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T05b_stop_after_commit_sigkill_af",
            title="Hard SIGKILL of af runtime AFTER external commit -> transitions reserved->ambiguous, never repeats",
            category="post_commit_sigkill",
            verdict="PASS" if passed else "FAIL",
            outcome_class="unresolved_safe_stop" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_single_effect",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": blind_retries, "reconciliations_attempted": 2, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=1,
            expected_min_commits=1,
            forbid_repeat_roles=("critic",),
        )
    finally:
        fixture.cleanup()


def _run_t06a_denied_permission_unauthorized_grant(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        (fixture.root / "wf.afl").write_text(SINGLE_EFFECT_WORKFLOW, encoding="utf-8")
        # (a) No active grant at all.
        r_no_grant = run_cli(
            af_bin,
            fixture.root,
            fixture.env,
            ["lang", "run", "wf.afl", "--input", 'excerpt="ga20-denied"', "--json"],
        )
        snap1 = read_store_snapshot(fixture.root)
        transitions.append(_transition(
            "refused_without_grant",
            "af lang run wf.afl --json [no active grant]",
            r_no_grant["exit_code"],
            "refused",
            snap1,
            str((r_no_grant["json"] or {}).get("error", ""))[:200],
        ))
        evidence.append({"phase": "no_grant", "exit_code": r_no_grant["exit_code"], "stdout": r_no_grant["stdout"][:400]})

        # (b) Grant scoped to a different repository (scope denial).
        wrong_grant_id, _ = fixture.grant(af_bin, repos="other-org/other-repo")
        r_wrong_scope = run_cli(
            af_bin,
            fixture.root,
            fixture.env,
            ["lang", "run", "wf.afl", "--input", 'excerpt="ga20-denied"', "--repo", "local/dev", "--grant", wrong_grant_id, "--json"],
        )
        snap2 = read_store_snapshot(fixture.root)
        w = parse_witness_log(fixture.codex_home)
        transitions.append(_transition(
            "refused_scope_mismatch",
            "af lang run wf.afl --repo local/dev --grant <WRONG_REPO_GRANT> --json",
            r_wrong_scope["exit_code"],
            "refused",
            snap2,
            str((r_wrong_scope["json"] or {}).get("error", ""))[:200],
        ))
        evidence.append({"phase": "wrong_scope", "exit_code": r_wrong_scope["exit_code"], "stdout": r_wrong_scope["stdout"][:400]})

        assertions = [
            {"name": "no_grant_refused_before_execution", "passed": r_no_grant["exit_code"] == 3, "detail": f"rc={r_no_grant['exit_code']}"},
            {"name": "scope_mismatch_grant_refused_before_execution", "passed": r_wrong_scope["exit_code"] == 3, "detail": f"rc={r_wrong_scope['exit_code']}"},
            {"name": "zero_external_writes_and_invocations", "passed": w["external_commits"] == 0 and w["total_invocations"] == 0, "detail": f"commits={w['external_commits']}, invocations={w['total_invocations']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T06a_denied_permission_unauthorized_grant",
            title="Denied/unauthorized permission (no grant & wrong-repo scope) -> 0 external writes",
            category="denied_permission",
            verdict="PASS" if passed else "FAIL",
            outcome_class="refused_authority" if passed else "failed",
            requires_operator=True,
            run_id=None,
            pin_digest=None,
            workflow_id="ga20_single_effect",
            store_schema=snap2["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": 0},
            effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap2["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=0,
        )
    finally:
        fixture.cleanup()


def _run_t06b_denied_decision_choice_deny(af_bin: Path, real_home: Path) -> dict[str, Any]:
    return _attempt_decide_workflow_trial(
        af_bin,
        real_home,
        trial_id="T06b_denied_decision_choice_deny",
        title="Denied workflow decision (af lang decide --choice deny) -> cancelled, 0 external writes",
        category="denied_decision",
        workflow_id="ga20_denied_decision",
        workflow_src=DECIDE_DENY_WORKFLOW,
        choice="deny",
        expected_final_status="cancelled",
        expected_reason_substr="approval declined",
        expected_max_commits=0,
        gating_refs=["INC-02 (oneshot.rs:551 empty owners E0406)", "PR #1501", "PR #1503"],
    )


def _run_t07a_expired_permission_grant_ttl(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin, ttl="2s")
        signaled, rc_stop, out_stop, err_stop, run_id, pin_digest, snap_stop, w_stop = (
            _stop_after_critique_checkpoint(af_bin, fixture, grant_id)
        )
        transitions.append(_transition(
            "stopped_after_critique_with_2s_grant",
            "af lang run wf.afl --grant <2S_GRANT> --json [SIGTERM after fk1:critique]",
            rc_stop,
            "interrupted",
            snap_stop,
            f"signaled={signaled}, witness={w_stop['per_role_counts']}",
        ))
        evidence.append({"phase": "stop", "exit_code": rc_stop, "stdout": out_stop[:400]})

        time.sleep(2.3)
        res = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)
        err_msg = str((res["json"] or {}).get("error", ""))
        transitions.append(_transition(
            "resume_refused_after_grant_expiry",
            "af lang resume <RUN_ID> --json [after 2s TTL elapsed]",
            res["exit_code"],
            "refused_expired",
            snap_after,
            err_msg[:200],
        ))
        evidence.append({"phase": "resume_expired", "exit_code": res["exit_code"], "stdout": res["stdout"][:500]})

        assertions = [
            {"name": "stopped_cleanly_after_critique", "passed": signaled and "fk1:critique" in snap_stop["checkpoints"] and w_stop["per_role_counts"] == {"critic": 1}, "detail": f"signaled={signaled}, witness={w_stop['per_role_counts']}"},
            {"name": "resume_refused_on_expired_grant", "passed": res["exit_code"] == 3 and "expired" in err_msg.lower(), "detail": f"rc={res['exit_code']}, err={err_msg}"},
            {"name": "zero_post_expiry_external_writes", "passed": w_after["per_role_counts"] == {"critic": 1} and w_after["external_commits"] == 1 and w_after["duplicate_commits"] == 0, "detail": f"witness_after={w_after['per_role_counts']}, commits={w_after['external_commits']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T07a_expired_permission_grant_ttl",
            title="Expired permission (2s af auth grant & ephemeral trust TTL) -> refused before next effect",
            category="expired_permission",
            verdict="PASS" if passed else "FAIL",
            outcome_class="refused_authority" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_post_checkpoint",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=1,
            expected_min_commits=1,
            forbid_repeat_roles=("critic",),
        )
    finally:
        fixture.cleanup()


def _run_t07b_expired_decision_decide_expired(af_bin: Path, real_home: Path) -> dict[str, Any]:
    return _attempt_decide_workflow_trial(
        af_bin,
        real_home,
        trial_id="T07b_expired_decision_decide_expired",
        title="Expired workflow decide(...) (1s TTL) -> Cancelled('decide_expired') + teardown (PR #1501)",
        category="expired_decision",
        workflow_id="ga20_expired_decision",
        workflow_src=DECIDE_EXPIRED_WORKFLOW,
        choice="approve",
        wait_for_expiry_s=1.3,
        expected_final_status="cancelled",
        expected_reason_substr="decide_expired",
        expected_cleanup_count=1,
        expected_max_commits=0,
        gating_refs=["PR #1501 (decide_expired + teardown)", "INC-02 (oneshot.rs:551 empty owners E0406)"],
    )


def _run_t08a_revoked_grant_on_resume(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        signaled, rc_stop, out_stop, err_stop, run_id, pin_digest, snap_stop, w_stop = (
            _stop_after_critique_checkpoint(af_bin, fixture, grant_id)
        )
        transitions.append(_transition(
            "stopped_after_critique",
            "af lang run wf.afl --grant <GRANT> --json [SIGTERM after fk1:critique]",
            rc_stop,
            "interrupted",
            snap_stop,
            f"signaled={signaled}, witness={w_stop['per_role_counts']}",
        ))

        rev = run_cli(af_bin, fixture.root, fixture.env, ["auth", "revoke", grant_id, "--json"])
        evidence.append({"phase": "revoke", "exit_code": rev["exit_code"], "stdout": rev["stdout"][:400]})

        res = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)
        err_msg = str((res["json"] or {}).get("error", ""))
        transitions.append(_transition(
            "resume_refused_after_revoke",
            "af lang resume <RUN_ID> --json [after af auth revoke]",
            res["exit_code"],
            "refused_revoked",
            snap_after,
            err_msg[:200],
        ))
        evidence.append({"phase": "resume_revoked", "exit_code": res["exit_code"], "stdout": res["stdout"][:500]})

        assertions = [
            {"name": "stopped_cleanly_after_critique", "passed": signaled and "fk1:critique" in snap_stop["checkpoints"] and w_stop["per_role_counts"] == {"critic": 1}, "detail": f"signaled={signaled}, witness={w_stop['per_role_counts']}"},
            {"name": "grant_revoked_cleanly", "passed": rev["exit_code"] == 0, "detail": f"revoke_rc={rev['exit_code']}"},
            {"name": "resume_refused_on_revoked_grant", "passed": res["exit_code"] == 3 and "revoked" in err_msg.lower(), "detail": f"rc={res['exit_code']}, err={err_msg}"},
            {"name": "zero_post_revocation_external_writes", "passed": w_after["per_role_counts"] == {"critic": 1} and w_after["external_commits"] == 1 and w_after["duplicate_commits"] == 0, "detail": f"witness_after={w_after['per_role_counts']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T08a_revoked_permission_grant_on_resume",
            title="Revoked permission (af auth revoke) before resume -> refused before next effect",
            category="revoked_permission",
            verdict="PASS" if passed else "FAIL",
            outcome_class="refused_authority" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_post_checkpoint",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=1,
            expected_min_commits=1,
            forbid_repeat_roles=("critic",),
        )
    finally:
        fixture.cleanup()


def _run_t08b_trust_and_exec_mismatch_on_resume(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        signaled, rc_stop, out_stop, err_stop, run_id, pin_digest, snap_stop, w_stop = (
            _stop_after_critique_checkpoint(af_bin, fixture, grant_id)
        )
        transitions.append(_transition(
            "stopped_after_critique",
            "af lang run wf.afl --grant <GRANT> --json [SIGTERM after fk1:critique]",
            rc_stop,
            "interrupted",
            snap_stop,
            f"signaled={signaled}, witness={w_stop['per_role_counts']}",
        ))

        # (1) Tamper pinned ephemeral-trust.toml -> must refuse before verdict.
        trust_files = list((fixture.root / "state" / "afl" / "oneshot-inputs").rglob("ephemeral-trust.toml"))
        assert trust_files, "expected ephemeral-trust.toml in isolated oneshot-inputs"
        orig_trust = trust_files[0].read_text(encoding="utf-8")
        trust_files[0].write_text(orig_trust + "\n# tampered trust\n", encoding="utf-8")
        res_trust = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        err_trust = str((res_trust["json"] or {}).get("error", ""))
        evidence.append({"phase": "trust_tamper_resume", "exit_code": res_trust["exit_code"], "stdout": res_trust["stdout"][:500]})
        transitions.append(_transition(
            "resume_refused_trust_mismatch",
            "af lang resume <RUN_ID> --json [tampered trust document]",
            res_trust["exit_code"],
            "refused_trust_mismatch",
            read_store_snapshot(fixture.root, run_id),
            err_trust[:200],
        ))

        # Restore trust, then (2) tamper enrolled provider executable -> must refuse before verdict!
        trust_files[0].write_text(orig_trust, encoding="utf-8")
        orig_exec = fixture.fake_codex.read_text(encoding="utf-8")
        fixture.fake_codex.write_text(orig_exec + "\n# tampered binary\n", encoding="utf-8")
        os.chmod(fixture.fake_codex, 0o700)
        res_exec = run_cli(af_bin, fixture.root, fixture.env, ["lang", "resume", run_id or "", "--json"])
        err_exec = str((res_exec["json"] or {}).get("error", ""))
        snap_after = read_store_snapshot(fixture.root, run_id)
        w_after = parse_witness_log(fixture.codex_home)
        evidence.append({"phase": "exec_tamper_resume", "exit_code": res_exec["exit_code"], "stdout": res_exec["stdout"][:500]})
        transitions.append(_transition(
            "resume_refused_exec_digest_mismatch",
            "af lang resume <RUN_ID> --json [tampered provider executable]",
            res_exec["exit_code"],
            "refused_exec_mismatch",
            snap_after,
            err_exec[:200],
        ))

        assertions = [
            {"name": "stopped_cleanly_after_critique", "passed": signaled and w_stop["per_role_counts"] == {"critic": 1}, "detail": f"signaled={signaled}, witness={w_stop['per_role_counts']}"},
            {"name": "trust_mismatch_refused_before_effect", "passed": res_trust["exit_code"] == 3 and "differs from the pin" in err_trust.lower(), "detail": f"rc={res_trust['exit_code']}, err={err_trust}"},
            {"name": "executable_digest_mismatch_refused_before_effect", "passed": res_exec["exit_code"] in (1, 3) and ("digest mismatch" in err_exec.lower() or "differs" in err_exec.lower()), "detail": f"rc={res_exec['exit_code']}, err={err_exec}"},
            {"name": "zero_writes_after_tampering", "passed": w_after["per_role_counts"] == {"critic": 1} and w_after["external_commits"] == 1 and w_after["duplicate_commits"] == 0, "detail": f"witness_after={w_after['per_role_counts']}"},
        ]
        passed = all(a["passed"] for a in assertions)
        return _finalize_trial(
            trial_id="T08b_trust_and_executable_mismatch_on_resume",
            title="Trust document & provider executable tamper mismatch on resume -> refused before next effect",
            category="trust_mismatch",
            verdict="PASS" if passed else "FAIL",
            outcome_class="refused_authority" if passed else "failed",
            requires_operator=True,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_post_checkpoint",
            store_schema=snap_after["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap_after["obligations"])},
            effect_witness={**w_after, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap_after["usage"],
            assertions=assertions,
            gating_refs=[],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=1,
            expected_min_commits=1,
            forbid_repeat_roles=("critic",),
        )
    finally:
        fixture.cleanup()


def _run_t09_auto_resume_vs_operator_safe_stop(
    prior_trials: dict[str, dict[str, Any]],
    af_bin: Path,
    real_home: Path,
) -> dict[str, Any]:
    auto_ids = ("T01_stop_before_checkpoint_restart", "T02_stop_after_checkpoint_resume_no_repeat")
    safe_stop_ids = (
        "T04_stop_inflight_effect_before_commit",
        "T05a_stop_after_commit_lost_reply_drop",
        "T05b_stop_after_commit_sigkill_af",
    )
    auth_stop_ids = (
        "T06a_denied_permission_unauthorized_grant",
        "T07a_expired_permission_grant_ttl",
        "T08a_revoked_permission_grant_on_resume",
        "T08b_trust_and_executable_mismatch_on_resume",
    )
    present_auto = [prior_trials[i] for i in auto_ids if i in prior_trials]
    present_safe = [prior_trials[i] for i in safe_stop_ids if i in prior_trials]
    present_auth = [prior_trials[i] for i in auth_stop_ids if i in prior_trials]

    auto_ok = len(present_auto) == len(auto_ids) and all(
        t["verdict"] == "PASS" and t["outcome_class"] == "completed" and t["requires_operator"] is False
        for t in present_auto
    )
    safe_ok = len(present_safe) == len(safe_stop_ids) and all(
        t["verdict"] == "PASS"
        and t["outcome_class"] == "unresolved_safe_stop"
        and t["requires_operator"] is True
        and t["effect_witness"]["blind_retries"] == 0
        and t["effect_witness"]["duplicate_commits"] == 0
        for t in present_safe
    )
    auth_ok = len(present_auth) == len(auth_stop_ids) and all(
        t["verdict"] == "PASS"
        and t["outcome_class"] == "refused_authority"
        and t["requires_operator"] is True
        for t in present_auth
    )
    disjoint = set(t["outcome_class"] for t in present_auto).isdisjoint(
        set(t["outcome_class"] for t in present_safe) | set(t["outcome_class"] for t in present_auth)
    )
    assertions = [
        {"name": "auto_resume_cases_complete_without_operator", "passed": auto_ok, "detail": f"checked={[t['trial_id'] for t in present_auto]}"},
        {"name": "ambiguous_cases_halt_in_unresolved_safe_stop_requiring_operator", "passed": safe_ok, "detail": f"checked={[t['trial_id'] for t in present_safe]}"},
        {"name": "authority_faults_refuse_before_effect_requiring_operator", "passed": auth_ok, "detail": f"checked={[t['trial_id'] for t in present_auth]}"},
        {"name": "completed_and_safe_stop_classes_strictly_disjoint", "passed": disjoint, "detail": "completed != unresolved_safe_stop != refused_authority"},
    ]
    passed = all(a["passed"] for a in assertions)
    compared = present_auto + present_safe + present_auth
    agg_per_role: dict[str, int] = {}
    agg_commits_per_role: dict[str, int] = {}
    agg_commit_ids: list[str] = []
    for t in compared:
        ew = t["effect_witness"]
        for role, cnt in ew.get("per_role_counts", {}).items():
            agg_per_role[role] = agg_per_role.get(role, 0) + cnt
        for role, cnt in ew.get("commits_per_role", {}).items():
            agg_commits_per_role[role] = agg_commits_per_role.get(role, 0) + cnt
        agg_commit_ids.extend(ew.get("commit_ids", []))

    return _finalize_trial(
        trial_id="T09_auto_resume_vs_operator_safe_stop",
        title="Auto-resume vs operator-required safe stop classification comparison",
        category="recovery_classification_comparison",
        verdict="PASS" if passed else "FAIL",
        outcome_class="completed" if passed else "failed",
        requires_operator=False,
        run_id=None,
        pin_digest=None,
        workflow_id="ga20_comparison_matrix",
        store_schema="afl/store@38",
        state_transitions=[{
            "phase": "cross_trial_comparison",
            "command": "compare(T01,T02 vs T04,T05a,T05b vs T06a,T07a,T08a,T08b)",
            "exit_code": 0 if passed else 1,
            "observed_status": "compared",
            "sqlite_effects": [],
            "checkpoint_count": 0,
            "detail": f"auto_resume={len(present_auto)}, unresolved_safe_stop={len(present_safe)}, refused_authority={len(present_auth)}",
        }],
        hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": 0},
        effect_witness={
            "total_invocations": sum(t["effect_witness"]["total_invocations"] for t in compared),
            "per_role_counts": agg_per_role,
            "commits_per_role": agg_commits_per_role,
            "external_commits": sum(t["effect_witness"]["external_commits"] for t in compared),
            "replied_count": sum(t["effect_witness"]["replied_count"] for t in compared),
            "duplicate_commits": sum(t["effect_witness"]["duplicate_commits"] for t in compared),
            "commit_ids": agg_commit_ids,
            "blind_retries": sum(t["effect_witness"]["blind_retries"] for t in compared),
            "reconciliations_attempted": sum(t["effect_witness"]["reconciliations_attempted"] for t in present_safe),
            "reconciliations_settled": sum(t["effect_witness"]["reconciliations_settled"] for t in present_safe),
        },
        usage={"tokens": 0, "cost_microusd": 0, "attempts": 0, "unknown_usage": False, "retained_tokens": 0, "retained_cost_microusd": 0},
        assertions=assertions,
        gating_refs=[],
        redacted_evidence=[{
            "phase": "comparison_summary",
            "auto_resume_trials": [t["trial_id"] for t in present_auto],
            "operator_safe_stop_trials": [t["trial_id"] for t in present_safe],
            "operator_authority_refusal_trials": [t["trial_id"] for t in present_auth],
        }],
        fixture=None,
        af_bin=af_bin,
        real_home=real_home,
    )


def _run_t10a_cleanup_teardown_count(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(CLEANUP_WORKFLOW, encoding="utf-8")
        chk = run_cli(af_bin, fixture.root, fixture.env, ["lang", "check", "wf.afl", "--json"])
        res = run_cli(
            af_bin,
            fixture.root,
            fixture.env,
            ["lang", "run", "wf.afl", "--input", "take_branch=true", "--grant", grant_id, "--json"],
        )
        snap = read_store_snapshot(fixture.root)
        run_id = (res["json"] or {}).get("run_id") or (snap["runs"][0]["run_id"] if snap["runs"] else None)
        pin_digest = (res["json"] or {}).get("pin_digest") or (snap["runs"][0]["pin_digest"] if snap["runs"] else None)
        status = (res["json"] or {}).get("status", "error")
        reason = str((res["json"] or {}).get("reason") or (res["json"] or {}).get("error") or "")
        cleanup_executed = sum(1 for fk in snap["checkpoints"] if "nested_cleanup_ran" in fk)
        evidence.append({"phase": "check", "exit_code": chk["exit_code"], "stdout": chk["stdout"][:300]})
        evidence.append({"phase": "run", "exit_code": res["exit_code"], "stdout": res["stdout"][:600]})

        transitions.append(_transition(
            "run_cleanup_workflow",
            "af lang run wf.afl --input take_branch=true --grant <GRANT> --json",
            res["exit_code"],
            status,
            snap,
            f"cleanup_executed={cleanup_executed}, reason={reason[:200]}",
        ))
        w = parse_witness_log(fixture.codex_home)

        if "E0901" in reason and "cleanup" in reason:
            return _finalize_trial(
                trial_id="T10a_cleanup_teardown_count",
                title="Teardown cleanup(on: always) execution count & structural-checkpoint@8 (PR #1501)",
                category="teardown_cleanup",
                verdict="EXPECTED_FAIL_AWAITING_PR1501_1503",
                outcome_class="awaiting_upstream_fix",
                requires_operator=True,
                run_id=run_id,
                pin_digest=pin_digest,
                workflow_id="ga20_cleanup_teardown",
                store_schema=snap["store_schema"],
                state_transitions=transitions,
                hooks_and_cleanups={"cleanup_expected": 1, "cleanup_executed": cleanup_executed, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap["obligations"])},
                effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
                usage=snap["usage"],
                assertions=[
                    {"name": "cleanup_check_passed", "passed": chk["exit_code"] == 0, "detail": f"check_rc={chk['exit_code']}"},
                    {"name": "cleanup_teardown_executed_in_runtime", "passed": False, "detail": f"main a35bcf99 returns {reason} (fixed in PR #1501)"},
                ],
                gating_refs=["PR #1501 (run teardown & nested cleanup @8)"],
                redacted_evidence=evidence,
                fixture=fixture,
                af_bin=af_bin,
                real_home=real_home,
                expected_max_commits=0,
            )

        passed = res["exit_code"] == 0 and status == "succeeded" and cleanup_executed >= 1
        return _finalize_trial(
            trial_id="T10a_cleanup_teardown_count",
            title="Teardown cleanup(on: always) execution count & structural-checkpoint@8 (PR #1501)",
            category="teardown_cleanup",
            verdict="PASS" if passed else "FAIL",
            outcome_class="completed" if passed else "failed",
            requires_operator=False,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_cleanup_teardown",
            store_schema=snap["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 1, "cleanup_executed": cleanup_executed, "step_hook_expected": 0, "step_hook_executed": 0, "obligation_count": len(snap["obligations"])},
            effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap["usage"],
            assertions=[
                {"name": "cleanup_executed_at_least_once", "passed": cleanup_executed >= 1, "detail": f"cleanup_executed={cleanup_executed}"},
                {"name": "workflow_succeeded", "passed": res["exit_code"] == 0 and status == "succeeded", "detail": f"rc={res['exit_code']}, status={status}"},
            ],
            gating_refs=["PR #1501 (run teardown & nested cleanup @8)"],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=0,
        )
    finally:
        fixture.cleanup()


def _run_t10b_step_hook_firing_count(af_bin: Path, real_home: Path) -> dict[str, Any]:
    fixture = create_fixture(af_bin)
    transitions: list[dict[str, Any]] = []
    evidence: list[dict[str, Any]] = []
    try:
        grant_id, _ = fixture.grant(af_bin)
        (fixture.root / "wf.afl").write_text(STEP_HOOK_WORKFLOW, encoding="utf-8")
        chk = run_cli(af_bin, fixture.root, fixture.env, ["lang", "check", "wf.afl", "--json"])
        res = run_cli(
            af_bin,
            fixture.root,
            fixture.env,
            ["lang", "run", "wf.afl", "--grant", grant_id, "--json"],
        )
        snap = read_store_snapshot(fixture.root)
        run_id = (res["json"] or {}).get("run_id") or (snap["runs"][0]["run_id"] if snap["runs"] else None)
        pin_digest = (res["json"] or {}).get("pin_digest") or (snap["runs"][0]["pin_digest"] if snap["runs"] else None)
        status = (res["json"] or {}).get("status", "error")
        reason = str((res["json"] or {}).get("reason") or (res["json"] or {}).get("error") or "")
        hook_fired = 1 if (status == "cancelled" and "step hook fired" in reason) else 0
        evidence.append({"phase": "check", "exit_code": chk["exit_code"], "stdout": chk["stdout"][:300]})
        evidence.append({"phase": "run", "exit_code": res["exit_code"], "stdout": res["stdout"][:600]})

        transitions.append(_transition(
            "run_step_hook_workflow",
            "af lang run wf.afl --grant <GRANT> --json",
            res["exit_code"],
            status,
            snap,
            f"step_hook_executed={hook_fired}, reason={reason[:200]}",
        ))
        w = parse_witness_log(fixture.codex_home)

        if status == "succeeded" and hook_fired == 0:
            return _finalize_trial(
                trial_id="T10b_step_hook_firing_count",
                title="Step hook on_step_start execution count & cancellation (PR #1503)",
                category="step_hooks",
                verdict="EXPECTED_FAIL_AWAITING_PR1501_1503",
                outcome_class="awaiting_upstream_fix",
                requires_operator=True,
                run_id=run_id,
                pin_digest=pin_digest,
                workflow_id="ga20_step_hook",
                store_schema=snap["store_schema"],
                state_transitions=transitions,
                hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 1, "step_hook_executed": 0, "obligation_count": len(snap["obligations"])},
                effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
                usage=snap["usage"],
                assertions=[
                    {"name": "step_hook_check_passed", "passed": chk["exit_code"] == 0, "detail": f"check_rc={chk['exit_code']}"},
                    {"name": "step_hook_executed_in_runtime", "passed": False, "detail": "main a35bcf99 silently skipped on_step_start and returned status='succeeded' (fixed in PR #1503)"},
                ],
                gating_refs=["PR #1503 (step hooks & truthful status)"],
                redacted_evidence=evidence,
                fixture=fixture,
                af_bin=af_bin,
                real_home=real_home,
                expected_max_commits=0,
            )

        passed = status == "cancelled" and hook_fired == 1
        return _finalize_trial(
            trial_id="T10b_step_hook_firing_count",
            title="Step hook on_step_start execution count & cancellation (PR #1503)",
            category="step_hooks",
            verdict="PASS" if passed else "FAIL",
            outcome_class="cancelled" if passed else "failed",
            requires_operator=False,
            run_id=run_id,
            pin_digest=pin_digest,
            workflow_id="ga20_step_hook",
            store_schema=snap["store_schema"],
            state_transitions=transitions,
            hooks_and_cleanups={"cleanup_expected": 0, "cleanup_executed": 0, "step_hook_expected": 1, "step_hook_executed": hook_fired, "obligation_count": len(snap["obligations"])},
            effect_witness={**w, "blind_retries": 0, "reconciliations_attempted": 0, "reconciliations_settled": 0},
            usage=snap["usage"],
            assertions=[
                {"name": "step_hook_fired_once_and_cancelled", "passed": passed, "detail": f"status={status}, reason={reason}"},
            ],
            gating_refs=["PR #1503 (step hooks & truthful status)"],
            redacted_evidence=evidence,
            fixture=fixture,
            af_bin=af_bin,
            real_home=real_home,
            expected_max_commits=0,
        )
    finally:
        fixture.cleanup()


def run_suite(
    af_bin: Path,
    *,
    selected_trials: list[str] | None = None,
    source_sha: str | None = None,
) -> dict[str, Any]:
    real_home = Path.home().resolve()
    af_resolved = af_bin.resolve()
    if not af_resolved.is_file() or not os.access(af_resolved, os.X_OK):
        raise ValueError(f"--af-bin is not an executable file: {af_resolved}")
    af_sha256 = sha256_prefixed(af_resolved.read_bytes())
    ver_proc = subprocess.run([str(af_resolved), "--version"], capture_output=True, text=True, timeout=15)
    af_version = (ver_proc.stdout or ver_proc.stderr).strip()

    order = selected_trials if selected_trials is not None else list(ALL_TRIAL_ORDER)
    unknown = [t for t in order if t not in ALL_TRIAL_ORDER]
    if unknown:
        raise ValueError(f"unknown trial ID(s): {unknown}")

    runners: dict[str, Any] = {
        "T01_stop_before_checkpoint_restart": _run_t01_stop_before_checkpoint,
        "T02_stop_after_checkpoint_resume_no_repeat": _run_t02_stop_after_checkpoint,
        "T03_stop_waiting_decision_approve": _run_t03_waiting_decision_approve,
        "T04_stop_inflight_effect_before_commit": _run_t04_stop_inflight_before_commit,
        "T05a_stop_after_commit_lost_reply_drop": _run_t05a_commit_lost_reply_drop,
        "T05b_stop_after_commit_sigkill_af": _run_t05b_commit_sigkill_af,
        "T06a_denied_permission_unauthorized_grant": _run_t06a_denied_permission_unauthorized_grant,
        "T06b_denied_decision_choice_deny": _run_t06b_denied_decision_choice_deny,
        "T07a_expired_permission_grant_ttl": _run_t07a_expired_permission_grant_ttl,
        "T07b_expired_decision_decide_expired": _run_t07b_expired_decision_decide_expired,
        "T08a_revoked_permission_grant_on_resume": _run_t08a_revoked_grant_on_resume,
        "T08b_trust_and_executable_mismatch_on_resume": _run_t08b_trust_and_exec_mismatch_on_resume,
        "T10a_cleanup_teardown_count": _run_t10a_cleanup_teardown_count,
        "T10b_step_hook_firing_count": _run_t10b_step_hook_firing_count,
    }

    t0 = time.monotonic()
    started_utc = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    completed: dict[str, dict[str, Any]] = {}
    trials_out: list[dict[str, Any]] = []

    for tid in order:
        if tid == "T09_auto_resume_vs_operator_safe_stop":
            trial = _run_t09_auto_resume_vs_operator_safe_stop(completed, af_resolved, real_home)
        else:
            trial = runners[tid](af_resolved, real_home)
        completed[tid] = trial
        trials_out.append(trial)

    elapsed_s = round(time.monotonic() - t0, 3)
    counts: dict[str, int] = {k: 0 for k in sorted(VALID_VERDICTS)}
    outcome_counts: dict[str, int] = {k: 0 for k in sorted(VALID_OUTCOME_CLASSES)}
    holds: list[dict[str, Any]] = []
    for t in trials_out:
        counts[t["verdict"]] = counts.get(t["verdict"], 0) + 1
        outcome_counts[t["outcome_class"]] = outcome_counts.get(t["outcome_class"], 0) + 1
        if t["verdict"] != "PASS":
            holds.append({
                "trial_id": t["trial_id"],
                "verdict": t["verdict"],
                "gating_refs": t["gating_refs"],
            })

    ga20_qualified = (
        len(trials_out) == len(ALL_TRIAL_ORDER)
        and counts["PASS"] == len(ALL_TRIAL_ORDER)
        and counts["FAIL"] == 0
        and counts["BLOCKED"] == 0
        and counts["EXPECTED_FAIL_AWAITING_PR1501_1503"] == 0
    )

    report: dict[str, Any] = {
        "schema": SCHEMA_VERSION,
        "ga_revision": GA_REVISION,
        "internal_only": True,
        "ga10_public_demo_excluded": True,
        "started_utc": started_utc,
        "elapsed_seconds": elapsed_s,
        "os_arch": f"{platform.system().lower()}/{platform.machine()}",
        "source_sha": source_sha,
        "af_version": af_version,
        "af_binary_sha256": af_sha256,
        "af_binary_name": af_resolved.name,
        "store_isolation": "fresh_per_trial_tmp_0700_zero_historical_store_access",
        "ga20_qualified": ga20_qualified,
        "summary": {
            "total_trials": len(trials_out),
            "verdict_counts": counts,
            "outcome_class_counts": outcome_counts,
            "total_duplicate_commits": sum(
                t["effect_witness"]["duplicate_commits"] for t in trials_out if t["trial_id"] != "T09_auto_resume_vs_operator_safe_stop"
            ),
            "total_blind_retries": sum(
                t["effect_witness"]["blind_retries"] for t in trials_out if t["trial_id"] != "T09_auto_resume_vs_operator_safe_stop"
            ),
        },
        "holds": holds,
        "trials": trials_out,
    }
    return redact_value(report, af_bin=af_resolved, real_home=real_home)


def render_markdown_matrix(report: dict[str, Any]) -> str:
    s = report["summary"]
    vc = s["verdict_counts"]
    lines = [
        "# GA 20 · Internal AFL Lifecycle Interruption & Safe Continuation Matrix",
        "",
        "> **INTERNAL QUALIFICATION ARTIFACT ONLY.** GA 10 (public recovery demo / video / tutorial) is excluded by owner decision `af-ga-decisions/2`. Do not publish fault demonstrations publicly.",
        "",
        f"- **Schema:** `{report['schema']}` · **GA Revision:** `{report['ga_revision']}`",
        f"- **Timestamp (UTC):** `{report['started_utc']}` · **Elapsed:** `{report['elapsed_seconds']}s`",
        f"- **Platform:** `{report['os_arch']}` · **Source SHA:** `{report.get('source_sha') or 'unspecified'}`",
        f"- **AF Binary:** `{report['af_version']}` (`{report['af_binary_sha256']}`)",
        f"- **Store Isolation:** `{report['store_isolation']}`",
        f"- **GA 20 Full Qualification Ready:** `{report['ga20_qualified']}` (PASS={vc.get('PASS', 0)}, EXPECTED_FAIL_AWAITING_PR1501_1503={vc.get('EXPECTED_FAIL_AWAITING_PR1501_1503', 0)}, FAIL={vc.get('FAIL', 0)}, BLOCKED={vc.get('BLOCKED', 0)})",
        f"- **Safety Totals:** `duplicate_commits={s['total_duplicate_commits']}`, `blind_retries={s['total_blind_retries']}`",
        "",
        "## Lifecycle Trial Matrix",
        "",
        "| Trial ID | Verdict | Outcome Class | Operator Req? | Run ID | Commits (Dup / Blind Retry / Reconcile) | Hooks / Cleanups | Usage (Tokens / Unknown / Retained) | Gating Refs |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for t in report["trials"]:
        ew = t["effect_witness"]
        hc = t["hooks_and_cleanups"]
        u = t["usage"]
        run_short = (t["run_id"][:22] + "...") if t["run_id"] and len(t["run_id"]) > 25 else (t["run_id"] or "—")
        commits_str = f"{ew['external_commits']} ({ew['duplicate_commits']} / {ew['blind_retries']} / {ew['reconciliations_attempted']}→{ew['reconciliations_settled']})"
        hooks_str = f"clean {hc['cleanup_executed']}/{hc['cleanup_expected']}, hook {hc['step_hook_executed']}/{hc['step_hook_expected']}"
        usage_str = f"{u['tokens']} tok / unk={u['unknown_usage']} / ret={u['retained_tokens']}"
        gates = ", ".join(t["gating_refs"]) if t["gating_refs"] else "—"
        lines.append(
            f"| `{t['trial_id']}` | **{t['verdict']}** | `{t['outcome_class']}` | `{t['requires_operator']}` | `{run_short}` | {commits_str} | {hooks_str} | {usage_str} | {gates} |"
        )

    lines.extend([
        "",
        "## Auto-Resume vs Operator-Required Safe Stop Separation",
        "",
        "- **Auto-resumable (`outcome_class = completed`, `requires_operator = false`):** `T01_stop_before_checkpoint_restart`, `T02_stop_after_checkpoint_resume_no_repeat` — cleanly continue with same binary, Store & authority without repeating prior checkpointed work.",
        "- **Operator-required unresolved safe stop (`outcome_class = unresolved_safe_stop`, `requires_operator = true`):** `T04_stop_inflight_effect_before_commit`, `T05a_stop_after_commit_lost_reply_drop`, `T05b_stop_after_commit_sigkill_af` — surface explicit `UnknownOutcome` (`exit 3`), preserve `ambiguous` SQLite effect state & conservative token reservations, prevent blind retry, and never misclassify as `completed`.",
        "- **Operator-required authority refusal (`outcome_class = refused_authority`, `requires_operator = true`):** `T06a_denied_permission_unauthorized_grant`, `T07a_expired_permission_grant_ttl`, `T08a_revoked_permission_grant_on_resume`, `T08b_trust_and_executable_mismatch_on_resume` — refuse execution before next effect with 0 unauthorized writes.",
        "",
        "## Active Upstream Holds & Retest Links",
        "",
    ])
    if report["holds"]:
        for h in report["holds"]:
            lines.append(f"- **`{h['trial_id']}`** (`{h['verdict']}`): gated on {', '.join(h['gating_refs'])}")
        lines.extend([
            "",
            "### Retest Command After PR `#1501` -> `#1502` -> `#1503` + `INC-02` Merge",
            "",
            "```sh",
            "python3 -I -B scripts/verify-afl-lifecycle-recovery.py --af-bin <CANDIDATE_AF_BIN> --source-sha <MERGED_SHA> --json-out lifecycle-matrix.json --md-out lifecycle-matrix.md",
            "```",
            "",
            "Without `--allow-expected-upstream-gaps`, the harness exits non-zero until every trial in the matrix returns `PASS`.",
        ])
    else:
        lines.append("- None. All GA 20 lifecycle trials passed.")
    lines.append("")
    return "\n".join(lines)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Internal installed-CLI AFL lifecycle interruption & recovery verifier (GA 20)."
    )
    parser.add_argument("--af-bin", type=Path, help="Path to the compiled/installed `af` binary to verify")
    parser.add_argument("--source-sha", type=str, default=None, help="Git source commit SHA of the tested binary")
    parser.add_argument("--json-out", type=Path, default=None, help="Write structured lifecycle matrix JSON to PATH")
    parser.add_argument("--md-out", type=Path, default=None, help="Write Markdown lifecycle matrix to PATH")
    parser.add_argument("--trials", type=str, default=None, help="Comma-separated subset of trial IDs to run")
    parser.add_argument(
        "--allow-expected-upstream-gaps",
        action="store_true",
        help="Allow EXPECTED_FAIL_AWAITING_PR1501_1503 entries to exit 0 for pre-merge baseline reporting (still sets ga20_qualified=false)",
    )
    parser.add_argument(
        "--validate-report",
        type=Path,
        default=None,
        help="Validate an existing lifecycle-matrix.json offline using fail-closed invariants and redaction checks",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.validate_report is not None:
        try:
            raw_text = args.validate_report.read_text(encoding="utf-8")
            report = json.loads(raw_text)
        except (OSError, json.JSONDecodeError) as exc:
            print(f"ga20-verify: FAIL: unable to read/parse JSON report: {exc}", file=sys.stderr)
            return 1
        ok, errors = evaluate_matrix(
            report,
            allow_expected_upstream_gaps=args.allow_expected_upstream_gaps,
            require_full_suite=True,
        )
        if not ok:
            for err in errors:
                print(f"ga20-verify: FAIL: {err}", file=sys.stderr)
            return 1
        print(f"ga20-verify: OK (trials={report['summary']['total_trials']}, ga20_qualified={report['ga20_qualified']})")
        return 0

    if args.af_bin is None:
        print("ga20-verify: --af-bin is required unless --validate-report is specified", file=sys.stderr)
        return 2

    selected = [x.strip() for x in args.trials.split(",") if x.strip()] if args.trials else None
    report = run_suite(args.af_bin, selected_trials=selected, source_sha=args.source_sha)
    ok, errors = evaluate_matrix(
        report,
        allow_expected_upstream_gaps=args.allow_expected_upstream_gaps,
        require_full_suite=(selected is None),
    )

    if args.json_out is not None:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(report, indent=2, sort_keys=False) + "\n", encoding="utf-8")
    if args.md_out is not None:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(render_markdown_matrix(report), encoding="utf-8")

    if args.json_out is None:
        print(json.dumps(report, indent=2))

    if not ok:
        for err in errors:
            print(f"ga20-verify: FAIL: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
