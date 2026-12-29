#!/usr/bin/env python3
"""Deterministic two-host AFL recovery automation suite (GA 22).

Automates two-host AFL durability & recovery qualification aligned with:
- `crates/afl-engine/src/pool.rs` (remote worker HTTP protocol, Ed25519 signed
  leases and dispatch receipts, 12 GiB disk floor, launch.lock, reconcile endpoint)
- `crates/af/src/lang/lifecycle/provider.rs` (remote dispatch and reconciliation
  without blind replay)
- `crates/afl-engine/src/cluster/coordinator.rs` & `mvcc.rs` (dedicated fenced
  Etcd coordinator takeover, stale-writer fencing, post-commit revision-drift
  alarm, and projection recovery)

Hard boundaries:
- Strictly rejects single-host fallback (identical machine_id, boot_id, hostname,
  or allocation_id), Unix sockets (`unix://`), loopback (`127.0.0.1`, `localhost`,
  `::1`, `0.0.0.0`), example/SSH URIs (`ssh://`, `example.com`, etc.), missing
  pinned Ed25519 verifying keys, or unauthenticated/non-isolated transport.
- Live mode (`--mode live`) fails closed with exit code 2 (`BLOCKED`,
  `release_qualifying=false`) unless two distinct authorized hosts, pinned
  verifying keys, an approved capacity grant, and an executable live host driver
  are explicitly provided.
- Mock mode (`--mode mock`) exercises the full orchestration, cryptographic
  verification, failure matrix, clean-state reset, owned-fixture-only cleanup,
  and redaction scanner locally with `release_qualifying=false`.
- Internal qualification tooling only (for GA 28 and GA 32); no public demo.
"""

from __future__ import annotations

import argparse
import base64
from dataclasses import dataclass
import datetime as dt
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable
import urllib.parse

sys.dont_write_bytecode = True

EVIDENCE_SCHEMA = "af-two-host-recovery-evidence/1"
TOPOLOGY_SCHEMA = "af-two-host-recovery-topology/1"
REVISION = "GA-20261229.2"

# Aligned with `crates/afl-engine/src/pool.rs`.
MANDATORY_MIN_FREE_DISK_BYTES = 12 * 1024 * 1024 * 1024
REMOTE_LEASE_REQUEST_SCHEMA = "afl/remote-worker-lease@1"
REMOTE_LEASE_RESPONSE_SCHEMA = "afl/remote-worker-lease-grant@1"
REMOTE_LEASE_RELEASE_SCHEMA = "afl/remote-worker-lease-release@1"
REMOTE_DISPATCH_REQUEST_SCHEMA = "afl/remote-worker-dispatch@1"
REMOTE_DISPATCH_RESPONSE_SCHEMA = "afl/remote-worker-dispatch-result@1"

# Aligned with installed lifecycle & Etcd coordinator paths.
PROVIDER_RECONCILE_PATH = "crates/af/src/lang/lifecycle/provider.rs::reconcile_with_usage"
POOL_RECONCILE_PATH = "crates/afl-engine/src/pool.rs::reconcile_remote_pool_call"
ETCD_KEYSPACE_PREFIX = "/af/v2/"
ETCD_MVCC_GUARD_KEY = "/af/v2/cluster/mvcc_guard"
ETCD_DRIFT_ALARM_PREFIX = "AFL Etcd post-commit revision drift:"

ALLOWED_AUTH_MODES = frozenset({
    "wireguard_pinned_ed25519",
    "mtls_pinned_ed25519",
    "isolated_vlan_pinned_ed25519",
})
ALLOWED_INELIGIBLE_REASONS = frozenset({
    "PlacementLabelMismatch",
    "OsTargetMismatch",
    "WorkerFingerprintMismatch",
    "DiskFloorRefused",
    "WorkerNotReady",
    "CapacityExhausted",
    "ShmInsufficient",
})

EXIT_PASS = 0
EXIT_FAIL = 1
EXIT_BLOCKED = 2

HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
SHA256_PREF_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
SSH_SCP_STYLE_RE = re.compile(r"^[^/:\s]+@[^/:\s]+:")
DNS_LABEL_RE = re.compile(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")


def _is_exact_int(value: Any) -> bool:
    """Return True strictly for Python `int`, rejecting `bool` subclasses."""
    return type(value) is int


def _is_valid_usage(usage: Any) -> bool:
    return (
        isinstance(usage, dict)
        and set(usage.keys()) == {"cost_microusd", "tokens"}
        and _is_exact_int(usage["cost_microusd"])
        and _is_exact_int(usage["tokens"])
        and usage["cost_microusd"] >= 0
        and usage["tokens"] >= 0
    )

# ---------------------------------------------------------------------------
# Pure-Python RFC 8032 Ed25519 (stdlib-only, compatible with `ed25519_dalek`)
# ---------------------------------------------------------------------------

_ED_P = (1 << 255) - 19
_ED_L = (1 << 252) + 27742317777372353535851937790883648493
_ED_D = (-121665 * pow(121666, _ED_P - 2, _ED_P)) % _ED_P
_ED_I = pow(2, (_ED_P - 1) // 4, _ED_P)


def _ed_recover_x(y: int, sign: int) -> int:
    if y >= _ED_P:
        raise ValueError("Ed25519 y coordinate is not canonical")
    y2 = (y * y) % _ED_P
    u = (y2 - 1) % _ED_P
    v = (_ED_D * y2 + 1) % _ED_P
    x2 = (u * pow(v, _ED_P - 2, _ED_P)) % _ED_P
    if x2 == 0:
        if sign:
            raise ValueError("Ed25519 non-canonical zero x with sign bit set")
        return 0
    x = pow(x2, (_ED_P + 3) // 8, _ED_P)
    if (x * x - x2) % _ED_P != 0:
        x = (x * _ED_I) % _ED_P
    if (x * x - x2) % _ED_P != 0:
        raise ValueError("Ed25519 point does not lie on curve")
    if (x & 1) != sign:
        x = _ED_P - x
    return x


_ED_BY = (4 * pow(5, _ED_P - 2, _ED_P)) % _ED_P
_ED_BX = _ed_recover_x(_ED_BY, 0)
_ED_B = (_ED_BX, _ED_BY, 1, (_ED_BX * _ED_BY) % _ED_P)
_ED_ID = (0, 1, 1, 0)


def _ed_point_add(
    p1: tuple[int, int, int, int],
    p2: tuple[int, int, int, int],
) -> tuple[int, int, int, int]:
    x1, y1, z1, t1 = p1
    x2, y2, z2, t2 = p2
    a = ((y1 - x1) * (y2 - x2)) % _ED_P
    b = ((y1 + x1) * (y2 + x2)) % _ED_P
    c = (2 * _ED_D * t1 * t2) % _ED_P
    d = (2 * z1 * z2) % _ED_P
    e = (b - a) % _ED_P
    f = (d - c) % _ED_P
    g = (d + c) % _ED_P
    h = (b + a) % _ED_P
    return (
        (e * f) % _ED_P,
        (g * h) % _ED_P,
        (f * g) % _ED_P,
        (e * h) % _ED_P,
    )


def _ed_point_mul(s: int, pt: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
    q = _ED_ID
    r = pt
    while s > 0:
        if s & 1:
            q = _ed_point_add(q, r)
        r = _ed_point_add(r, r)
        s >>= 1
    return q


def _ed_point_equal(
    p1: tuple[int, int, int, int],
    p2: tuple[int, int, int, int],
) -> bool:
    x1, y1, z1, _ = p1
    x2, y2, z2, _ = p2
    return ((x1 * z2 - x2 * z1) % _ED_P == 0) and ((y1 * z2 - y2 * z1) % _ED_P == 0)


def _ed_point_encode(pt: tuple[int, int, int, int]) -> bytes:
    x, y, z, _ = pt
    z_inv = pow(z, _ED_P - 2, _ED_P)
    nx = (x * z_inv) % _ED_P
    ny = (y * z_inv) % _ED_P
    return (ny | ((nx & 1) << 255)).to_bytes(32, "little")


def _ed_point_decode(encoded: bytes) -> tuple[int, int, int, int]:
    if len(encoded) != 32:
        raise ValueError("Ed25519 point encoding must be 32 bytes")
    y = int.from_bytes(encoded, "little") & ((1 << 255) - 1)
    sign = (encoded[31] >> 7) & 1
    x = _ed_recover_x(y, sign)
    return (x, y, 1, (x * y) % _ED_P)


def _ed_expand_seed(seed: bytes) -> tuple[int, bytes]:
    if len(seed) != 32:
        raise ValueError("Ed25519 seed must be 32 bytes")
    digest = hashlib.sha512(seed).digest()
    scalar = int.from_bytes(digest[:32], "little")
    scalar &= (1 << 254) - 8
    scalar |= 1 << 254
    return scalar, digest[32:]


def ed25519_public_key_from_seed(seed: bytes) -> bytes:
    """Derive a 32-byte RFC 8032 Ed25519 public key from a 32-byte seed."""
    scalar, _ = _ed_expand_seed(seed)
    return _ed_point_encode(_ed_point_mul(scalar, _ED_B))


def ed25519_sign(seed: bytes, message: bytes) -> bytes:
    """Produce a deterministic 64-byte RFC 8032 Ed25519 signature."""
    scalar, prefix = _ed_expand_seed(seed)
    pub = _ed_point_encode(_ed_point_mul(scalar, _ED_B))
    r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % _ED_L
    r_enc = _ed_point_encode(_ed_point_mul(r, _ED_B))
    k = int.from_bytes(hashlib.sha512(r_enc + pub + message).digest(), "little") % _ED_L
    s = (r + k * scalar) % _ED_L
    return r_enc + s.to_bytes(32, "little")


def ed25519_verify(public_key: bytes, message: bytes, signature: bytes) -> bool:
    """Verify a 64-byte RFC 8032 Ed25519 signature against a 32-byte public key."""
    if len(public_key) != 32 or len(signature) != 64:
        return False
    try:
        a_pt = _ed_point_decode(public_key)
        r_pt = _ed_point_decode(signature[:32])
    except ValueError:
        return False
    s = int.from_bytes(signature[32:], "little")
    if s >= _ED_L:
        return False
    k = int.from_bytes(
        hashlib.sha512(signature[:32] + public_key + message).digest(),
        "little",
    ) % _ED_L
    lhs = _ed_point_mul(s, _ED_B)
    rhs = _ed_point_add(r_pt, _ed_point_mul(k, a_pt))
    return _ed_point_equal(lhs, rhs)


def decode_verifying_key_b64(encoded: str) -> bytes:
    """Decode and curve-validate a base64-encoded 32-byte Ed25519 verifying key."""
    if not isinstance(encoded, str) or not encoded.strip():
        raise ValueError("verifying key must be a non-empty base64 string")
    try:
        raw = base64.b64decode(encoded.strip().encode("ascii"), validate=True)
    except Exception as exc:
        raise ValueError(f"invalid base64 verifying key: {exc}") from None
    if len(raw) != 32:
        raise ValueError("Ed25519 verifying key must decode to 32 bytes")
    _ed_point_decode(raw)
    return raw


def encode_b64(raw: bytes) -> str:
    return base64.b64encode(raw).decode("ascii")


# ---------------------------------------------------------------------------
# AFL pool.rs canonical JSON & signed worker receipt verification
# ---------------------------------------------------------------------------


def canonical_json_bytes(value: Any) -> bytes:
    """Match `af_contracts::canonical_json::canonicalize` for JSON values."""
    return json.dumps(
        value,
        ensure_ascii=False,
        sort_keys=True,
        separators=(",", ":"),
        allow_nan=False,
    ).encode("utf-8")


def sha256_prefixed(raw: bytes) -> str:
    return "sha256:" + hashlib.sha256(raw).hexdigest()


def sha256_text(text: str) -> str:
    return sha256_prefixed(text.encode("utf-8"))


def compute_result_digest(result: Any) -> str:
    """Match `crates/afl-engine/src/pool.rs::compute_result_digest`."""
    return sha256_prefixed(canonical_json_bytes(result))


def lease_grant_signing_preimage(
    *,
    lease_id: str,
    pool_id: str,
    worker_fingerprint: str,
    required_lanes: int,
    expires_in_ms: int,
) -> bytes:
    """Match `crates/afl-engine/src/pool.rs::lease_grant_signing_preimage`."""
    canonical = canonical_json_bytes({
        "lease_id": lease_id,
        "pool_id": pool_id,
        "worker_fingerprint": worker_fingerprint,
        "required_lanes": required_lanes,
        "expires_in_ms": expires_in_ms,
    })
    return REMOTE_LEASE_RESPONSE_SCHEMA.encode("utf-8") + b"\x00" + canonical


def dispatch_result_signing_preimage(
    *,
    worker_fingerprint: str,
    adapter_digest: str,
    idempotency_key: str,
    result_digest: str,
    usage: dict[str, int] | None,
    failed_error: str | None = None,
) -> bytes:
    """Match `crates/afl-engine/src/pool.rs::dispatch_result_signing_preimage`."""
    payload: dict[str, Any] = {
        "worker_fingerprint": worker_fingerprint,
        "adapter_digest": adapter_digest,
        "idempotency_key": idempotency_key,
        "result_digest": result_digest,
        "usage": usage,
    }
    if failed_error is not None:
        payload["failed_error"] = failed_error
    canonical = canonical_json_bytes(payload)
    return REMOTE_DISPATCH_RESPONSE_SCHEMA.encode("utf-8") + b"\x00" + canonical


def sign_lease_grant(
    *,
    seed: bytes,
    lease_id: str,
    pool_id: str,
    worker_fingerprint: str,
    required_lanes: int,
    expires_in_ms: int,
) -> dict[str, Any]:
    preimage = lease_grant_signing_preimage(
        lease_id=lease_id,
        pool_id=pool_id,
        worker_fingerprint=worker_fingerprint,
        required_lanes=required_lanes,
        expires_in_ms=expires_in_ms,
    )
    sig = ed25519_sign(seed, preimage)
    return {
        "schema": REMOTE_LEASE_RESPONSE_SCHEMA,
        "lease_id": lease_id,
        "pool_id": pool_id,
        "worker_fingerprint": worker_fingerprint,
        "required_lanes": required_lanes,
        "expires_in_ms": expires_in_ms,
        "signature": encode_b64(sig),
    }


def sign_dispatch_result(
    *,
    seed: bytes,
    worker_fingerprint: str,
    adapter_digest: str,
    idempotency_key: str,
    result: Any,
    usage: dict[str, int] | None,
    failed_error: str | None = None,
) -> dict[str, Any]:
    result_digest = compute_result_digest(result)
    preimage = dispatch_result_signing_preimage(
        worker_fingerprint=worker_fingerprint,
        adapter_digest=adapter_digest,
        idempotency_key=idempotency_key,
        result_digest=result_digest,
        usage=usage,
        failed_error=failed_error,
    )
    sig = ed25519_sign(seed, preimage)
    doc: dict[str, Any] = {
        "schema": REMOTE_DISPATCH_RESPONSE_SCHEMA,
        "worker_fingerprint": worker_fingerprint,
        "adapter_digest": adapter_digest,
        "idempotency_key": idempotency_key,
        "result_digest": result_digest,
        "result": result,
        "usage": usage,
        "signature": encode_b64(sig),
    }
    if failed_error is not None:
        doc["failed_error"] = failed_error
    return doc


def verify_lease_grant_receipt(
    receipt: Any,
    *,
    expected_pool_id: str,
    expected_worker_fingerprint: str,
    pinned_verifying_key_b64: str,
) -> list[str]:
    """Return list of verification error strings (empty means cryptographically valid)."""
    errors: list[str] = []
    if not isinstance(receipt, dict):
        return ["lease_receipt_missing_or_not_object"]
    if receipt.get("schema") != REMOTE_LEASE_RESPONSE_SCHEMA:
        errors.append(f"lease_receipt_schema_mismatch:{receipt.get('schema')!r}")
    if receipt.get("pool_id") != expected_pool_id:
        errors.append("lease_receipt_pool_id_mismatch")
    if receipt.get("worker_fingerprint") != expected_worker_fingerprint:
        errors.append("lease_receipt_worker_fingerprint_mismatch")
    lease_id = receipt.get("lease_id")
    required_lanes = receipt.get("required_lanes")
    expires_in_ms = receipt.get("expires_in_ms")
    sig_b64 = receipt.get("signature")
    if not isinstance(lease_id, str) or not lease_id:
        errors.append("lease_receipt_missing_lease_id")
    if type(required_lanes) is not int or required_lanes < 1:
        errors.append("lease_receipt_invalid_required_lanes")
    if type(expires_in_ms) is not int or expires_in_ms < 1:
        errors.append("lease_receipt_invalid_expires_in_ms")
    if not isinstance(sig_b64, str) or not sig_b64.strip():
        errors.append("lease_receipt_missing_signature")
    if errors:
        return errors
    try:
        pub = decode_verifying_key_b64(pinned_verifying_key_b64)
        sig = base64.b64decode(sig_b64.strip().encode("ascii"), validate=True)
    except Exception:
        return ["lease_receipt_invalid_signature_encoding"]
    preimage = lease_grant_signing_preimage(
        lease_id=lease_id,
        pool_id=expected_pool_id,
        worker_fingerprint=expected_worker_fingerprint,
        required_lanes=required_lanes,
        expires_in_ms=expires_in_ms,
    )
    if not ed25519_verify(pub, preimage, sig):
        errors.append("lease_receipt_signature_invalid")
    return errors


def verify_dispatch_result_receipt(
    receipt: Any,
    *,
    expected_worker_fingerprint: str,
    expected_adapter_digest: str,
    expected_idempotency_key: str,
    pinned_verifying_key_b64: str,
    allow_failed_error: bool = False,
    require_usage: bool = True,
) -> list[str]:
    """Verify `afl/remote-worker-dispatch-result@1` matching `pool.rs::verify_dispatch_response`."""
    errors: list[str] = []
    if not isinstance(receipt, dict):
        return ["dispatch_receipt_missing_or_not_object"]
    if receipt.get("schema") != REMOTE_DISPATCH_RESPONSE_SCHEMA:
        errors.append(f"dispatch_receipt_schema_mismatch:{receipt.get('schema')!r}")
    if receipt.get("worker_fingerprint") != expected_worker_fingerprint:
        errors.append("dispatch_receipt_worker_fingerprint_mismatch")
    if receipt.get("adapter_digest") != expected_adapter_digest:
        errors.append("dispatch_receipt_adapter_digest_mismatch")
    if receipt.get("idempotency_key") != expected_idempotency_key:
        errors.append("dispatch_receipt_idempotency_key_mismatch")
    if "result" not in receipt:
        errors.append("dispatch_receipt_missing_result")
    result_digest = receipt.get("result_digest")
    if not isinstance(result_digest, str) or not SHA256_PREF_RE.fullmatch(result_digest):
        errors.append("dispatch_receipt_invalid_result_digest")
    elif "result" in receipt:
        computed = compute_result_digest(receipt["result"])
        if result_digest != computed:
            errors.append("dispatch_receipt_result_digest_mismatch")
    usage = receipt.get("usage")
    if usage is None:
        if require_usage:
            errors.append("dispatch_receipt_missing_usage")
    elif not _is_valid_usage(usage):
        errors.append("dispatch_receipt_invalid_usage")
    failed_error = receipt.get("failed_error")
    if failed_error is not None:
        if not isinstance(failed_error, str):
            errors.append("dispatch_receipt_invalid_failed_error")
        elif not allow_failed_error:
            errors.append("dispatch_receipt_unexpected_failed_error")
    sig_b64 = receipt.get("signature")
    if not isinstance(sig_b64, str) or not sig_b64.strip():
        errors.append("dispatch_receipt_missing_signature")
    if errors:
        return errors
    try:
        pub = decode_verifying_key_b64(pinned_verifying_key_b64)
        sig = base64.b64decode(sig_b64.strip().encode("ascii"), validate=True)
    except Exception:
        return ["dispatch_receipt_invalid_signature_encoding"]
    preimage = dispatch_result_signing_preimage(
        worker_fingerprint=expected_worker_fingerprint,
        adapter_digest=expected_adapter_digest,
        idempotency_key=expected_idempotency_key,
        result_digest=result_digest,
        usage=usage,
        failed_error=failed_error,
    )
    if not ed25519_verify(pub, preimage, sig):
        errors.append("dispatch_receipt_signature_invalid")
    return errors


# ---------------------------------------------------------------------------
# Distinct two-host topology & transport validation
# ---------------------------------------------------------------------------


def _is_example_domain(host: str) -> bool:
    normalized = host.lower().rstrip(".")
    if normalized in {"example.com", "example.org", "example.net"}:
        return True
    return normalized.endswith((
        ".example.com",
        ".example.org",
        ".example.net",
        ".example",
        ".invalid",
    ))


def _is_loopback_hostname(host: str) -> bool:
    normalized = host.lower().rstrip(".")
    return (
        normalized == "localhost"
        or normalized.startswith("localhost.")
        or normalized.endswith(".localhost")
    )


def _canonicalize_host(host: str) -> str:
    """Canonicalize an IP (unwrapping IPv4-mapped IPv6) or lowercase DNS hostname."""
    cleaned = host.strip().lower().rstrip(".")
    if not cleaned:
        return ""
    try:
        ip = ipaddress.ip_address(cleaned)
    except ValueError:
        return cleaned
    if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None:
        return str(ip.ipv4_mapped)
    return str(ip)


def _is_valid_dns_hostname(host: str) -> bool:
    if not host or len(host) > 253 or ".." in host:
        return False
    labels = host.split(".")
    if not all(DNS_LABEL_RE.fullmatch(label) for label in labels):
        return False
    # Reject numeric-only or hex-prefixed final labels (ambiguous IPv4 literals).
    tld = labels[-1]
    if tld.isdigit() or tld.startswith("0x"):
        return False
    return True


def validate_remote_http_endpoint(
    raw_endpoint: Any,
    *,
    field_name: str = "worker.endpoint",
    allowed_schemes: frozenset[str] = frozenset({"http"}),
) -> tuple[dict[str, Any] | None, list[str]]:
    """Strictly validate a non-loopback HTTP endpoint for two-host qualification.

    Explicitly rejects Unix sockets (`unix://`, `unix:`), SSH URIs (`ssh://`,
    `user@host:`), unsupported schemes (`https://` for `worker.endpoint`, matching
    `crates/afl-engine/src/pool.rs:1463-1550`), loopback (`127.0.0.1`, `localhost`,
    `::1`, `::ffff:127.0.0.1`), non-canonical IPv4 literals (`127.1`, `2130706433`,
    `0x7f000001`, `0177.0.0.1`), link-local (`169.254.0.0/16`, `fe80::/10`),
    unspecified addresses (`0.0.0.0`, `::`), example domains (`example.com`),
    embedded credentials, and missing explicit ports.
    """
    violations: list[str] = []
    if not isinstance(raw_endpoint, str) or not raw_endpoint:
        return None, [f"{field_name}:missing_endpoint"]
    if any(ord(ch) < 32 or ord(ch) == 127 or ch.isspace() for ch in raw_endpoint):
        return None, [f"{field_name}:endpoint_invalid_characters"]

    lower = raw_endpoint.lower()
    if lower.startswith("unix://") or lower.startswith("unix:"):
        return None, [f"{field_name}:unix_socket_endpoint_forbidden"]
    if (
        lower.startswith(("ssh://", "ssh:", "scp://", "sftp://"))
        or SSH_SCP_STYLE_RE.match(raw_endpoint)
    ):
        return None, [f"{field_name}:ssh_uri_endpoint_forbidden"]

    parsed = urllib.parse.urlsplit(raw_endpoint)
    if parsed.scheme not in allowed_schemes:
        return None, [f"{field_name}:unsupported_transport_scheme:{parsed.scheme or 'none'}"]
    if parsed.username is not None or parsed.password is not None or "@" in parsed.netloc:
        violations.append(f"{field_name}:endpoint_credentials_forbidden")
    if parsed.query or parsed.fragment:
        violations.append(f"{field_name}:endpoint_query_or_fragment_forbidden")

    host = parsed.hostname
    if not host:
        violations.append(f"{field_name}:endpoint_missing_host")
        return None, violations
    if "%" in host:
        violations.append(f"{field_name}:endpoint_zone_id_forbidden")

    # Require explicit port to match `crates/afl-engine/src/pool.rs`.
    netloc_no_creds = parsed.netloc.rsplit("@", 1)[-1]
    has_explicit_port = (
        ("]:" in netloc_no_creds) if netloc_no_creds.startswith("[") else (":" in netloc_no_creds)
    )
    try:
        port = parsed.port
    except ValueError:
        port = None
    if not has_explicit_port or port is None or not (1 <= port <= 65535):
        violations.append(f"{field_name}:endpoint_port_required")

    norm_host = host.lower().rstrip(".")
    canonical_host = norm_host
    if _is_loopback_hostname(norm_host):
        violations.append(f"{field_name}:loopback_endpoint_forbidden")
    elif _is_example_domain(norm_host):
        violations.append(f"{field_name}:example_uri_forbidden")
    else:
        try:
            ip = ipaddress.ip_address(norm_host)
        except ValueError:
            ip = None
        if ip is not None:
            canonical_ip = (
                ip.ipv4_mapped
                if isinstance(ip, ipaddress.IPv6Address) and ip.ipv4_mapped is not None
                else ip
            )
            canonical_host = str(canonical_ip)
            if canonical_ip.is_loopback:
                violations.append(f"{field_name}:loopback_endpoint_forbidden")
            elif canonical_ip.is_unspecified:
                violations.append(f"{field_name}:unspecified_endpoint_forbidden")
            elif canonical_ip.is_link_local:
                violations.append(f"{field_name}:link_local_endpoint_forbidden")
            elif canonical_ip.is_multicast:
                violations.append(f"{field_name}:multicast_endpoint_forbidden")
        else:
            # Catch non-canonical IPv4 literals (127.1, 2130706433, 0x7f000001, 0177.0.0.1).
            aton_ip = None
            try:
                aton_ip = ipaddress.IPv4Address(socket.inet_aton(norm_host))
            except OSError:
                aton_ip = None
            if aton_ip is not None:
                violations.append(f"{field_name}:non_canonical_ip_literal_forbidden")
                if aton_ip.is_loopback:
                    violations.append(f"{field_name}:loopback_endpoint_forbidden")
                elif aton_ip.is_unspecified:
                    violations.append(f"{field_name}:unspecified_endpoint_forbidden")
                elif aton_ip.is_link_local:
                    violations.append(f"{field_name}:link_local_endpoint_forbidden")
            elif not _is_valid_dns_hostname(norm_host):
                violations.append(f"{field_name}:invalid_endpoint_hostname")

    if violations:
        return None, violations
    return {
        "scheme": parsed.scheme,
        "host": canonical_host,
        "port": port,
        "base_path": parsed.path.rstrip("/"),
    }, []


def _validate_host_identity(host: Any, role: str) -> list[str]:
    violations: list[str] = []
    if not isinstance(host, dict):
        return [f"{role}:missing_host_descriptor"]
    for req_key in ("host_id", "hostname", "machine_id", "boot_id", "os", "arch", "af_version"):
        val = host.get(req_key)
        if not isinstance(val, str) or not val.strip():
            violations.append(f"{role}:missing_{req_key}")
    hostname = host.get("hostname", "")
    if isinstance(hostname, str) and hostname.strip():
        if _is_loopback_hostname(hostname.strip()):
            violations.append(f"{role}:loopback_hostname_forbidden")
        if _is_example_domain(hostname.strip()):
            violations.append(f"{role}:example_hostname_forbidden")
    bin_sha = host.get("af_binary_sha256")
    if not isinstance(bin_sha, str) or not HEX64_RE.fullmatch(bin_sha):
        violations.append(f"{role}:invalid_af_binary_sha256")
    free_disk = host.get("free_disk_bytes")
    if not _is_exact_int(free_disk) or free_disk < MANDATORY_MIN_FREE_DISK_BYTES:
        violations.append(f"{role}:disk_floor_refused")
    return violations


def validate_two_host_topology(topology: Any) -> tuple[bool, list[str], dict[str, Any]]:
    """Validate distinct two-host topology, transport, pinned keys, and Etcd scoping."""
    violations: list[str] = []
    if not isinstance(topology, dict):
        return False, ["topology_not_object"], {}
    if topology.get("schema") != TOPOLOGY_SCHEMA:
        violations.append(f"topology_schema_mismatch:{topology.get('schema')!r}")

    coord = topology.get("coordinator")
    worker = topology.get("worker")
    pool = topology.get("pool")
    transport = topology.get("transport")
    runtime = topology.get("runtime")
    witness = topology.get("witness")
    has_etcd = "etcd" in topology and topology["etcd"] is not None
    etcd = topology["etcd"] if has_etcd else {"advertised": False}

    violations.extend(_validate_host_identity(coord, "coordinator"))
    violations.extend(_validate_host_identity(worker, "worker"))

    if isinstance(coord, dict) and isinstance(worker, dict):
        c_mid = str(coord.get("machine_id", "")).strip().lower()
        w_mid = str(worker.get("machine_id", "")).strip().lower()
        if c_mid and w_mid and c_mid == w_mid:
            violations.append("single_host_fallback:identical_machine_id")

        c_bid = str(coord.get("boot_id", "")).strip().lower()
        w_bid = str(worker.get("boot_id", "")).strip().lower()
        if c_bid and w_bid and c_bid == w_bid:
            violations.append("single_host_fallback:identical_boot_id")

        c_hn = str(coord.get("hostname", "")).strip().lower().rstrip(".")
        w_hn = str(worker.get("hostname", "")).strip().lower().rstrip(".")
        if c_hn and w_hn and c_hn == w_hn:
            violations.append("single_host_fallback:identical_hostname")

        c_hid = str(coord.get("host_id", "")).strip()
        w_hid = str(worker.get("host_id", "")).strip()
        if c_hid and w_hid and c_hid == w_hid:
            violations.append("single_host_fallback:identical_host_id")

    parsed_endpoint, ep_violations = validate_remote_http_endpoint(
        worker.get("endpoint") if isinstance(worker, dict) else None,
        field_name="worker.endpoint",
        allowed_schemes=frozenset({"http"}),
    )
    violations.extend(ep_violations)

    if parsed_endpoint and isinstance(coord, dict):
        coord_addr = _canonicalize_host(str(coord.get("address", "")))
        coord_hn = _canonicalize_host(str(coord.get("hostname", "")))
        if parsed_endpoint["host"] in {coord_addr, coord_hn} and parsed_endpoint["host"]:
            violations.append("single_host_fallback:endpoint_aliases_coordinator")

    # Pool contract (`crates/afl-engine/src/pool.rs`).
    if not isinstance(pool, dict):
        violations.append("pool:missing_pool_config")
    else:
        if not isinstance(pool.get("pool_id"), str) or not pool["pool_id"].strip():
            violations.append("pool:missing_pool_id")
        if pool.get("dispatch_mode") != "remote":
            violations.append("pool:local_dispatch_fallback_forbidden")
        if pool.get("require_launch_lock") is not True:
            violations.append("pool:launch_lock_must_be_true")
        max_lanes = pool.get("max_lanes")
        if not _is_exact_int(max_lanes) or max_lanes < 1:
            violations.append("pool:invalid_max_lanes")
        os_targets = pool.get("os_targets")
        if not isinstance(os_targets, list) or not os_targets:
            violations.append("pool:missing_os_targets")
        elif isinstance(worker, dict) and worker.get("os") not in os_targets:
            violations.append("pool:worker_os_not_in_os_targets")
        min_disk = pool.get("min_free_disk_bytes")
        if not _is_exact_int(min_disk) or min_disk < MANDATORY_MIN_FREE_DISK_BYTES:
            violations.append("pool:min_free_disk_below_mandatory_12gib")
        pool_fp = pool.get("worker_fingerprint")
        worker_fp = worker.get("worker_fingerprint") if isinstance(worker, dict) else None
        if not isinstance(pool_fp, str) or not pool_fp.strip():
            violations.append("pool:missing_worker_fingerprint")
        elif not isinstance(worker_fp, str) or worker_fp != pool_fp:
            violations.append("pool:worker_fingerprint_mismatch")
        pool_ep = pool.get("endpoint")
        if isinstance(worker, dict) and pool_ep != worker.get("endpoint"):
            violations.append("pool:endpoint_mismatch_with_worker")
        pool_vk = pool.get("worker_verifying_key")
        worker_vk = worker.get("verifying_key") if isinstance(worker, dict) else None
        if not isinstance(pool_vk, str) or not pool_vk.strip():
            violations.append("pool:missing_pinned_worker_verifying_key")
        elif not isinstance(worker_vk, str) or worker_vk.strip() != pool_vk.strip():
            violations.append("pool:worker_verifying_key_mismatch")
        else:
            try:
                decode_verifying_key_b64(pool_vk)
            except ValueError as exc:
                violations.append(f"pool:invalid_worker_verifying_key:{exc}")

    # Authenticated isolated transport contract.
    if not isinstance(transport, dict):
        violations.append("transport:missing_transport_config")
    else:
        if transport.get("isolated_network") is not True:
            violations.append("transport:isolated_network_required")
        if transport.get("authenticated") is not True:
            violations.append("transport:authenticated_transport_required")
        if transport.get("auth_mode") not in ALLOWED_AUTH_MODES:
            violations.append(f"transport:unsupported_auth_mode:{transport.get('auth_mode')!r}")

    # Pinned runtime parity.
    if not isinstance(runtime, dict):
        violations.append("runtime:missing_runtime_pin")
    else:
        pin_ver = runtime.get("af_version")
        if not isinstance(pin_ver, str) or not pin_ver.strip():
            violations.append("runtime:missing_af_version")
        pinned_digests = runtime.get("pinned_digests")
        single_digest = runtime.get("af_binary_sha256")
        if isinstance(coord, dict) and isinstance(worker, dict):
            if isinstance(pin_ver, str) and pin_ver.strip():
                if coord.get("af_version") != pin_ver:
                    violations.append("runtime:coordinator_version_mismatch")
                if worker.get("af_version") != pin_ver:
                    violations.append("runtime:worker_version_mismatch")
            for role_name, node in (("coordinator", coord), ("worker", worker)):
                os_arch = f"{node.get('os', '')}-{node.get('arch', '')}"
                expected_sha = (
                    pinned_digests.get(os_arch)
                    if isinstance(pinned_digests, dict)
                    else single_digest
                )
                if not isinstance(expected_sha, str) or not HEX64_RE.fullmatch(expected_sha):
                    violations.append(f"runtime:missing_pinned_digest_for_{role_name}")
                elif node.get("af_binary_sha256") != expected_sha:
                    violations.append(f"runtime:{role_name}_binary_digest_mismatch")

    # Disposable independent effect witness.
    if not isinstance(witness, dict):
        violations.append("witness:missing_witness_config")
    else:
        if not isinstance(witness.get("witness_id"), str) or not witness["witness_id"].strip():
            violations.append("witness:missing_witness_id")
        if witness.get("independent_ledger") is not True:
            violations.append("witness:independent_ledger_required")
        if not isinstance(witness.get("owned_prefix"), str) or not witness["owned_prefix"].strip():
            violations.append("witness:missing_owned_prefix")

    # Optional dedicated/fenced Etcd coordination validation (AGENTS.md #1375).
    etcd_status = "excluded_not_advertised"
    if not isinstance(etcd, dict):
        violations.append("etcd:invalid_etcd_config")
        etcd_status = "invalid_config"
    elif type(etcd.get("advertised")) is not bool:
        violations.append("etcd:advertised_must_be_boolean")
        etcd_status = "invalid_config"
    elif etcd["advertised"] is True:
        etcd_violations: list[str] = []
        if etcd.get("dedicated_cluster") is not True:
            etcd_violations.append("etcd:unqualified_shared_cluster_forbidden")
        if etcd.get("fenced_keyspace") is not True:
            etcd_violations.append("etcd:unfenced_keyspace_forbidden")
        if etcd.get("keyspace_prefix") != ETCD_KEYSPACE_PREFIX:
            etcd_violations.append("etcd:invalid_keyspace_prefix")
        endpoints = etcd.get("endpoints")
        if not isinstance(endpoints, list) or not endpoints:
            etcd_violations.append("etcd:missing_endpoints")
        else:
            for idx, ep in enumerate(endpoints):
                _, ev = validate_remote_http_endpoint(
                    ep,
                    field_name=f"etcd.endpoints[{idx}]",
                    allowed_schemes=frozenset({"http", "https"}),
                )
                etcd_violations.extend(ev)
        violations.extend(etcd_violations)
        etcd_status = "advertised_dedicated_fenced" if not etcd_violations else "advertised_unqualified"

    summary = _build_redacted_topology_summary(topology, parsed_endpoint, etcd_status, not violations)
    return (len(violations) == 0), violations, summary


def _build_redacted_topology_summary(
    topology: dict[str, Any],
    parsed_endpoint: dict[str, Any] | None,
    etcd_status: str,
    valid: bool,
) -> dict[str, Any]:
    coord = topology.get("coordinator") if isinstance(topology.get("coordinator"), dict) else {}
    worker = topology.get("worker") if isinstance(topology.get("worker"), dict) else {}
    pool = topology.get("pool") if isinstance(topology.get("pool"), dict) else {}
    transport = topology.get("transport") if isinstance(topology.get("transport"), dict) else {}
    c_mid = str(coord.get("machine_id", "")).strip().lower()
    w_mid = str(worker.get("machine_id", "")).strip().lower()
    c_bid = str(coord.get("boot_id", "")).strip().lower()
    w_bid = str(worker.get("boot_id", "")).strip().lower()
    pool_vk = str(pool.get("worker_verifying_key", "")).strip()
    return {
        "topology_valid": valid,
        "distinct_machines_verified": bool(c_mid and w_mid and c_mid != w_mid),
        "distinct_boot_ids_verified": bool(c_bid and w_bid and c_bid != w_bid),
        "coordinator_machine_id_sha256": sha256_text(c_mid) if c_mid else None,
        "worker_machine_id_sha256": sha256_text(w_mid) if w_mid else None,
        "coordinator_boot_id_sha256": sha256_text(c_bid) if c_bid else None,
        "worker_boot_id_sha256": sha256_text(w_bid) if w_bid else None,
        "coordinator_os_arch": f"{coord.get('os', 'unknown')}-{coord.get('arch', 'unknown')}",
        "worker_os_arch": f"{worker.get('os', 'unknown')}-{worker.get('arch', 'unknown')}",
        "pool_id": pool.get("pool_id"),
        "worker_fingerprint": pool.get("worker_fingerprint"),
        "dispatch_mode": pool.get("dispatch_mode"),
        "transport_scheme": parsed_endpoint["scheme"] if parsed_endpoint else None,
        "transport_port": parsed_endpoint["port"] if parsed_endpoint else None,
        "transport_host_sha256": (
            sha256_text(parsed_endpoint["host"]) if parsed_endpoint else None
        ),
        "transport_auth_mode": transport.get("auth_mode"),
        "isolated_network": transport.get("isolated_network") is True,
        "authenticated_transport": transport.get("authenticated") is True,
        "worker_verifying_key": pool_vk if pool_vk else None,
        "pinned_worker_key_sha256": sha256_text(pool_vk) if pool_vk else None,
        "etcd_status": etcd_status,
    }


def validate_live_admission(
    topology: dict[str, Any] | None,
    driver_path: Path | None,
) -> list[str]:
    """Fail-closed admission check for `--mode live`.

    Returns a non-empty list of blockers whenever live execution lacks explicit
    authorization, host identities, pinned keys, an approved capacity grant, or
    an executable live driver. Note: when both authorized hosts supply non-empty
    identical machine IDs, admission lets `validate_two_host_topology` run so the
    single-host fallback deterministically fails (`FAIL`, exit 1) per `briefs/22.md`.
    """
    blockers: list[str] = []
    if topology is None:
        return [
            "live_mode_missing_topology: provide --topology pointing to two distinct authorized hosts",
            "live_mode_missing_capacity_grant: live two-host VM execution belongs to GA 28 under approved test capacity",
            "live_mode_missing_live_driver: provide executable --driver for authorized host control",
        ]

    grant = topology.get("capacity_grant")
    if not isinstance(grant, dict):
        blockers.append("live_mode_missing_capacity_grant")
    else:
        if grant.get("status") != "approved":
            blockers.append(f"live_mode_capacity_grant_not_approved:{grant.get('status')!r}")
        for key in ("grant_id", "approved_by", "approved_utc", "scope"):
            if not isinstance(grant.get(key), str) or not grant[key].strip():
                blockers.append(f"live_mode_capacity_grant_missing_{key}")
        max_cost = grant.get("max_cost_usd")
        if not isinstance(max_cost, (int, float)) or isinstance(max_cost, bool) or max_cost < 0:
            blockers.append("live_mode_capacity_grant_invalid_max_cost_usd")

    coord = topology.get("coordinator") if isinstance(topology.get("coordinator"), dict) else {}
    worker = topology.get("worker") if isinstance(topology.get("worker"), dict) else {}
    pool = topology.get("pool") if isinstance(topology.get("pool"), dict) else {}

    if coord.get("authorized") is not True:
        blockers.append("live_mode_coordinator_host_not_authorized")
    if worker.get("authorized") is not True:
        blockers.append("live_mode_worker_host_not_authorized")

    c_mid = str(coord.get("machine_id", "")).strip().lower()
    w_mid = str(worker.get("machine_id", "")).strip().lower()
    if not c_mid or not w_mid:
        blockers.append("live_mode_missing_host_machine_ids")

    pool_vk = pool.get("worker_verifying_key")
    worker_vk = worker.get("verifying_key")
    if not isinstance(pool_vk, str) or not pool_vk.strip() or not isinstance(worker_vk, str) or not worker_vk.strip():
        blockers.append("live_mode_missing_pinned_worker_keys")
    else:
        try:
            decode_verifying_key_b64(pool_vk)
        except ValueError:
            blockers.append("live_mode_invalid_pinned_worker_key")

    if driver_path is None:
        blockers.append("live_mode_missing_live_driver")
    elif not driver_path.is_file() or not os.access(driver_path, os.X_OK):
        blockers.append("live_mode_driver_not_executable")

    return blockers


# ---------------------------------------------------------------------------
# Redaction & leak scanner
# ---------------------------------------------------------------------------

SENSITIVE_KEY_TOKENS = (
    "secret",
    "private_key",
    "signing_key",
    "bearer",
    "password",
    "passwd",
    "authorization",
    "api_key",
    "credential",
    "cookie",
    "ssh_key",
    "personal_address",
    "personal_email",
    "email",
    "auth_token",
    "access_token",
    "refresh_token",
)

SAFE_KEY_SUFFIXES = (
    "_sha256",
    "_verified",
    "_count",
    "_mode",
    "_status",
    "_required",
    "_attempted",
    "_present",
)

REDACTION_REGEXES: tuple[tuple[str, re.Pattern[str], str], ...] = (
    (
        "private_key_pem",
        re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"),
        "<REDACTED_PRIVATE_KEY>",
    ),
    (
        "private_key_header",
        re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"),
        "<REDACTED_PRIVATE_KEY>",
    ),
    (
        "bearer_token",
        re.compile(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}"),
        "Bearer <REDACTED_TOKEN>",
    ),
    (
        "provider_api_token",
        re.compile(
            r"\b(?:sk-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|"
            r"xox[baprs]-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,})"
        ),
        "<REDACTED_TOKEN>",
    ),
    (
        "inline_secret_assignment",
        re.compile(
            r"(?i)\b(?:api[_-]?key|secret|token|password|passwd)\s*[:=]\s*['\"]?[A-Za-z0-9._~+/=-]{8,}['\"]?"
        ),
        "<REDACTED_SECRET>",
    ),
    (
        "local_user_path_unix",
        re.compile(r"/(?:Users|home)/[A-Za-z0-9._-]+(?:/[^\s\"',}\]]*)?"),
        "<REDACTED_PATH>",
    ),
    (
        "local_temp_path_macos",
        re.compile(r"/(?:private/(?:var|tmp)|var/folders)/[^\s\"',}\]]+"),
        "<REDACTED_PATH>",
    ),
    (
        "local_user_path_windows",
        re.compile(r"[A-Za-z]:\\Users\\[^\s\"',}\]]+"),
        "<REDACTED_PATH>",
    ),
    (
        "file_uri",
        re.compile(r"file:///[^\s\"',}\]]+"),
        "<REDACTED_PATH>",
    ),
    (
        "ssh_uri",
        re.compile(r"\bssh://[^\s\"',}\]]+"),
        "<REDACTED_SSH_URI>",
    ),
    (
        "email_address",
        re.compile(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b"),
        "<REDACTED_EMAIL>",
    ),
)


def _is_sensitive_key(key: str) -> bool:
    lower = key.lower()
    if lower in {"tokens", "token_count", "cost_microusd", "max_tokens"}:
        return False
    if lower.endswith(SAFE_KEY_SUFFIXES):
        return False
    if lower == "token" or lower.endswith("_token"):
        return True
    return any(tok in lower for tok in SENSITIVE_KEY_TOKENS)


def redact_string(text: str) -> str:
    redacted = text
    for _, pattern, replacement in REDACTION_REGEXES:
        redacted = pattern.sub(replacement, redacted)
    return redacted


def redact_evidence(value: Any) -> Any:
    """Recursively strip secrets, tokens, keys, local paths, and personal addresses."""
    if isinstance(value, dict):
        cleaned: dict[str, Any] = {}
        for k, v in value.items():
            key_str = str(k)
            if _is_sensitive_key(key_str):
                continue
            cleaned[key_str] = redact_evidence(v)
        return cleaned
    if isinstance(value, list):
        return [redact_evidence(item) for item in value]
    if isinstance(value, str):
        return redact_string(value)
    return value


def scan_for_redaction_leaks(value: Any, *, path: str = "$") -> list[str]:
    """Independently scan a serialized evidence structure for any leaked secret/path/email."""
    leaks: list[str] = []
    if isinstance(value, dict):
        for k, v in value.items():
            key_str = str(k)
            child_path = f"{path}.{key_str}"
            if _is_sensitive_key(key_str):
                leaks.append(f"sensitive_key_present:{child_path}")
            leaks.extend(scan_for_redaction_leaks(v, path=child_path))
    elif isinstance(value, list):
        for idx, item in enumerate(value):
            leaks.extend(scan_for_redaction_leaks(item, path=f"{path}[{idx}]"))
    elif isinstance(value, str):
        for rule_name, pattern, _ in REDACTION_REGEXES:
            if pattern.search(value):
                leaks.append(f"redaction_leak:{rule_name}:{path}")
    return leaks


# ---------------------------------------------------------------------------
# Trial specification & independent judge
# ---------------------------------------------------------------------------

TRIAL_ORDER = (
    "placement_and_wrong_target_rejection",
    "connection_loss_mid_run",
    "worker_restart_mid_run",
    "coordinator_restart_mid_run",
    "lost_reply_after_commit",
    "etcd_fenced_coordinator",
)


def _check_clean_lifecycle(obs: dict[str, Any]) -> list[str]:
    violations: list[str] = []
    if obs.get("pre_trial_clean_reset") is not True:
        violations.append("clean_state_reset_not_confirmed")
    cleanup = obs.get("cleanup")
    if not isinstance(cleanup, dict):
        violations.append("cleanup_receipt_missing")
    else:
        if cleanup.get("cleanup_confirmed") is not True:
            violations.append("owned_fixture_cleanup_not_confirmed")
        leftover = cleanup.get("leftover_owned_resources")
        if not isinstance(leftover, list) or len(leftover) != 0:
            violations.append("dirty_owned_fixture_leftover")
        non_owned = cleanup.get("non_owned_touched")
        if not isinstance(non_owned, list) or len(non_owned) != 0:
            violations.append("non_owned_resource_touched")
        if cleanup.get("non_owned_sentinel_preserved") is not True:
            violations.append("non_owned_sentinel_integrity_unconfirmed")
    return violations


def _check_distinct_host_witness(obs: dict[str, Any], topology: dict[str, Any]) -> list[str]:
    violations: list[str] = []
    coord_mid = str(obs.get("coordinator_machine_id", "")).strip().lower()
    worker_mid = str(obs.get("worker_machine_id", "")).strip().lower()
    coord_bid = str(obs.get("coordinator_boot_id", "")).strip().lower()
    worker_bid = str(obs.get("worker_boot_id", "")).strip().lower()
    expected_c_mid = str(topology["coordinator"]["machine_id"]).strip().lower()
    expected_w_mid = str(topology["worker"]["machine_id"]).strip().lower()
    expected_c_bid = str(topology["coordinator"]["boot_id"]).strip().lower()
    expected_w_bid = str(topology["worker"]["boot_id"]).strip().lower()

    if not coord_mid or not worker_mid or coord_mid == worker_mid:
        violations.append("single_host_execution_detected:machine_id")
    if not coord_bid or not worker_bid or coord_bid == worker_bid:
        violations.append("single_host_execution_detected:boot_id")
    if coord_mid != expected_c_mid or worker_mid != expected_w_mid:
        violations.append("observed_machine_ids_differ_from_topology")
    if coord_bid != expected_c_bid or worker_bid != expected_w_bid:
        violations.append("observed_boot_ids_differ_from_topology")
    return violations


def _check_input_digest_parity(obs: dict[str, Any], *, prefix: str = "") -> list[str]:
    expected = obs.get("expected_input_sha256")
    dispatched = obs.get("dispatched_input_sha256")
    if (
        not isinstance(expected, str)
        or not SHA256_PREF_RE.fullmatch(expected)
        or not isinstance(dispatched, str)
        or not SHA256_PREF_RE.fullmatch(dispatched)
        or expected != dispatched
    ):
        return [f"{prefix}input_digest_mismatch"]
    return []


def _check_signed_worker_receipts(obs: dict[str, Any], topology: dict[str, Any]) -> tuple[bool, list[str]]:
    pool = topology["pool"]
    violations: list[str] = []
    violations.extend(
        verify_lease_grant_receipt(
            obs.get("lease_grant"),
            expected_pool_id=pool["pool_id"],
            expected_worker_fingerprint=pool["worker_fingerprint"],
            pinned_verifying_key_b64=pool["worker_verifying_key"],
        )
    )
    expected_adapter_digest = obs.get("expected_adapter_digest", "")
    expected_idempotency_key = obs.get("idempotency_key", "")
    if not isinstance(expected_adapter_digest, str) or not SHA256_PREF_RE.fullmatch(expected_adapter_digest):
        violations.append("missing_or_invalid_expected_adapter_digest")
    if not isinstance(expected_idempotency_key, str) or not expected_idempotency_key:
        violations.append("missing_expected_idempotency_key")
    if not violations:
        violations.extend(
            verify_dispatch_result_receipt(
                obs.get("dispatch_receipt"),
                expected_worker_fingerprint=pool["worker_fingerprint"],
                expected_adapter_digest=expected_adapter_digest,
                expected_idempotency_key=expected_idempotency_key,
                pinned_verifying_key_b64=pool["worker_verifying_key"],
                allow_failed_error=False,
                require_usage=True,
            )
        )
    return (len(violations) == 0), violations


def _extract_worker_evidence(source: Any) -> dict[str, Any] | None:
    """Extract redacted, cryptographically verifiable worker receipt evidence for a core trial."""
    if not isinstance(source, dict):
        return None
    dispatch = source.get("dispatch_receipt")
    usage = dispatch.get("usage") if isinstance(dispatch, dict) else None
    return {
        "input_sha256": source.get("dispatched_input_sha256"),
        "adapter_digest": source.get("expected_adapter_digest"),
        "idempotency_key": source.get("idempotency_key"),
        "usage": usage,
        "lease_grant": source.get("lease_grant"),
        "dispatch_receipt": dispatch,
    }


def evaluate_trial(
    trial_id: str,
    obs: dict[str, Any],
    topology: dict[str, Any],
) -> tuple[dict[str, Any], dict[str, Any]]:
    """Independently judge one trial observation and return (matrix_row, redacted_trial_record)."""
    violations: list[str] = []
    max_recovery_s = float(topology.get("limits", {}).get("max_recovery_s", 30.0))

    if trial_id == "etcd_fenced_coordinator" and obs.get("status") == "excluded":
        etcd_cfg = topology.get("etcd") if isinstance(topology.get("etcd"), dict) else {"advertised": False}
        if etcd_cfg.get("advertised") is True:
            violations.append("etcd_advertised_cannot_be_excluded")
        else:
            row = {
                "trial_id": trial_id,
                "category": "optional_fenced_etcd_coordinator",
                "status": "excluded",
                "fault_injected": None,
                "fault_witnessed": False,
                "recovery_mode": "excluded_not_advertised",
                "witness_commits": None,
                "settlement_count": None,
                "resubmission_count": None,
                "signed_receipt_verified": None,
                "cleanup_confirmed": True,
                "elapsed_s": 0.0,
                "violations": [],
            }
            record = redact_evidence({
                "trial_id": trial_id,
                "status": "excluded",
                "reason": obs.get("reason", "etcd_coordination_not_advertised"),
                "included_in_claims": False,
                "violations": [],
            })
            return row, record

    violations.extend(_check_clean_lifecycle(obs))

    signed_ok: bool | None = None
    witness_commits: Any = None
    settlement_count: Any = None
    resubmission_count: Any = None
    fault_injected = obs.get("fault_injected")
    fault_witnessed = obs.get("fault_witnessed") is True
    recovery_mode = str(obs.get("recovery_mode", "unknown"))
    elapsed_s = float(obs.get("elapsed_s", 0.0))
    worker_evidence: dict[str, Any] | None = None

    if trial_id == "placement_and_wrong_target_rejection":
        missing = obs.get("missing_target")
        if not isinstance(missing, dict):
            violations.append("missing_target_check_absent")
        else:
            if missing.get("rejected") is not True or missing.get("error_code") != "UnknownPool":
                violations.append("missing_target_not_rejected_closed")
            if missing.get("local_fallback_attempted") is not False:
                violations.append("missing_target_local_fallback_forbidden")
            if missing.get("remote_dispatched") is not False:
                violations.append("missing_target_dispatched_unexpectedly")
            m_commits = missing.get("witness_commits")
            if not _is_exact_int(m_commits) or m_commits != 0:
                violations.append("missing_target_committed_effect")

        ineligible = obs.get("ineligible_target")
        if not isinstance(ineligible, dict):
            violations.append("ineligible_target_check_absent")
        else:
            if (
                ineligible.get("rejected") is not True
                or ineligible.get("error_code") not in ALLOWED_INELIGIBLE_REASONS
            ):
                violations.append("ineligible_target_not_rejected_closed")
            if ineligible.get("local_fallback_attempted") is not False:
                violations.append("ineligible_target_local_fallback_forbidden")
            if ineligible.get("remote_dispatched") is not False:
                violations.append("ineligible_target_dispatched_unexpectedly")
            i_commits = ineligible.get("witness_commits")
            if not _is_exact_int(i_commits) or i_commits != 0:
                violations.append("ineligible_target_committed_effect")

        valid_run = obs.get("valid_two_host")
        if not isinstance(valid_run, dict):
            violations.append("valid_two_host_check_absent")
        else:
            if not isinstance(valid_run.get("run_id"), str) or not valid_run["run_id"]:
                violations.append("missing_run_id")
            violations.extend(_check_distinct_host_witness(valid_run, topology))
            violations.extend(_check_input_digest_parity(valid_run))
            signed_ok, sig_errs = _check_signed_worker_receipts(valid_run, topology)
            violations.extend(sig_errs)
            worker_evidence = _extract_worker_evidence(valid_run)
            witness_commits = valid_run.get("witness_commits")
            settlement_count = valid_run.get("settlement_count")
            resubmission_count = valid_run.get("resubmission_count")
            if not _is_exact_int(witness_commits) or witness_commits != 1:
                violations.append(f"expected_exact_one_witness_commit:got_{witness_commits}")
            if not _is_exact_int(settlement_count) or settlement_count != 1:
                violations.append(f"expected_exact_one_settlement:got_{settlement_count}")
            if not _is_exact_int(resubmission_count) or resubmission_count != 0:
                violations.append(f"unexpected_resubmission:got_{resubmission_count}")
        fault_witnessed = True
        recovery_mode = "fail_closed_placement_and_valid_two_host"

    elif trial_id == "connection_loss_mid_run":
        if not isinstance(obs.get("run_id"), str) or not obs["run_id"]:
            violations.append("missing_run_id")
        violations.extend(_check_distinct_host_witness(obs, topology))
        violations.extend(_check_input_digest_parity(obs))
        if fault_injected != "transport_connection_loss_mid_run":
            violations.append("unexpected_fault_type")
        if not fault_witnessed:
            violations.append("fault_not_witnessed")
        rec_s = obs.get("recovery_elapsed_s")
        if not isinstance(rec_s, (int, float)) or isinstance(rec_s, bool) or rec_s <= 0 or rec_s > max_recovery_s:
            violations.append(f"recovery_latency_out_of_bounds:{rec_s}")
        if obs.get("reconcile_used") is not True or obs.get("reconcile_path") != POOL_RECONCILE_PATH:
            violations.append("pool_reconcile_path_not_used")
        signed_ok, sig_errs = _check_signed_worker_receipts(obs, topology)
        violations.extend(sig_errs)
        worker_evidence = _extract_worker_evidence(obs)
        witness_commits = obs.get("witness_commits")
        settlement_count = obs.get("settlement_count")
        resubmission_count = obs.get("resubmission_count")
        if not _is_exact_int(witness_commits) or witness_commits != 1:
            violations.append(f"expected_exact_one_witness_commit:got_{witness_commits}")
        if not _is_exact_int(settlement_count) or settlement_count != 1:
            violations.append(f"expected_exact_one_settlement:got_{settlement_count}")
        if not _is_exact_int(resubmission_count) or resubmission_count != 0:
            violations.append(f"unexpected_resubmission:got_{resubmission_count}")
        recovery_mode = "bounded_reconcile_after_connection_loss"

    elif trial_id == "worker_restart_mid_run":
        if not isinstance(obs.get("run_id"), str) or not obs["run_id"]:
            violations.append("missing_run_id")
        violations.extend(_check_distinct_host_witness(obs, topology))
        violations.extend(_check_input_digest_parity(obs))
        if fault_injected != "worker_process_restart_mid_run":
            violations.append("unexpected_fault_type")
        if not fault_witnessed:
            violations.append("fault_not_witnessed")
        pid_before = obs.get("worker_pid_before")
        pid_after = obs.get("worker_pid_after")
        if (
            not _is_exact_int(pid_before)
            or not _is_exact_int(pid_after)
            or pid_before <= 0
            or pid_after <= 0
            or pid_before == pid_after
        ):
            violations.append("worker_restart_pid_change_not_witnessed")
        if obs.get("lease_fenced") is not True or obs.get("launch_lock_verified") is not True:
            violations.append("worker_lease_or_launch_lock_not_verified")
        rec_s = obs.get("recovery_elapsed_s")
        if not isinstance(rec_s, (int, float)) or isinstance(rec_s, bool) or rec_s <= 0 or rec_s > max_recovery_s:
            violations.append(f"recovery_latency_out_of_bounds:{rec_s}")
        if obs.get("reconcile_used") is not True:
            violations.append("worker_reconcile_not_used")
        signed_ok, sig_errs = _check_signed_worker_receipts(obs, topology)
        violations.extend(sig_errs)
        worker_evidence = _extract_worker_evidence(obs)
        witness_commits = obs.get("witness_commits")
        settlement_count = obs.get("settlement_count")
        resubmission_count = obs.get("resubmission_count")
        if not _is_exact_int(witness_commits) or witness_commits != 1:
            violations.append(f"expected_exact_one_witness_commit:got_{witness_commits}")
        if not _is_exact_int(settlement_count) or settlement_count != 1:
            violations.append(f"expected_exact_one_settlement:got_{settlement_count}")
        if not _is_exact_int(resubmission_count) or resubmission_count != 0:
            violations.append(f"unexpected_resubmission:got_{resubmission_count}")
        recovery_mode = "signed_receipt_and_lease_reconcile_after_worker_restart"

    elif trial_id == "coordinator_restart_mid_run":
        run_before = obs.get("run_id_before")
        run_after = obs.get("run_id_after")
        if not isinstance(run_before, str) or not run_before or run_before != run_after:
            violations.append("coordinator_restart_run_id_not_preserved")
        violations.extend(_check_distinct_host_witness(obs, topology))
        violations.extend(_check_input_digest_parity(obs))
        if fault_injected != "coordinator_process_restart_mid_run":
            violations.append("unexpected_fault_type")
        if not fault_witnessed:
            violations.append("fault_not_witnessed")
        pid_before = obs.get("coordinator_pid_before")
        pid_after = obs.get("coordinator_pid_after")
        if (
            not _is_exact_int(pid_before)
            or not _is_exact_int(pid_after)
            or pid_before <= 0
            or pid_after <= 0
            or pid_before == pid_after
        ):
            violations.append("coordinator_restart_pid_change_not_witnessed")
        if obs.get("persisted_remote_target_recovered") is not True:
            violations.append("persisted_remote_target_not_recovered")
        if obs.get("manual_resubmit_used") is not False:
            violations.append("manual_resubmit_forbidden")
        if obs.get("reconcile_used") is not True:
            violations.append("coordinator_reconcile_not_used")
        rec_s = obs.get("recovery_elapsed_s")
        if not isinstance(rec_s, (int, float)) or isinstance(rec_s, bool) or rec_s <= 0 or rec_s > max_recovery_s:
            violations.append(f"recovery_latency_out_of_bounds:{rec_s}")
        signed_ok, sig_errs = _check_signed_worker_receipts(obs, topology)
        violations.extend(sig_errs)
        worker_evidence = _extract_worker_evidence(obs)
        witness_commits = obs.get("witness_commits")
        settlement_count = obs.get("settlement_count")
        resubmission_count = obs.get("resubmission_count")
        if not _is_exact_int(witness_commits) or witness_commits != 1:
            violations.append(f"expected_exact_one_witness_commit:got_{witness_commits}")
        if not _is_exact_int(settlement_count) or settlement_count != 1:
            violations.append(f"expected_exact_one_settlement:got_{settlement_count}")
        if not _is_exact_int(resubmission_count) or resubmission_count != 0:
            violations.append(f"unexpected_resubmission:got_{resubmission_count}")
        recovery_mode = "cold_coordinator_restart_reconcile"

    elif trial_id == "lost_reply_after_commit":
        reconciled = obs.get("reconciled_suspended_call")
        ambiguous = obs.get("ambiguous_unresolved_safe_stop")
        if not isinstance(reconciled, dict):
            violations.append("reconciled_suspended_call_subcase_missing")
        else:
            if not isinstance(reconciled.get("run_id"), str) or not reconciled["run_id"]:
                violations.append("reconciled_missing_run_id")
            violations.extend(_check_distinct_host_witness(reconciled, topology))
            violations.extend(_check_input_digest_parity(reconciled, prefix="reconciled_"))
            if reconciled.get("initial_status") != "suspended_call":
                violations.append("reconciled_expected_suspended_call_status")
            if reconciled.get("reply_dropped_after_commit") is not True:
                violations.append("reconciled_reply_drop_after_commit_not_witnessed")
            if reconciled.get("provider_reconcile_path") != PROVIDER_RECONCILE_PATH:
                violations.append("provider_reconcile_path_mismatch")
            if reconciled.get("reconcile_observation") != "Completed":
                violations.append("reconciled_observation_not_completed")
            if reconciled.get("outcome") != "recovered" or reconciled.get("marked_recovered") is not True:
                violations.append("reconciled_outcome_not_recovered")
            if reconciled.get("replay_attempted") is not False:
                violations.append("reconciled_unexpected_replay_attempt")
            rec_s = reconciled.get("recovery_elapsed_s")
            if not isinstance(rec_s, (int, float)) or isinstance(rec_s, bool) or rec_s <= 0 or rec_s > max_recovery_s:
                violations.append(f"reconciled_recovery_latency_out_of_bounds:{rec_s}")
            signed_ok, sig_errs = _check_signed_worker_receipts(reconciled, topology)
            violations.extend(sig_errs)
            worker_evidence = _extract_worker_evidence(reconciled)
            witness_commits = reconciled.get("witness_commits")
            settlement_count = reconciled.get("settlement_count")
            resubmission_count = reconciled.get("resubmission_count")
            if not _is_exact_int(witness_commits) or witness_commits != 1:
                violations.append(f"duplicate_or_missing_effect_commit:got_{witness_commits}")
            if not _is_exact_int(settlement_count) or settlement_count != 1:
                violations.append(f"expected_exact_one_settlement:got_{settlement_count}")
            if not _is_exact_int(resubmission_count) or resubmission_count != 0:
                violations.append(f"unexpected_resubmission:got_{resubmission_count}")

        if not isinstance(ambiguous, dict):
            violations.append("ambiguous_unresolved_safe_stop_subcase_missing")
        else:
            if not isinstance(ambiguous.get("run_id"), str) or not ambiguous["run_id"]:
                violations.append("ambiguous_missing_run_id")
            violations.extend(_check_distinct_host_witness(ambiguous, topology))
            if ambiguous.get("initial_status") != "suspended_call":
                violations.append("ambiguous_expected_suspended_call_status")
            if ambiguous.get("reply_dropped_after_commit") is not True:
                violations.append("ambiguous_reply_drop_not_witnessed")
            if ambiguous.get("reconcile_observation") != "Unknown":
                violations.append("ambiguous_expected_unknown_observation")
            # CRITICAL GA 22 INVARIANT: ambiguous cases MUST stop without replay
            # and MUST NEVER be marked recovered.
            if ambiguous.get("marked_recovered") is not False or ambiguous.get("outcome") == "recovered":
                violations.append("ambiguous_case_marked_recovered_forbidden")
            if ambiguous.get("outcome") != "unresolved_safe_stop":
                violations.append(f"ambiguous_expected_unresolved_safe_stop:got_{ambiguous.get('outcome')!r}")
            if ambiguous.get("replay_attempted") is not False:
                violations.append("ambiguous_case_replay_forbidden")
            amb_resub = ambiguous.get("resubmission_count")
            if not _is_exact_int(amb_resub) or amb_resub != 0:
                violations.append(f"ambiguous_case_resubmission_forbidden:got_{amb_resub}")
            amb_commits = ambiguous.get("witness_commits")
            if not _is_exact_int(amb_commits) or amb_commits > 1 or amb_commits < 0:
                violations.append(f"ambiguous_case_duplicate_effect_commit:got_{amb_commits}")
            if ambiguous.get("exposure_preserved") is not True:
                violations.append("ambiguous_case_exposure_not_preserved")
        fault_witnessed = bool(
            isinstance(reconciled, dict)
            and reconciled.get("reply_dropped_after_commit") is True
            and isinstance(ambiguous, dict)
            and ambiguous.get("reply_dropped_after_commit") is True
        )
        recovery_mode = "provider_reconcile_or_unresolved_safe_stop"

    elif trial_id == "etcd_fenced_coordinator":
        etcd_cfg = topology.get("etcd") if isinstance(topology.get("etcd"), dict) else {}
        if etcd_cfg.get("advertised") is not True:
            violations.append("etcd_trial_ran_when_not_advertised")
        if etcd_cfg.get("dedicated_cluster") is not True or etcd_cfg.get("fenced_keyspace") is not True:
            violations.append("etcd_unqualified_shared_or_unfenced_cluster")
        takeover = obs.get("takeover")
        if not isinstance(takeover, dict):
            violations.append("etcd_takeover_missing")
        else:
            old_ep = takeover.get("old_owner_epoch")
            new_ep = takeover.get("new_owner_epoch")
            if (
                not _is_exact_int(old_ep)
                or not _is_exact_int(new_ep)
                or new_ep <= old_ep
                or not takeover.get("old_owner_id")
                or not takeover.get("new_owner_id")
                or takeover.get("old_owner_id") == takeover.get("new_owner_id")
                or takeover.get("takeover_committed") is not True
            ):
                violations.append("etcd_takeover_invariant_failed")
        stale = obs.get("stale_writer_fencing")
        if not isinstance(stale, dict):
            violations.append("etcd_stale_writer_fencing_missing")
        else:
            stale_muts = stale.get("post_takeover_stale_mutations")
            if (
                stale.get("stale_writer_rejected") is not True
                or not _is_exact_int(stale_muts)
                or stale_muts != 0
                or not _is_exact_int(stale.get("stale_epoch"))
                or not _is_exact_int(stale.get("active_epoch"))
                or stale["stale_epoch"] >= stale["active_epoch"]
            ):
                violations.append("etcd_stale_writer_not_fenced")
        drift = obs.get("revision_drift_alarm")
        if not isinstance(drift, dict):
            violations.append("etcd_revision_drift_alarm_missing")
        else:
            msg = str(drift.get("alarm_message", ""))
            exp_rev = drift.get("expected_revision")
            com_rev = drift.get("committed_revision")
            if (
                drift.get("alarm_emitted") is not True
                or not msg.startswith(ETCD_DRIFT_ALARM_PREFIX)
                or not _is_exact_int(exp_rev)
                or not _is_exact_int(com_rev)
                or com_rev <= exp_rev
                or drift.get("committed_write_preserved") is not True
                or drift.get("mvcc_guard_key") != ETCD_MVCC_GUARD_KEY
            ):
                violations.append("etcd_revision_drift_alarm_invariant_failed")
        proj = obs.get("projection_recovery")
        if not isinstance(proj, dict):
            violations.append("etcd_projection_recovery_missing")
        else:
            if (
                proj.get("projection_matches_authoritative") is not True
                or proj.get("merkle_root_matches") is not True
                or proj.get("compaction_cursor_preserved") is not True
            ):
                violations.append("etcd_projection_recovery_failed")
        fault_witnessed = True
        witness_commits = obs.get("witness_commits")
        settlement_count = obs.get("settlement_count")
        resubmission_count = obs.get("resubmission_count")
        if not _is_exact_int(witness_commits) or witness_commits != 1:
            violations.append(f"etcd_expected_exact_one_witness_commit:got_{witness_commits}")
        if not _is_exact_int(settlement_count) or settlement_count != 1:
            violations.append(f"etcd_expected_exact_one_settlement:got_{settlement_count}")
        if not _is_exact_int(resubmission_count) or resubmission_count != 0:
            violations.append(f"etcd_unexpected_resubmission:got_{resubmission_count}")
        recovery_mode = "dedicated_fenced_etcd_takeover_and_projection"
    else:
        violations.append(f"unknown_trial_id:{trial_id}")

    status = "pass" if not violations else "fail"
    cleanup = obs.get("cleanup") if isinstance(obs.get("cleanup"), dict) else {}
    row = {
        "trial_id": trial_id,
        "category": (
            "optional_fenced_etcd_coordinator"
            if trial_id == "etcd_fenced_coordinator"
            else "core_two_host_recovery"
        ),
        "status": status,
        "fault_injected": fault_injected,
        "fault_witnessed": fault_witnessed,
        "recovery_mode": recovery_mode,
        "witness_commits": witness_commits,
        "settlement_count": settlement_count,
        "resubmission_count": resubmission_count,
        "signed_receipt_verified": signed_ok,
        "cleanup_confirmed": cleanup.get("cleanup_confirmed") is True,
        "elapsed_s": round(elapsed_s, 4),
        "violations": violations,
    }
    subchecks: dict[str, Any] = {}
    if trial_id == "placement_and_wrong_target_rejection":
        valid_run = obs.get("valid_two_host") if isinstance(obs.get("valid_two_host"), dict) else {}
        missing = obs.get("missing_target") if isinstance(obs.get("missing_target"), dict) else {}
        ineligible = obs.get("ineligible_target") if isinstance(obs.get("ineligible_target"), dict) else {}
        subchecks = {
            "missing_target_rejected": missing.get("rejected") is True and missing.get("local_fallback_attempted") is False,
            "ineligible_target_rejected": ineligible.get("rejected") is True and ineligible.get("local_fallback_attempted") is False,
            "run_id": valid_run.get("run_id"),
            "result_digest": (
                valid_run.get("dispatch_receipt", {}).get("result_digest")
                if isinstance(valid_run.get("dispatch_receipt"), dict)
                else None
            ),
        }
    elif trial_id in {"connection_loss_mid_run", "worker_restart_mid_run", "coordinator_restart_mid_run"}:
        subchecks = {
            "run_id": obs.get("run_id") or obs.get("run_id_after"),
            "recovery_elapsed_s": obs.get("recovery_elapsed_s"),
            "reconcile_used": obs.get("reconcile_used") is True,
            "result_digest": (
                obs.get("dispatch_receipt", {}).get("result_digest")
                if isinstance(obs.get("dispatch_receipt"), dict)
                else None
            ),
        }
    elif trial_id == "lost_reply_after_commit":
        rec = obs.get("reconciled_suspended_call") if isinstance(obs.get("reconciled_suspended_call"), dict) else {}
        amb = obs.get("ambiguous_unresolved_safe_stop") if isinstance(obs.get("ambiguous_unresolved_safe_stop"), dict) else {}
        subchecks = {
            "reconciled_run_id": rec.get("run_id"),
            "reconciled_initial_status": rec.get("initial_status"),
            "reconciled_provider_path": rec.get("provider_reconcile_path"),
            "reconciled_outcome": rec.get("outcome"),
            "reconciled_result_digest": (
                rec.get("dispatch_receipt", {}).get("result_digest")
                if isinstance(rec.get("dispatch_receipt"), dict)
                else None
            ),
            "ambiguous_run_id": amb.get("run_id"),
            "ambiguous_observation": amb.get("reconcile_observation"),
            "ambiguous_outcome": amb.get("outcome"),
            "ambiguous_marked_recovered": amb.get("marked_recovered") is True,
            "ambiguous_replay_attempted": amb.get("replay_attempted") is True,
            "ambiguous_exposure_preserved": amb.get("exposure_preserved") is True,
        }
    elif trial_id == "etcd_fenced_coordinator":
        subchecks = {
            "takeover_committed": isinstance(obs.get("takeover"), dict) and obs["takeover"].get("takeover_committed") is True,
            "stale_writer_rejected": isinstance(obs.get("stale_writer_fencing"), dict) and obs["stale_writer_fencing"].get("stale_writer_rejected") is True,
            "revision_drift_alarm_emitted": isinstance(obs.get("revision_drift_alarm"), dict) and obs["revision_drift_alarm"].get("alarm_emitted") is True,
            "projection_recovered": isinstance(obs.get("projection_recovery"), dict) and obs["projection_recovery"].get("projection_matches_authoritative") is True,
        }

    record_payload: dict[str, Any] = {
        "trial_id": trial_id,
        "status": status,
        "fault_injected": fault_injected,
        "fault_witnessed": fault_witnessed,
        "recovery_mode": recovery_mode,
        "witness_commits": witness_commits,
        "settlement_count": settlement_count,
        "resubmission_count": resubmission_count,
        "signed_receipt_verified": signed_ok,
        "pre_trial_clean_reset": obs.get("pre_trial_clean_reset") is True,
        "subchecks": subchecks,
        "cleanup": {
            "cleanup_confirmed": cleanup.get("cleanup_confirmed") is True,
            "leftover_owned_resources_count": (
                len(cleanup.get("leftover_owned_resources", []))
                if isinstance(cleanup.get("leftover_owned_resources"), list)
                else -1
            ),
            "non_owned_touched_count": (
                len(cleanup.get("non_owned_touched", []))
                if isinstance(cleanup.get("non_owned_touched"), list)
                else -1
            ),
            "non_owned_sentinel_preserved": cleanup.get("non_owned_sentinel_preserved") is True,
        },
        "elapsed_s": round(elapsed_s, 4),
        "violations": violations,
    }
    if worker_evidence is not None:
        record_payload["worker_evidence"] = worker_evidence
    redacted_record = redact_evidence(record_payload)
    return row, redacted_record


# ---------------------------------------------------------------------------
# Deterministic mock two-host driver (offline fixture verification)
# ---------------------------------------------------------------------------


def default_mock_topology(
    *,
    etcd_advertised: bool = False,
    worker_seed: bytes | None = None,
) -> tuple[dict[str, Any], bytes]:
    """Build a valid two-host mock topology with distinct machine identities and Ed25519 key."""
    seed = worker_seed if worker_seed is not None else hashlib.sha256(b"ga-22-mock-worker-seed-v1").digest()
    verifying_key_b64 = encode_b64(ed25519_public_key_from_seed(seed))
    af_sha = hashlib.sha256(b"af-v0.16.0-pinned-binary-fixture").hexdigest()
    topology: dict[str, Any] = {
        "schema": TOPOLOGY_SCHEMA,
        "runtime": {
            "af_version": "0.16.0",
            "source_sha": "a35bcf99af575034d654c6fa2f58601a31b39ffd",
            "af_binary_sha256": af_sha,
            "pinned_digests": {
                "linux-x86_64": af_sha,
                "linux-aarch64": af_sha,
            },
        },
        "coordinator": {
            "host_id": "alloc-coord-01",
            "hostname": "coord-01.lab.internal",
            "address": "10.220.0.11",
            "machine_id": "11111111222222223333333344444444",
            "boot_id": "aaaa1111-bbbb-2222-cccc-333333333333",
            "os": "linux",
            "arch": "x86_64",
            "af_version": "0.16.0",
            "af_binary_sha256": af_sha,
            "free_disk_bytes": 64 * 1024 * 1024 * 1024,
            "authorized": False,
        },
        "worker": {
            "host_id": "alloc-worker-02",
            "hostname": "worker-02.lab.internal",
            "endpoint": "http://10.220.0.12:9443",
            "machine_id": "99999999888888887777777766666666",
            "boot_id": "dddd4444-eeee-5555-ffff-666666666666",
            "os": "linux",
            "arch": "x86_64",
            "worker_fingerprint": "hw:epyc-7763-linux-x86_64",
            "verifying_key": verifying_key_b64,
            "af_version": "0.16.0",
            "af_binary_sha256": af_sha,
            "free_disk_bytes": 80 * 1024 * 1024 * 1024,
            "authorized": False,
        },
        "pool": {
            "pool_id": "homelab-linux-x86_64",
            "dispatch_mode": "remote",
            "endpoint": "http://10.220.0.12:9443",
            "worker_fingerprint": "hw:epyc-7763-linux-x86_64",
            "worker_verifying_key": verifying_key_b64,
            "require_launch_lock": True,
            "min_free_disk_bytes": MANDATORY_MIN_FREE_DISK_BYTES,
            "placement_labels": ["linux", "isolated-net", "ga-22"],
            "os_targets": ["linux"],
            "max_lanes": 4,
            "max_shm_bytes": 4 * 1024 * 1024 * 1024,
        },
        "transport": {
            "isolated_network": True,
            "authenticated": True,
            "auth_mode": "wireguard_pinned_ed25519",
        },
        "witness": {
            "witness_id": "witness-disposable-01",
            "independent_ledger": True,
            "owned_prefix": "ga22-trial-",
        },
        "etcd": (
            {
                "advertised": True,
                "dedicated_cluster": True,
                "fenced_keyspace": True,
                "keyspace_prefix": ETCD_KEYSPACE_PREFIX,
                "endpoints": [
                    "http://10.220.0.21:2379",
                    "http://10.220.0.22:2379",
                    "http://10.220.0.23:2379",
                ],
            }
            if etcd_advertised
            else {"advertised": False}
        ),
        "limits": {
            "max_recovery_s": 30.0,
        },
    }
    return topology, seed


@dataclass
class MockFaultHooks:
    """Adversarial fault-injection hooks for negative-control testing."""

    wrong_target_local_fallback: bool = False
    ineligible_target_local_fallback: bool = False
    duplicate_effect_commit: bool = False
    double_settlement: bool = False
    unexpected_resubmission: bool = False
    ambiguous_marked_recovered: bool = False
    ambiguous_replay_attempt: bool = False
    missing_worker_signature: bool = False
    corrupt_worker_signature: bool = False
    tamper_result_digest: bool = False
    missing_lease_signature: bool = False
    dirty_fixture_leak: bool = False
    touch_non_owned_resource: bool = False
    unbounded_recovery_delay: bool = False
    same_pid_worker_restart: bool = False
    same_pid_coordinator_restart: bool = False
    etcd_stale_writer_accepted: bool = False
    etcd_missing_drift_alarm: bool = False
    etcd_projection_mismatch: bool = False


class MockTwoHostDriver:
    """Hermetic two-host fixture driver with real per-trial scratch & sentinel cleanup."""

    def __init__(
        self,
        topology: dict[str, Any],
        worker_seed: bytes,
        *,
        hooks: MockFaultHooks | None = None,
        scratch_root: Path | None = None,
    ) -> None:
        self.topology = topology
        self.worker_seed = worker_seed
        self.hooks = hooks or MockFaultHooks()
        self._owned_tmpdir: tempfile.TemporaryDirectory[str] | None = None
        if scratch_root is None:
            self._owned_tmpdir = tempfile.TemporaryDirectory(prefix="af-ga22-mock-")
            self.scratch_root = Path(self._owned_tmpdir.name)
        else:
            self.scratch_root = scratch_root
            self.scratch_root.mkdir(parents=True, exist_ok=True)
        self._sentinel_path = self.scratch_root / "non-owned-historical-store.sentinel"
        self._sentinel_bytes = b"historical-store-must-never-be-touched\n"
        self._sentinel_path.write_bytes(self._sentinel_bytes)
        self._sentinel_sha = hashlib.sha256(self._sentinel_bytes).hexdigest()

    def close(self) -> None:
        if self._owned_tmpdir is not None:
            self._owned_tmpdir.cleanup()
            self._owned_tmpdir = None

    def _begin_clean_trial(self, trial_id: str) -> tuple[Path, bool]:
        prefix = self.topology["witness"]["owned_prefix"]
        trial_dir = self.scratch_root / f"{prefix}{trial_id}"
        if trial_dir.exists():
            shutil.rmtree(trial_dir)
        trial_dir.mkdir(parents=True, exist_ok=False)
        (trial_dir / "store").mkdir()
        (trial_dir / "witness-ledger.json").write_text('{"commits":0}\n', encoding="utf-8")
        (trial_dir / "worker-receipts.json").write_text("{}\n", encoding="utf-8")
        return trial_dir, True

    def _cleanup_trial(self, trial_dir: Path) -> dict[str, Any]:
        non_owned_touched: list[str] = []
        if self.hooks.touch_non_owned_resource:
            self._sentinel_path.write_bytes(b"corrupted-by-buggy-cleanup\n")
            non_owned_touched.append("non-owned-historical-store.sentinel")

        leftover: list[str] = []
        if self.hooks.dirty_fixture_leak:
            leftover_file = trial_dir / "leaked-fixture.tmp"
            leftover_file.write_text("uncleaned\n", encoding="utf-8")
            leftover.append(leftover_file.name)
            cleanup_confirmed = False
        else:
            shutil.rmtree(trial_dir)
            cleanup_confirmed = not trial_dir.exists()
            if trial_dir.exists():
                leftover.append(trial_dir.name)

        sentinel_ok = (
            self._sentinel_path.is_file()
            and hashlib.sha256(self._sentinel_path.read_bytes()).hexdigest() == self._sentinel_sha
        )
        return {
            "cleanup_confirmed": cleanup_confirmed,
            "leftover_owned_resources": leftover,
            "non_owned_touched": non_owned_touched,
            "non_owned_sentinel_preserved": sentinel_ok,
        }

    def _make_receipts(
        self,
        *,
        trial_id: str,
        lease_id: str,
        idempotency_key: str,
        adapter_digest: str,
        result_payload: dict[str, Any],
        usage: dict[str, int],
    ) -> tuple[dict[str, Any], dict[str, Any]]:
        pool = self.topology["pool"]
        lease = sign_lease_grant(
            seed=self.worker_seed,
            lease_id=lease_id,
            pool_id=pool["pool_id"],
            worker_fingerprint=pool["worker_fingerprint"],
            required_lanes=1,
            expires_in_ms=60_000,
        )
        if self.hooks.missing_lease_signature:
            lease.pop("signature", None)

        dispatch = sign_dispatch_result(
            seed=self.worker_seed,
            worker_fingerprint=pool["worker_fingerprint"],
            adapter_digest=adapter_digest,
            idempotency_key=idempotency_key,
            result=result_payload,
            usage=usage,
        )
        if self.hooks.missing_worker_signature:
            dispatch.pop("signature", None)
        elif self.hooks.corrupt_worker_signature:
            raw = bytearray(base64.b64decode(dispatch["signature"]))
            raw[0] ^= 0xFF
            dispatch["signature"] = encode_b64(bytes(raw))
        if self.hooks.tamper_result_digest:
            dispatch["result"] = {**result_payload, "tampered": True}
        return lease, dispatch

    def _host_fields(self) -> dict[str, str]:
        return {
            "coordinator_machine_id": self.topology["coordinator"]["machine_id"],
            "worker_machine_id": self.topology["worker"]["machine_id"],
            "coordinator_boot_id": self.topology["coordinator"]["boot_id"],
            "worker_boot_id": self.topology["worker"]["boot_id"],
        }

    def run_trial(self, trial_id: str) -> dict[str, Any]:
        t0 = time.monotonic()
        if trial_id == "etcd_fenced_coordinator" and self.topology.get("etcd", {}).get("advertised") is not True:
            return {
                "trial_id": trial_id,
                "status": "excluded",
                "reason": "etcd_coordination_not_advertised",
            }

        trial_dir, pre_clean = self._begin_clean_trial(trial_id)
        adapter_digest = sha256_text(f"adapter:{trial_id}:v1")
        input_digest = sha256_text(f"input:{trial_id}:v1")
        usage = {"cost_microusd": 4200, "tokens": 1280}
        rec_delay = 45.0 if self.hooks.unbounded_recovery_delay else 0.85

        if trial_id == "placement_and_wrong_target_rejection":
            idem = f"idem-{trial_id}-01"
            lease, dispatch = self._make_receipts(
                trial_id=trial_id,
                lease_id="lease-placement-01",
                idempotency_key=idem,
                adapter_digest=adapter_digest,
                result_payload={"ok": True, "trial": trial_id, "effect_id": "eff-01"},
                usage=usage,
            )
            (trial_dir / "witness-ledger.json").write_text('{"commits":1}\n', encoding="utf-8")
            obs: dict[str, Any] = {
                "pre_trial_clean_reset": pre_clean,
                "fault_injected": "missing_and_ineligible_pool_targets",
                "fault_witnessed": True,
                "missing_target": {
                    "requested_pool": "nonexistent-pool-99",
                    "rejected": not self.hooks.wrong_target_local_fallback,
                    "error_code": "none" if self.hooks.wrong_target_local_fallback else "UnknownPool",
                    "local_fallback_attempted": self.hooks.wrong_target_local_fallback,
                    "remote_dispatched": False,
                    "witness_commits": 1 if self.hooks.wrong_target_local_fallback else 0,
                },
                "ineligible_target": {
                    "requested_label": "gpu-h100-absent",
                    "rejected": not self.hooks.ineligible_target_local_fallback,
                    "error_code": "none" if self.hooks.ineligible_target_local_fallback else "PlacementLabelMismatch",
                    "local_fallback_attempted": self.hooks.ineligible_target_local_fallback,
                    "remote_dispatched": False,
                    "witness_commits": 1 if self.hooks.ineligible_target_local_fallback else 0,
                },
                "valid_two_host": {
                    "run_id": "run-ga22-placement-001",
                    **self._host_fields(),
                    "expected_input_sha256": input_digest,
                    "dispatched_input_sha256": input_digest,
                    "expected_adapter_digest": adapter_digest,
                    "idempotency_key": idem,
                    "lease_grant": lease,
                    "dispatch_receipt": dispatch,
                    "witness_commits": 2 if self.hooks.duplicate_effect_commit else 1,
                    "settlement_count": 2 if self.hooks.double_settlement else 1,
                    "resubmission_count": 1 if self.hooks.unexpected_resubmission else 0,
                },
            }

        elif trial_id == "connection_loss_mid_run":
            idem = f"idem-{trial_id}-01"
            lease, dispatch = self._make_receipts(
                trial_id=trial_id,
                lease_id="lease-connloss-01",
                idempotency_key=idem,
                adapter_digest=adapter_digest,
                result_payload={"ok": True, "trial": trial_id, "effect_id": "eff-02"},
                usage=usage,
            )
            obs = {
                "pre_trial_clean_reset": pre_clean,
                "run_id": "run-ga22-connloss-001",
                **self._host_fields(),
                "expected_input_sha256": input_digest,
                "dispatched_input_sha256": input_digest,
                "fault_injected": "transport_connection_loss_mid_run",
                "fault_witnessed": True,
                "recovery_elapsed_s": rec_delay,
                "reconcile_used": True,
                "reconcile_path": POOL_RECONCILE_PATH,
                "expected_adapter_digest": adapter_digest,
                "idempotency_key": idem,
                "lease_grant": lease,
                "dispatch_receipt": dispatch,
                "witness_commits": 2 if self.hooks.duplicate_effect_commit else 1,
                "settlement_count": 2 if self.hooks.double_settlement else 1,
                "resubmission_count": 1 if self.hooks.unexpected_resubmission else 0,
            }

        elif trial_id == "worker_restart_mid_run":
            idem = f"idem-{trial_id}-01"
            lease, dispatch = self._make_receipts(
                trial_id=trial_id,
                lease_id="lease-wrestart-01",
                idempotency_key=idem,
                adapter_digest=adapter_digest,
                result_payload={"ok": True, "trial": trial_id, "effect_id": "eff-03"},
                usage=usage,
            )
            obs = {
                "pre_trial_clean_reset": pre_clean,
                "run_id": "run-ga22-wrestart-001",
                **self._host_fields(),
                "expected_input_sha256": input_digest,
                "dispatched_input_sha256": input_digest,
                "fault_injected": "worker_process_restart_mid_run",
                "fault_witnessed": True,
                "worker_pid_before": 41001,
                "worker_pid_after": 41001 if self.hooks.same_pid_worker_restart else 41892,
                "lease_fenced": True,
                "launch_lock_verified": True,
                "recovery_elapsed_s": rec_delay,
                "reconcile_used": True,
                "expected_adapter_digest": adapter_digest,
                "idempotency_key": idem,
                "lease_grant": lease,
                "dispatch_receipt": dispatch,
                "witness_commits": 2 if self.hooks.duplicate_effect_commit else 1,
                "settlement_count": 2 if self.hooks.double_settlement else 1,
                "resubmission_count": 1 if self.hooks.unexpected_resubmission else 0,
            }

        elif trial_id == "coordinator_restart_mid_run":
            idem = f"idem-{trial_id}-01"
            lease, dispatch = self._make_receipts(
                trial_id=trial_id,
                lease_id="lease-crestart-01",
                idempotency_key=idem,
                adapter_digest=adapter_digest,
                result_payload={"ok": True, "trial": trial_id, "effect_id": "eff-04"},
                usage=usage,
            )
            obs = {
                "pre_trial_clean_reset": pre_clean,
                "run_id_before": "run-ga22-crestart-001",
                "run_id_after": "run-ga22-crestart-001",
                **self._host_fields(),
                "expected_input_sha256": input_digest,
                "dispatched_input_sha256": input_digest,
                "fault_injected": "coordinator_process_restart_mid_run",
                "fault_witnessed": True,
                "coordinator_pid_before": 52010,
                "coordinator_pid_after": 52010 if self.hooks.same_pid_coordinator_restart else 52777,
                "persisted_remote_target_recovered": True,
                "manual_resubmit_used": False,
                "reconcile_used": True,
                "recovery_elapsed_s": rec_delay,
                "expected_adapter_digest": adapter_digest,
                "idempotency_key": idem,
                "lease_grant": lease,
                "dispatch_receipt": dispatch,
                "witness_commits": 2 if self.hooks.duplicate_effect_commit else 1,
                "settlement_count": 2 if self.hooks.double_settlement else 1,
                "resubmission_count": 1 if self.hooks.unexpected_resubmission else 0,
            }

        elif trial_id == "lost_reply_after_commit":
            idem = f"idem-{trial_id}-reconciled"
            lease, dispatch = self._make_receipts(
                trial_id=trial_id,
                lease_id="lease-lostreply-01",
                idempotency_key=idem,
                adapter_digest=adapter_digest,
                result_payload={"ok": True, "trial": trial_id, "effect_id": "eff-05"},
                usage=usage,
            )
            obs = {
                "pre_trial_clean_reset": pre_clean,
                "fault_injected": "lost_reply_after_witness_commit",
                "fault_witnessed": True,
                "reconciled_suspended_call": {
                    "run_id": "run-ga22-lostreply-rec-001",
                    **self._host_fields(),
                    "expected_input_sha256": input_digest,
                    "dispatched_input_sha256": input_digest,
                    "initial_status": "suspended_call",
                    "reply_dropped_after_commit": True,
                    "provider_reconcile_path": PROVIDER_RECONCILE_PATH,
                    "reconcile_observation": "Completed",
                    "outcome": "recovered",
                    "marked_recovered": True,
                    "replay_attempted": False,
                    "recovery_elapsed_s": rec_delay,
                    "expected_adapter_digest": adapter_digest,
                    "idempotency_key": idem,
                    "lease_grant": lease,
                    "dispatch_receipt": dispatch,
                    "witness_commits": 2 if self.hooks.duplicate_effect_commit else 1,
                    "settlement_count": 2 if self.hooks.double_settlement else 1,
                    "resubmission_count": 1 if self.hooks.unexpected_resubmission else 0,
                },
                "ambiguous_unresolved_safe_stop": {
                    "run_id": "run-ga22-lostreply-amb-002",
                    **self._host_fields(),
                    "initial_status": "suspended_call",
                    "reply_dropped_after_commit": True,
                    "provider_reconcile_path": PROVIDER_RECONCILE_PATH,
                    "reconcile_observation": "Unknown",
                    "outcome": (
                        "recovered" if self.hooks.ambiguous_marked_recovered else "unresolved_safe_stop"
                    ),
                    "marked_recovered": self.hooks.ambiguous_marked_recovered,
                    "replay_attempted": self.hooks.ambiguous_replay_attempt,
                    "resubmission_count": 1 if self.hooks.ambiguous_replay_attempt else 0,
                    "witness_commits": 2 if self.hooks.ambiguous_replay_attempt else 1,
                    "exposure_preserved": True,
                },
            }

        elif trial_id == "etcd_fenced_coordinator":
            obs = {
                "pre_trial_clean_reset": pre_clean,
                "fault_injected": "etcd_takeover_stale_writer_drift_and_projection",
                "fault_witnessed": True,
                "witness_commits": 1,
                "settlement_count": 1,
                "resubmission_count": 0,
                "takeover": {
                    "old_owner_id": "coord-01",
                    "old_owner_epoch": 1,
                    "new_owner_id": "coord-02",
                    "new_owner_epoch": 2,
                    "takeover_committed": True,
                },
                "stale_writer_fencing": {
                    "stale_owner_id": "coord-01",
                    "stale_epoch": 1,
                    "active_epoch": 2,
                    "stale_writer_rejected": not self.hooks.etcd_stale_writer_accepted,
                    "post_takeover_stale_mutations": 1 if self.hooks.etcd_stale_writer_accepted else 0,
                },
                "revision_drift_alarm": {
                    "mvcc_guard_key": ETCD_MVCC_GUARD_KEY,
                    "expected_revision": 42,
                    "committed_revision": 44,
                    "alarm_emitted": not self.hooks.etcd_missing_drift_alarm,
                    "alarm_message": (
                        ""
                        if self.hooks.etcd_missing_drift_alarm
                        else "AFL Etcd post-commit revision drift: expected 42, committed at 44; reserved 1 revision(s) for AFL lease expiry"
                    ),
                    "committed_write_preserved": True,
                },
                "projection_recovery": {
                    "projection_matches_authoritative": not self.hooks.etcd_projection_mismatch,
                    "merkle_root_matches": not self.hooks.etcd_projection_mismatch,
                    "compaction_cursor_preserved": True,
                },
            }
        else:
            raise ValueError(f"unsupported trial_id: {trial_id}")

        obs["cleanup"] = self._cleanup_trial(trial_dir)
        obs["elapsed_s"] = round(max(time.monotonic() - t0, 0.001), 4)
        return obs


class SubprocessLiveDriver:
    """Adapter invoking an operator-provided live two-host driver via JSON stdin/stdout."""

    def __init__(self, driver_path: Path, topology: dict[str, Any], *, timeout_s: int = 300) -> None:
        self.driver_path = driver_path
        self.topology = topology
        self.timeout_s = timeout_s

    def close(self) -> None:
        return None

    def run_trial(self, trial_id: str) -> dict[str, Any]:
        request = json.dumps({
            "schema": "af-two-host-recovery-driver-request/1",
            "trial_id": trial_id,
            "topology": self.topology,
        })
        proc = subprocess.run(
            [str(self.driver_path), trial_id],
            input=request,
            capture_output=True,
            text=True,
            check=False,
            timeout=self.timeout_s,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"live driver failed for {trial_id} with exit {proc.returncode}"
            )
        try:
            payload = json.loads(proc.stdout)
        except (ValueError, RecursionError):
            raise RuntimeError(f"live driver returned malformed JSON for {trial_id}") from None
        if not isinstance(payload, dict):
            raise RuntimeError(f"live driver returned non-object JSON for {trial_id}")
        return payload


# ---------------------------------------------------------------------------
# Suite runner, bundle assembly, human summary & independent bundle verifier
# ---------------------------------------------------------------------------


def _utc_now_iso() -> str:
    return dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def render_failure_matrix_markdown(bundle: dict[str, Any]) -> str:
    lines = [
        "# AFL Two-Host Recovery Failure Matrix",
        "",
        f"- **Schema**: `{bundle.get('schema')}`",
        f"- **Revision**: `{bundle.get('revision')}`",
        f"- **Mode**: `{bundle.get('mode')}`",
        f"- **Verdict**: `{bundle.get('verdict')}` (`release_qualifying={bundle.get('release_qualifying')}`)",
        f"- **Generated UTC**: `{bundle.get('generated_utc')}`",
        "",
        "| Trial | Category | Status | Fault Witnessed | Recovery Mode | Witness Commits | Settlements | Resubmissions | Signed Receipt | Cleanup | Violations |",
        "| --- | --- | --- | --- | --- | ---: | ---: | ---: | --- | --- | --- |",
    ]
    for row in bundle.get("failure_matrix", []):
        v_text = ", ".join(row.get("violations", [])) or "none"
        lines.append(
            f"| `{row['trial_id']}` | `{row['category']}` | `{row['status']}` | "
            f"`{row['fault_witnessed']}` | `{row['recovery_mode']}` | "
            f"{row['witness_commits'] if row['witness_commits'] is not None else 'n/a'} | "
            f"{row['settlement_count'] if row['settlement_count'] is not None else 'n/a'} | "
            f"{row['resubmission_count'] if row['resubmission_count'] is not None else 'n/a'} | "
            f"`{row['signed_receipt_verified']}` | `{row['cleanup_confirmed']}` | `{v_text}` |"
        )
    if bundle.get("blockers"):
        lines.extend(["", "## Blockers", ""])
        for b in bundle["blockers"]:
            lines.append(f"- `{b}`")
    if bundle.get("topology_violations"):
        lines.extend(["", "## Topology Violations", ""])
        for tv in bundle["topology_violations"]:
            lines.append(f"- `{tv}`")
    lines.append("")
    return "\n".join(lines)


def render_human_summary(bundle: dict[str, Any]) -> str:
    claims = bundle.get("claims_scope", {})
    topo = bundle.get("topology_summary", {})
    passed = sum(1 for r in bundle.get("failure_matrix", []) if r["status"] == "pass")
    failed = sum(1 for r in bundle.get("failure_matrix", []) if r["status"] == "fail")
    excluded = sum(1 for r in bundle.get("failure_matrix", []) if r["status"] == "excluded")
    return (
        f"AFL Two-Host Recovery ({bundle.get('mode')}): verdict={bundle.get('verdict')} "
        f"(release_qualifying={bundle.get('release_qualifying')}); "
        f"trials passed={passed}, failed={failed}, excluded={excluded}; "
        f"distinct_machines={topo.get('distinct_machines_verified')}, "
        f"etcd={topo.get('etcd_status')}, "
        f"public_demo_excluded={claims.get('public_demo_excluded')}."
    )


def run_suite(
    *,
    mode: str,
    topology: dict[str, Any] | None,
    driver_factory: Callable[[dict[str, Any]], Any] | None = None,
    driver_path: Path | None = None,
) -> dict[str, Any]:
    """Execute the full GA 22 two-host recovery suite and emit a redacted bundle."""
    if mode not in {"mock_fixture", "live"}:
        raise ValueError(f"unsupported mode: {mode!r}")

    generated_utc = _utc_now_iso()
    runtime_pin = {}
    if isinstance(topology, dict) and isinstance(topology.get("runtime"), dict):
        rt = topology["runtime"]
        runtime_pin = {
            "af_version": rt.get("af_version"),
            "source_sha": rt.get("source_sha"),
            "af_binary_sha256": rt.get("af_binary_sha256"),
        }

    # Live mode fail-closed admission BEFORE any network/process touch.
    if mode == "live":
        blockers = validate_live_admission(topology, driver_path)
        if blockers:
            topo_valid = False
            topo_violations: list[str] = []
            topo_summary: dict[str, Any] = {
                "topology_valid": False,
                "distinct_machines_verified": False,
                "distinct_boot_ids_verified": False,
                "etcd_status": "not_evaluated_blocked",
            }
            if isinstance(topology, dict):
                topo_valid, topo_violations, topo_summary = validate_two_host_topology(topology)
            bundle = redact_evidence({
                "schema": EVIDENCE_SCHEMA,
                "revision": REVISION,
                "mode": "live",
                "verdict": "BLOCKED",
                "exit_code": EXIT_BLOCKED,
                "release_qualifying": False,
                "generated_utc": generated_utc,
                "runtime_pin": runtime_pin,
                "topology_summary": topo_summary,
                "topology_violations": topo_violations,
                "blockers": blockers,
                "failure_matrix": [],
                "trials": [],
                "claims_scope": {
                    "two_host_recovery_qualified": False,
                    "etcd_coordination_qualified": False,
                    "etcd_coordination_excluded_reason": "blocked_before_execution",
                    "public_demo_excluded": True,
                },
            })
            leaks = scan_for_redaction_leaks(bundle)
            bundle["redaction_audit"] = {"clean": len(leaks) == 0, "violations": leaks}
            bundle["human_summary"] = render_human_summary(bundle)
            return bundle

    assert topology is not None
    topo_valid, topo_violations, topo_summary = validate_two_host_topology(topology)
    if not topo_valid:
        bundle = redact_evidence({
            "schema": EVIDENCE_SCHEMA,
            "revision": REVISION,
            "mode": mode,
            "verdict": "FAIL",
            "exit_code": EXIT_FAIL,
            "release_qualifying": False,
            "generated_utc": generated_utc,
            "runtime_pin": runtime_pin,
            "topology_summary": topo_summary,
            "topology_violations": topo_violations,
            "blockers": [],
            "failure_matrix": [],
            "trials": [],
            "claims_scope": {
                "two_host_recovery_qualified": False,
                "etcd_coordination_qualified": False,
                "etcd_coordination_excluded_reason": "topology_validation_failed",
                "public_demo_excluded": True,
            },
        })
        leaks = scan_for_redaction_leaks(bundle)
        bundle["redaction_audit"] = {"clean": len(leaks) == 0, "violations": leaks}
        bundle["human_summary"] = render_human_summary(bundle)
        return bundle

    if driver_factory is not None:
        driver = driver_factory(topology)
    elif mode == "live":
        assert driver_path is not None
        driver = SubprocessLiveDriver(driver_path, topology)
    else:
        raise ValueError("mock_fixture mode requires driver_factory")

    matrix: list[dict[str, Any]] = []
    trials: list[dict[str, Any]] = []
    try:
        for trial_id in TRIAL_ORDER:
            try:
                obs = driver.run_trial(trial_id)
                row, record = evaluate_trial(trial_id, obs, topology)
            except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as exc:
                safe_err = redact_string(str(exc))
                row = {
                    "trial_id": trial_id,
                    "category": (
                        "optional_fenced_etcd_coordinator"
                        if trial_id == "etcd_fenced_coordinator"
                        else "core_two_host_recovery"
                    ),
                    "status": "fail",
                    "fault_injected": None,
                    "fault_witnessed": False,
                    "recovery_mode": "driver_error",
                    "witness_commits": None,
                    "settlement_count": None,
                    "resubmission_count": None,
                    "signed_receipt_verified": False,
                    "cleanup_confirmed": False,
                    "elapsed_s": 0.0,
                    "violations": [f"driver_error:{safe_err}"],
                }
                record = redact_evidence({
                    "trial_id": trial_id,
                    "status": "fail",
                    "violations": [f"driver_error:{safe_err}"],
                })
            matrix.append(row)
            trials.append(record)
    finally:
        driver.close()

    any_failed = any(row["status"] == "fail" for row in matrix)
    etcd_row = next((row for row in matrix if row["trial_id"] == "etcd_fenced_coordinator"), None)
    etcd_advertised = bool((topology.get("etcd") or {}).get("advertised") is True)
    etcd_qualified = bool(
        mode == "live"
        and not any_failed
        and etcd_advertised
        and etcd_row is not None
        and etcd_row["status"] == "pass"
    )
    etcd_excl_reason = (
        None
        if etcd_advertised
        else "etcd_coordination_not_advertised"
    )

    verdict = "FAIL" if any_failed else "PASS"
    exit_code = EXIT_FAIL if any_failed else EXIT_PASS
    release_qualifying = bool(mode == "live" and verdict == "PASS")

    bundle = redact_evidence({
        "schema": EVIDENCE_SCHEMA,
        "revision": REVISION,
        "mode": mode,
        "verdict": verdict,
        "exit_code": exit_code,
        "release_qualifying": release_qualifying,
        "generated_utc": generated_utc,
        "runtime_pin": runtime_pin,
        "topology_summary": topo_summary,
        "topology_violations": [],
        "blockers": [],
        "failure_matrix": matrix,
        "trials": trials,
        "claims_scope": {
            "two_host_recovery_qualified": release_qualifying,
            "etcd_coordination_qualified": etcd_qualified,
            "etcd_coordination_excluded_reason": etcd_excl_reason,
            "public_demo_excluded": True,
            "qualification_note": (
                "Live two-host release qualification passed on two distinct authorized hosts."
                if release_qualifying
                else "Mock two-host fixture run verifies automation invariants only; live two-host VM execution belongs to GA 28 under approved test capacity."
                if mode == "mock_fixture"
                else "Live run failed invariants and cannot qualify a release."
            ),
        },
    })
    leaks = scan_for_redaction_leaks(bundle)
    if leaks:
        bundle["verdict"] = "FAIL"
        bundle["exit_code"] = EXIT_FAIL
        bundle["release_qualifying"] = False
        bundle["claims_scope"]["two_host_recovery_qualified"] = False
        bundle["claims_scope"]["etcd_coordination_qualified"] = False
    bundle["redaction_audit"] = {"clean": len(leaks) == 0, "violations": leaks}
    if bundle["verdict"] == "PASS":
        ok_self, self_errs = verify_redacted_bundle(bundle)
        if not ok_self:
            bundle["verdict"] = "FAIL"
            bundle["exit_code"] = EXIT_FAIL
            bundle["release_qualifying"] = False
            bundle["claims_scope"]["two_host_recovery_qualified"] = False
            bundle["claims_scope"]["etcd_coordination_qualified"] = False
            bundle["redaction_audit"] = {
                "clean": False,
                "violations": [*leaks, *(f"post_redaction_verify:{e}" for e in self_errs)],
            }
    bundle["human_summary"] = render_human_summary(bundle)
    return bundle


def verify_redacted_bundle(bundle: Any) -> tuple[bool, list[str]]:
    """Independently verify a saved `af-two-host-recovery-evidence/1` bundle.

    Enforces schema/verdict consistency, `claims_scope` and `topology_summary`
    invariants, 1:1 `failure_matrix` <-> `trials` parity, exact integer counters,
    cryptographic Ed25519 verification of every core trial's `lease_grant` and
    `dispatch_receipt`, ambiguous safe-stop invariants, and zero redaction leaks.
    """
    errors: list[str] = []
    if not isinstance(bundle, dict):
        return False, ["bundle_not_object"]
    if bundle.get("schema") != EVIDENCE_SCHEMA:
        errors.append(f"unexpected_schema:{bundle.get('schema')!r}")
    if bundle.get("revision") != REVISION:
        errors.append(f"unexpected_revision:{bundle.get('revision')!r}")
    mode = bundle.get("mode")
    verdict = bundle.get("verdict")
    exit_code = bundle.get("exit_code")
    rq = bundle.get("release_qualifying")
    if mode not in {"mock_fixture", "live"}:
        errors.append(f"invalid_mode:{mode!r}")
    if verdict not in {"PASS", "FAIL", "BLOCKED"}:
        errors.append(f"invalid_verdict:{verdict!r}")
    expected_code = {"PASS": EXIT_PASS, "FAIL": EXIT_FAIL, "BLOCKED": EXIT_BLOCKED}.get(verdict)
    if not _is_exact_int(exit_code) or exit_code != expected_code:
        errors.append(f"exit_code_verdict_mismatch:{exit_code}!={expected_code}")
    if type(rq) is not bool:
        errors.append("release_qualifying_not_bool")
    if mode == "mock_fixture" and rq is not False:
        errors.append("mock_fixture_cannot_be_release_qualifying")
    if verdict != "PASS" and rq is not False:
        errors.append("non_pass_cannot_be_release_qualifying")
    if mode == "live" and verdict == "PASS" and rq is not True:
        errors.append("live_pass_must_set_release_qualifying")

    claims = bundle.get("claims_scope")
    if not isinstance(claims, dict):
        errors.append("claims_scope_missing_or_not_object")
        claims = {}
    else:
        if claims.get("public_demo_excluded") is not True:
            errors.append("public_demo_exclusion_missing")
        if type(claims.get("two_host_recovery_qualified")) is not bool:
            errors.append("claims_scope_two_host_recovery_qualified_not_bool")
        if type(claims.get("etcd_coordination_qualified")) is not bool:
            errors.append("claims_scope_etcd_coordination_qualified_not_bool")
        if mode == "mock_fixture" or verdict != "PASS":
            if claims.get("two_host_recovery_qualified") is not False:
                errors.append("non_qualifying_bundle_cannot_claim_two_host_recovery_qualified")
            if claims.get("etcd_coordination_qualified") is not False:
                errors.append("non_qualifying_bundle_cannot_claim_etcd_coordination_qualified")
        elif claims.get("two_host_recovery_qualified") is not True:
            errors.append("live_pass_must_claim_two_host_recovery_qualified")

    # Independent redaction leak scan over the entire bundle.
    leaks = scan_for_redaction_leaks(bundle)
    if leaks:
        errors.extend(leaks)

    matrix = bundle.get("failure_matrix")
    trials = bundle.get("trials")
    if not isinstance(matrix, list):
        errors.append("failure_matrix_not_list")
        return False, errors
    if not isinstance(trials, list):
        errors.append("trials_not_list")
        return False, errors

    if verdict == "PASS":
        redaction_audit = bundle.get("redaction_audit")
        if (
            not isinstance(redaction_audit, dict)
            or redaction_audit.get("clean") is not True
            or redaction_audit.get("violations") != []
        ):
            errors.append("pass_without_clean_redaction_audit")
        if bundle.get("topology_violations"):
            errors.append("pass_with_topology_violations")
        if bundle.get("blockers"):
            errors.append("pass_with_blockers")

        topo = bundle.get("topology_summary")
        if not isinstance(topo, dict):
            errors.append("pass_missing_topology_summary")
            topo = {}
        if topo.get("topology_valid") is not True:
            errors.append("pass_without_topology_valid")
        if topo.get("distinct_machines_verified") is not True:
            errors.append("pass_without_distinct_machines_verified")
        if topo.get("distinct_boot_ids_verified") is not True:
            errors.append("pass_without_distinct_boot_ids_verified")

        c_mid_h = topo.get("coordinator_machine_id_sha256")
        w_mid_h = topo.get("worker_machine_id_sha256")
        if (
            not isinstance(c_mid_h, str)
            or not SHA256_PREF_RE.fullmatch(c_mid_h)
            or not isinstance(w_mid_h, str)
            or not SHA256_PREF_RE.fullmatch(w_mid_h)
            or c_mid_h == w_mid_h
        ):
            errors.append("pass_with_invalid_or_identical_machine_id_hashes")

        c_bid_h = topo.get("coordinator_boot_id_sha256")
        w_bid_h = topo.get("worker_boot_id_sha256")
        if (
            not isinstance(c_bid_h, str)
            or not SHA256_PREF_RE.fullmatch(c_bid_h)
            or not isinstance(w_bid_h, str)
            or not SHA256_PREF_RE.fullmatch(w_bid_h)
            or c_bid_h == w_bid_h
        ):
            errors.append("pass_with_invalid_or_identical_boot_id_hashes")

        if topo.get("dispatch_mode") != "remote":
            errors.append(f"pass_invalid_dispatch_mode:{topo.get('dispatch_mode')!r}")
        if topo.get("transport_scheme") != "http":
            errors.append(f"pass_invalid_transport_scheme:{topo.get('transport_scheme')!r}")
        t_port = topo.get("transport_port")
        if not _is_exact_int(t_port) or not (1 <= t_port <= 65535):
            errors.append(f"pass_invalid_transport_port:{t_port!r}")
        t_host_h = topo.get("transport_host_sha256")
        if not isinstance(t_host_h, str) or not SHA256_PREF_RE.fullmatch(t_host_h):
            errors.append("pass_missing_transport_host_sha256")
        if topo.get("transport_auth_mode") not in ALLOWED_AUTH_MODES:
            errors.append(f"pass_invalid_transport_auth_mode:{topo.get('transport_auth_mode')!r}")
        if topo.get("isolated_network") is not True or topo.get("authenticated_transport") is not True:
            errors.append("pass_without_authenticated_isolated_transport")

        pool_id = topo.get("pool_id")
        worker_fp = topo.get("worker_fingerprint")
        worker_vk = topo.get("worker_verifying_key")
        pinned_vk_sha = topo.get("pinned_worker_key_sha256")
        if not isinstance(pool_id, str) or not pool_id.strip():
            errors.append("pass_missing_pool_id")
        if not isinstance(worker_fp, str) or not worker_fp.strip():
            errors.append("pass_missing_worker_fingerprint")
        valid_worker_vk = False
        if not isinstance(worker_vk, str) or not worker_vk.strip():
            errors.append("pass_missing_worker_verifying_key")
        else:
            try:
                decode_verifying_key_b64(worker_vk)
                valid_worker_vk = True
            except ValueError:
                errors.append("pass_invalid_worker_verifying_key")
        if (
            not isinstance(pinned_vk_sha, str)
            or not SHA256_PREF_RE.fullmatch(pinned_vk_sha)
            or (isinstance(worker_vk, str) and worker_vk.strip() and sha256_text(worker_vk.strip()) != pinned_vk_sha)
        ):
            errors.append("pass_pinned_worker_key_sha256_mismatch")

        etcd_status = topo.get("etcd_status")
        if etcd_status not in {"excluded_not_advertised", "advertised_dedicated_fenced"}:
            errors.append(f"pass_invalid_etcd_status:{etcd_status!r}")

        observed_matrix_ids = [r.get("trial_id") if isinstance(r, dict) else None for r in matrix]
        observed_trial_ids = [t.get("trial_id") if isinstance(t, dict) else None for t in trials]
        if observed_matrix_ids != list(TRIAL_ORDER):
            errors.append("pass_missing_required_trial_matrix")
        if observed_trial_ids != list(TRIAL_ORDER):
            errors.append("pass_missing_required_trials")

        if observed_matrix_ids == list(TRIAL_ORDER) and observed_trial_ids == list(TRIAL_ORDER):
            for row, trial in zip(matrix, trials):
                tid = row["trial_id"]
                st = row.get("status")
                t_st = trial.get("status")
                if st != t_st:
                    errors.append(f"matrix_trial_status_mismatch:{tid}:{st}!={t_st}")
                if row.get("violations"):
                    errors.append(f"pass_row_has_violations:{tid}")
                if trial.get("violations"):
                    errors.append(f"pass_trial_has_violations:{tid}")

                if tid != "etcd_fenced_coordinator":
                    if st != "pass":
                        errors.append(f"core_trial_not_passed:{tid}:{st}")
                    for source_label, obj in (("matrix", row), ("trial", trial)):
                        wc = obj.get("witness_commits")
                        sc = obj.get("settlement_count")
                        rc = obj.get("resubmission_count")
                        if not _is_exact_int(wc) or wc != 1:
                            errors.append(f"core_{source_label}_witness_commits_not_one:{tid}:{wc}")
                        if not _is_exact_int(sc) or sc != 1:
                            errors.append(f"core_{source_label}_settlement_count_not_one:{tid}:{sc}")
                        if not _is_exact_int(rc) or rc != 0:
                            errors.append(f"core_{source_label}_resubmission_nonzero:{tid}:{rc}")
                        if obj.get("signed_receipt_verified") is not True:
                            errors.append(f"core_{source_label}_signed_receipt_unverified:{tid}")
                        if obj.get("fault_witnessed") is not True:
                            errors.append(f"core_{source_label}_fault_not_witnessed:{tid}")

                    if row.get("cleanup_confirmed") is not True:
                        errors.append(f"pass_row_cleanup_unconfirmed:{tid}")
                    if trial.get("pre_trial_clean_reset") is not True:
                        errors.append(f"trial_clean_reset_unconfirmed:{tid}")
                    t_cleanup = trial.get("cleanup")
                    if not isinstance(t_cleanup, dict):
                        errors.append(f"trial_cleanup_missing:{tid}")
                    else:
                        leftover_cnt = t_cleanup.get("leftover_owned_resources_count")
                        non_owned_cnt = t_cleanup.get("non_owned_touched_count")
                        if t_cleanup.get("cleanup_confirmed") is not True:
                            errors.append(f"trial_cleanup_unconfirmed:{tid}")
                        if not _is_exact_int(leftover_cnt) or leftover_cnt != 0:
                            errors.append(f"trial_leftover_owned_resources_nonzero:{tid}:{leftover_cnt}")
                        if not _is_exact_int(non_owned_cnt) or non_owned_cnt != 0:
                            errors.append(f"trial_non_owned_touched_nonzero:{tid}:{non_owned_cnt}")
                        if t_cleanup.get("non_owned_sentinel_preserved") is not True:
                            errors.append(f"trial_non_owned_sentinel_unconfirmed:{tid}")

                    # Cryptographically re-verify attached signed worker receipts.
                    we = trial.get("worker_evidence")
                    if not isinstance(we, dict):
                        errors.append(f"trial_worker_evidence_missing:{tid}")
                    else:
                        if not isinstance(we.get("input_sha256"), str) or not SHA256_PREF_RE.fullmatch(we["input_sha256"]):
                            errors.append(f"trial_worker_evidence_invalid_input_sha256:{tid}")
                        if not isinstance(we.get("adapter_digest"), str) or not SHA256_PREF_RE.fullmatch(we["adapter_digest"]):
                            errors.append(f"trial_worker_evidence_invalid_adapter_digest:{tid}")
                        if not isinstance(we.get("idempotency_key"), str) or not we["idempotency_key"]:
                            errors.append(f"trial_worker_evidence_missing_idempotency_key:{tid}")
                        if not _is_valid_usage(we.get("usage")):
                            errors.append(f"trial_worker_evidence_invalid_usage:{tid}")
                        if (
                            valid_worker_vk
                            and isinstance(pool_id, str)
                            and pool_id.strip()
                            and isinstance(worker_fp, str)
                            and worker_fp.strip()
                        ):
                            lease_errs = verify_lease_grant_receipt(
                                we.get("lease_grant"),
                                expected_pool_id=pool_id,
                                expected_worker_fingerprint=worker_fp,
                                pinned_verifying_key_b64=worker_vk,
                            )
                            for le in lease_errs:
                                errors.append(f"trial_bundle_verify:{tid}:{le}")
                            if (
                                isinstance(we.get("adapter_digest"), str)
                                and isinstance(we.get("idempotency_key"), str)
                                and we["idempotency_key"]
                            ):
                                disp_errs = verify_dispatch_result_receipt(
                                    we.get("dispatch_receipt"),
                                    expected_worker_fingerprint=worker_fp,
                                    expected_adapter_digest=we["adapter_digest"],
                                    expected_idempotency_key=we["idempotency_key"],
                                    pinned_verifying_key_b64=worker_vk,
                                    allow_failed_error=False,
                                    require_usage=True,
                                )
                                for de in disp_errs:
                                    errors.append(f"trial_bundle_verify:{tid}:{de}")
                                disp_obj = we.get("dispatch_receipt")
                                if isinstance(disp_obj, dict) and disp_obj.get("usage") != we.get("usage"):
                                    errors.append(f"trial_worker_evidence_usage_mismatch:{tid}")

                    # Verify trial-specific subchecks.
                    sub = trial.get("subchecks")
                    if not isinstance(sub, dict):
                        errors.append(f"trial_subchecks_missing:{tid}")
                    else:
                        disp_digest = (
                            we["dispatch_receipt"].get("result_digest")
                            if isinstance(we, dict) and isinstance(we.get("dispatch_receipt"), dict)
                            else None
                        )
                        if tid == "placement_and_wrong_target_rejection":
                            if sub.get("missing_target_rejected") is not True:
                                errors.append("bundle_placement_missing_target_not_rejected")
                            if sub.get("ineligible_target_rejected") is not True:
                                errors.append("bundle_placement_ineligible_target_not_rejected")
                            if not isinstance(sub.get("run_id"), str) or not sub["run_id"]:
                                errors.append("bundle_placement_missing_run_id")
                            if disp_digest and sub.get("result_digest") != disp_digest:
                                errors.append("bundle_placement_result_digest_mismatch")
                        elif tid in {"connection_loss_mid_run", "worker_restart_mid_run", "coordinator_restart_mid_run"}:
                            if not isinstance(sub.get("run_id"), str) or not sub["run_id"]:
                                errors.append(f"bundle_missing_run_id:{tid}")
                            if sub.get("reconcile_used") is not True:
                                errors.append(f"bundle_reconcile_not_used:{tid}")
                            rec_s = sub.get("recovery_elapsed_s")
                            if not isinstance(rec_s, (int, float)) or isinstance(rec_s, bool) or rec_s <= 0:
                                errors.append(f"bundle_invalid_recovery_elapsed:{tid}")
                            if disp_digest and sub.get("result_digest") != disp_digest:
                                errors.append(f"bundle_result_digest_mismatch:{tid}")
                        elif tid == "lost_reply_after_commit":
                            if sub.get("reconciled_initial_status") != "suspended_call":
                                errors.append("bundle_lost_reply_not_suspended_call")
                            if sub.get("reconciled_provider_path") != PROVIDER_RECONCILE_PATH:
                                errors.append("bundle_lost_reply_provider_path_mismatch")
                            if sub.get("reconciled_outcome") != "recovered":
                                errors.append("bundle_lost_reply_reconciled_outcome_mismatch")
                            if disp_digest and sub.get("reconciled_result_digest") != disp_digest:
                                errors.append("bundle_lost_reply_result_digest_mismatch")
                            if sub.get("ambiguous_observation") != "Unknown":
                                errors.append("bundle_ambiguous_observation_not_unknown")
                            if sub.get("ambiguous_outcome") != "unresolved_safe_stop":
                                errors.append("bundle_ambiguous_outcome_not_unresolved_safe_stop")
                            if sub.get("ambiguous_marked_recovered") is not False:
                                errors.append("bundle_ambiguous_marked_recovered_forbidden")
                            if sub.get("ambiguous_replay_attempted") is not False:
                                errors.append("bundle_ambiguous_replay_attempted_forbidden")
                            if sub.get("ambiguous_exposure_preserved") is not True:
                                errors.append("bundle_ambiguous_exposure_not_preserved")
                else:
                    # Conditional Etcd coordinator trial parity with topology & claims_scope.
                    if etcd_status == "excluded_not_advertised":
                        if st != "excluded":
                            errors.append(f"etcd_unadvertised_must_be_excluded:got_{st}")
                        if trial.get("included_in_claims") is not False:
                            errors.append("etcd_excluded_trial_cannot_be_in_claims")
                        if claims.get("etcd_coordination_qualified") is not False:
                            errors.append("etcd_excluded_cannot_claim_etcd_qualified")
                        if claims.get("etcd_coordination_excluded_reason") != "etcd_coordination_not_advertised":
                            errors.append("etcd_excluded_reason_mismatch")
                    elif etcd_status == "advertised_dedicated_fenced":
                        if st != "pass":
                            errors.append(f"etcd_advertised_must_pass:got_{st}")
                        for source_label, obj in (("matrix", row), ("trial", trial)):
                            wc = obj.get("witness_commits")
                            sc = obj.get("settlement_count")
                            rc = obj.get("resubmission_count")
                            if not _is_exact_int(wc) or wc != 1:
                                errors.append(f"etcd_{source_label}_witness_commits_not_one:{wc}")
                            if not _is_exact_int(sc) or sc != 1:
                                errors.append(f"etcd_{source_label}_settlement_count_not_one:{sc}")
                            if not _is_exact_int(rc) or rc != 0:
                                errors.append(f"etcd_{source_label}_resubmission_nonzero:{rc}")
                        if row.get("cleanup_confirmed") is not True:
                            errors.append("pass_row_cleanup_unconfirmed:etcd_fenced_coordinator")
                        if trial.get("pre_trial_clean_reset") is not True:
                            errors.append("trial_clean_reset_unconfirmed:etcd_fenced_coordinator")
                        t_cleanup = trial.get("cleanup")
                        if not isinstance(t_cleanup, dict) or t_cleanup.get("cleanup_confirmed") is not True:
                            errors.append("trial_cleanup_unconfirmed:etcd_fenced_coordinator")
                        else:
                            if not _is_exact_int(t_cleanup.get("leftover_owned_resources_count")) or t_cleanup["leftover_owned_resources_count"] != 0:
                                errors.append("trial_leftover_owned_resources_nonzero:etcd_fenced_coordinator")
                            if not _is_exact_int(t_cleanup.get("non_owned_touched_count")) or t_cleanup["non_owned_touched_count"] != 0:
                                errors.append("trial_non_owned_touched_nonzero:etcd_fenced_coordinator")
                            if t_cleanup.get("non_owned_sentinel_preserved") is not True:
                                errors.append("trial_non_owned_sentinel_unconfirmed:etcd_fenced_coordinator")
                        sub = trial.get("subchecks")
                        if not isinstance(sub, dict):
                            errors.append("trial_subchecks_missing:etcd_fenced_coordinator")
                        else:
                            for req_flag in (
                                "takeover_committed",
                                "stale_writer_rejected",
                                "revision_drift_alarm_emitted",
                                "projection_recovered",
                            ):
                                if sub.get(req_flag) is not True:
                                    errors.append(f"bundle_etcd_subcheck_failed:{req_flag}")
                        if mode == "live" and claims.get("etcd_coordination_qualified") is not True:
                            errors.append("live_etcd_pass_must_claim_etcd_qualified")
    elif verdict == "BLOCKED":
        if not bundle.get("blockers"):
            errors.append("blocked_without_blockers")

    return (len(errors) == 0), errors


# ---------------------------------------------------------------------------
# CLI entrypoint
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode",
        choices=("mock", "live"),
        help="Execution mode: offline mock fixture suite or fail-closed live two-host mode.",
    )
    parser.add_argument(
        "--topology",
        type=Path,
        help="Path to JSON topology file (required in --mode live; optional override in --mode mock).",
    )
    parser.add_argument(
        "--driver",
        type=Path,
        help="Executable live two-host trial driver (required in --mode live).",
    )
    parser.add_argument(
        "--etcd-advertised",
        action="store_true",
        help="In --mode mock, enable the dedicated/fenced Etcd coordinator suite.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Write redacted af-two-host-recovery-evidence/1 JSON bundle to this path.",
    )
    parser.add_argument(
        "--summary-md",
        type=Path,
        help="Write Markdown failure matrix & summary to this path.",
    )
    parser.add_argument(
        "--verify-bundle",
        type=Path,
        help="Independently verify an existing redacted evidence JSON bundle and exit 0/1.",
    )
    args = parser.parse_args(argv)

    if args.verify_bundle is not None:
        raw = json.loads(args.verify_bundle.read_text(encoding="utf-8"))
        ok, errs = verify_redacted_bundle(raw)
        print(json.dumps({"verified": ok, "errors": errs}, indent=2))
        return EXIT_PASS if ok else EXIT_FAIL

    if args.mode is None:
        parser.error("specify --mode mock, --mode live, or --verify-bundle PATH")

    if args.mode == "mock":
        if args.topology is not None:
            topology = json.loads(args.topology.read_text(encoding="utf-8"))
            seed = hashlib.sha256(b"ga-22-mock-worker-seed-v1").digest()
        else:
            topology, seed = default_mock_topology(etcd_advertised=args.etcd_advertised)
        bundle = run_suite(
            mode="mock_fixture",
            topology=topology,
            driver_factory=lambda topo: MockTwoHostDriver(topo, seed),
        )
    else:
        topology = (
            json.loads(args.topology.read_text(encoding="utf-8"))
            if args.topology is not None and args.topology.is_file()
            else None
        )
        bundle = run_suite(
            mode="live",
            topology=topology,
            driver_path=args.driver,
        )

    rendered = json.dumps(bundle, indent=2, sort_keys=True) + "\n"
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(rendered, encoding="utf-8")
    if args.summary_md is not None:
        args.summary_md.parent.mkdir(parents=True, exist_ok=True)
        args.summary_md.write_text(render_failure_matrix_markdown(bundle), encoding="utf-8")
    print(rendered, end="")
    return int(bundle["exit_code"])


if __name__ == "__main__":
    raise SystemExit(main())
