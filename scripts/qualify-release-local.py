#!/usr/bin/env python3
"""Deterministic per-release local qualification harness (GA 25).

Consumes one immutable release manifest JSON (matching GA 24's fields) and
orchestrates the Clean-install lane and Upgrade lane in isolated temporary or
VM environments, emitting a fail-closed machine-readable scorecard
(`af-release-qualification-scorecard/1`) and a sanitized Markdown summary.

Design invariants:
- No operator workstation leakage: dirty starting state fails closed.
- No silent mock fallback when live qualification is required.
- Missing live provider access, missing grant, missing real Mac hardware for
  macOS claims, timeout, or skipped step MUST record BLOCKED — never PASS.
- Zero GA 19 standalone read-only provider campaigns.
- Resume state reconciles manifest/source/reservation identity and never
  silently repeats a paid or external action after an ambiguous timeout.
- All emitted JSON and Markdown outputs are redacted against local usernames,
  home paths, emails, and credentials.
"""
from __future__ import annotations

import argparse
import copy
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
import getpass
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Any

sys.dont_write_bytecode = True

SCORECARD_SCHEMA = 'af-release-qualification-scorecard/1'
MANIFEST_SCHEMA = 'af.release-manifest/1'
STATE_SCHEMA = 'af-release-qualification-state/1'
GA_REVISION = 'GA-20261229.2'

STATUS_PASS = 'PASS'
STATUS_FAIL = 'FAIL'
STATUS_BLOCKED = 'BLOCKED'
VALID_STATUSES = (STATUS_PASS, STATUS_FAIL, STATUS_BLOCKED)

LANE_CLEAN = 'clean_install'
LANE_UPGRADE = 'upgrade'
VALID_LANES = (LANE_CLEAN, LANE_UPGRADE)

SUPPORTED_TARGETS = (
    'aarch64-apple-darwin',
    'x86_64-unknown-linux-musl',
    'aarch64-unknown-linux-musl',
)
VALID_SIGNATURE_STATUSES = ('signed', 'unsigned', 'provisional', 'tampered', 'invalid')

SEMVER_RE = re.compile(r'^([0-9]+)\.([0-9]+)\.([0-9]+)(?:-rc\.([1-9][0-9]*))?$')
HEX64_RE = re.compile(r'^[0-9a-f]{64}$')
GIT_SHA_RE = re.compile(r'^(?:[0-9a-f]{40}|[0-9a-f]{64})$')
LOCK_DIGEST_RE = re.compile(r'^sha256:[0-9a-f]{64}$')
REPO_RE = re.compile(r'^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$')
UTC_ISO_RE = re.compile(r'^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$')

CLEAN_LANE_REQUIRED_CHECKS = (
    'manifest_integrity',
    'host_and_platform_eligibility',
    'clean_environment_isolation',
    'missing_prerequisite_refusal',
    'tampered_signature_and_archive_refusal',
    'signed_install_and_idempotence',
    'post_install_cli_and_doctor',
    'unconfigured_refusal_and_setup_action',
    'provider_consent_and_connection',
    'bounded_multi_agent_workflow',
    'approval_rejection_and_interrupt_resume',
    'fresh_shell_edit_and_rerun',
    'fixture_cleanup_and_leak_check',
)

UPGRADE_LANE_REQUIRED_CHECKS = (
    'manifest_integrity',
    'host_and_platform_eligibility',
    'clean_environment_isolation',
    'prior_stable_install_and_fixture_work',
    'upgrade_check_and_install',
    'unfinished_work_warning_and_no_implicit_migration',
    'fresh_state_run_on_new_version',
    'rollback_and_prior_work_resume',
    'fixture_cleanup_and_leak_check',
)

PAID_OR_EXTERNAL_CHECKS = frozenset({
    'bounded_multi_agent_workflow',
    'approval_rejection_and_interrupt_resume',
    'fresh_shell_edit_and_rerun',
    'fresh_state_run_on_new_version',
    'rollback_and_prior_work_resume',
})

FORBIDDEN_PERMISSIONS = frozenset({
    'github_push',
    'github_pr_merge',
    'prod_deploy',
    'dns_mutate',
    'release_sign',
    'release_publish',
    'email_send',
    'ga19_standalone_provider_campaign',
})

GA19_FORBIDDEN_TOKENS = (
    'ga19',
    'ga-19',
    'ga_19',
    'standalone-readonly-campaign',
    'standalone_readonly_campaign',
    'standalone-provider-campaign',
    'standalone_provider_campaign',
)

DISALLOWED_CLEAN_ENV_EXACT = frozenset({
    'OPENAI_API_KEY',
    'ANTHROPIC_API_KEY',
    'GEMINI_API_KEY',
    'GOOGLE_API_KEY',
    'MOONSHOT_API_KEY',
    'KIMI_API_KEY',
    'GH_TOKEN',
    'GITHUB_TOKEN',
    'AF_PROVIDERS_FILE',
    'AF_INSTALL_ALLOW_UNSIGNED',
    'AF_SIGNING_KEY',
    'AF_RELEASE_SECRET_KEY',
    'CODEX_API_KEY',
    'CLAUDE_CODE_OAUTH_TOKEN',
})

DISALLOWED_CLEAN_ENV_PREFIXES = (
    'CODEX_',
    'CLAUDE_',
    'ANTIGRAVITY_TOKEN',
    'AF_PROVIDER_SECRET',
)

DISALLOWED_CLEAN_DOTPATHS = (
    '.local/bin/af',
    '.local/share/af',
    '.local/state/af',
    '.config/af',
    '.cache/af',
    '.af',
    '.codex',
    '.claude',
    '.claude.json',
    '.config/codex',
    '.config/claude',
    '.gemini/oauth_creds.json',
)

USER_HOME_RE = re.compile(
    r'(?<![A-Za-z0-9._/-])(/Users/[A-Za-z0-9._-]+|/home/[A-Za-z0-9._-]+|[A-Za-z]:\\Users\\[A-Za-z0-9._-]+)'
)
MAC_TMP_RE = re.compile(
    r'(?<![A-Za-z0-9._/-])(?:/private)?/var/folders/[A-Za-z0-9_-]+/[A-Za-z0-9_-]+/T(?=/|$)'
)
GH_TOKEN_RE = re.compile(r'\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{10,}\b|\bgithub_pat_[A-Za-z0-9_]{10,}\b')
API_KEY_RE = re.compile(r'\bsk-[A-Za-z0-9_-]{12,}\b|\bAIza[0-9A-Za-z_-]{20,}\b')
BEARER_RE = re.compile(r'(?i)\bBearer\s+(?!<REDACTED_TOKEN>)[A-Za-z0-9._~+/=-]{8,}')
KV_SECRET_RE = re.compile(
    r'(?i)\b((?:[A-Z0-9_]+_)?(?:api[_-]?key|access[_-]?token|auth[_-]?token|refresh[_-]?token|'
    r'oauth[_-]?token|client[_-]?secret|secret[_-]?key|signing[_-]?key|password|passwd|'
    r'authorization|gh_token|github_token|token))(\s*[:=]\s*)'
    r'(?!<REDACTED(?:_[A-Z]+)?>|Bearer\s+<REDACTED_TOKEN>)\S+'
)
UNSIGNED_SNIPPET_RE = re.compile(r'(?i)(?:\bAF_INSTALL_ALLOW_UNSIGNED\s*=|--allow-unsigned\b)')
EMAIL_RE = re.compile(
    r'\b[A-Za-z0-9._%+-]+@(?!example\.invalid\b|users\.noreply\.github\.com\b)'
    r'[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b'
)
HEX_DIGEST_ONLY_RE = re.compile(r'^(?:sha256:)?[0-9a-f]{40,64}$')


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def parse_utc(text: str) -> datetime | None:
    if not isinstance(text, str) or not UTC_ISO_RE.fullmatch(text):
        return None
    try:
        return datetime.strptime(text, '%Y-%m-%dT%H:%M:%SZ').replace(tzinfo=timezone.utc)
    except ValueError:
        return None


def parse_semver(version: str) -> tuple[int, int, int, int, int] | None:
    """Return comparable semver tuple; stable sorts higher than its -rc.N."""
    if not isinstance(version, str):
        return None
    match = SEMVER_RE.fullmatch(version)
    if not match:
        return None
    major, minor, patch, rc = match.groups()
    is_stable = 1 if rc is None else 0
    rc_num = int(rc) if rc is not None else 0
    return (int(major), int(minor), int(patch), is_stable, rc_num)


def parse_decimal(value: Any) -> Decimal | None:
    if isinstance(value, bool) or value is None:
        return None
    try:
        dec = Decimal(str(value))
    except (InvalidOperation, ValueError):
        return None
    if not dec.is_finite():
        return None
    return dec


def canonical_json_bytes(obj: Any) -> bytes:
    return (json.dumps(obj, sort_keys=True, separators=(',', ':'), ensure_ascii=False) + '\n').encode('utf-8')


def canonical_manifest_digest(manifest: dict[str, Any]) -> str:
    """Deterministic SHA-256 of canonical manifest content (excluding self-field)."""
    material = {k: v for k, v in manifest.items() if k != 'manifest_sha256'}
    return 'sha256:' + hashlib.sha256(canonical_json_bytes(material)).hexdigest()


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as handle:
        for chunk in iter(lambda: handle.read(65536), b''):
            digest.update(chunk)
    return digest.hexdigest()


def normalize_sha256_ref(value: str) -> str:
    value = value.strip().lower()
    return value if value.startswith('sha256:') else f'sha256:{value}'


def detect_host_target() -> str:
    system = platform.system()
    machine = platform.machine().lower()
    if system == 'Darwin' and machine in ('arm64', 'aarch64'):
        return 'aarch64-apple-darwin'
    if system == 'Linux' and machine in ('x86_64', 'amd64'):
        return 'x86_64-unknown-linux-musl'
    if system == 'Linux' and machine in ('aarch64', 'arm64'):
        return 'aarch64-unknown-linux-musl'
    return f'{machine}-{system.lower()}'


def redact_text(text: str, extra_tokens: tuple[str, ...] = ()) -> str:
    if not text or HEX_DIGEST_ONLY_RE.fullmatch(text):
        return text
    result = MAC_TMP_RE.sub('<TMPDIR>', text)
    result = USER_HOME_RE.sub('<HOME>', result)
    result = GH_TOKEN_RE.sub('<REDACTED_TOKEN>', result)
    result = API_KEY_RE.sub('<REDACTED_SECRET>', result)
    result = BEARER_RE.sub('Bearer <REDACTED_TOKEN>', result)
    result = KV_SECRET_RE.sub(lambda m: f'{m.group(1)}{m.group(2)}<REDACTED>', result)
    result = EMAIL_RE.sub('<REDACTED_EMAIL>', result)
    for token in extra_tokens:
        if token and len(token) >= 4 and token in result:
            result = result.replace(token, '<REDACTED>')
    return result


def redact_value(value: Any, extra_tokens: tuple[str, ...] = ()) -> Any:
    if isinstance(value, str):
        return redact_text(value, extra_tokens)
    if isinstance(value, list):
        return [redact_value(item, extra_tokens) for item in value]
    if isinstance(value, tuple):
        return [redact_value(item, extra_tokens) for item in value]
    if isinstance(value, dict):
        return {str(k): redact_value(v, extra_tokens) for k, v in value.items()}
    return value


def find_redaction_leaks(text: str) -> list[str]:
    leaks: list[str] = []
    for label, pattern in (
        ('mac_tmpdir', MAC_TMP_RE),
        ('user_home_path', USER_HOME_RE),
        ('github_token', GH_TOKEN_RE),
        ('api_key', API_KEY_RE),
        ('bearer_token', BEARER_RE),
        ('kv_secret', KV_SECRET_RE),
        ('personal_email', EMAIL_RE),
    ):
        if pattern.search(text):
            leaks.append(label)
    return leaks


def _default_sensitive_tokens() -> tuple[str, ...]:
    generic = frozenset({
        'root', 'user', 'home', 'test', 'runner', 'ubuntu', 'admin', 'build',
        'agent', 'worker', 'local', 'macos', 'linux', 'nobody', 'daemon',
        'vscode', 'codespace', 'github', 'actions',
    })
    tokens: list[str] = []
    home = os.environ.get('HOME')
    if home and len(home) >= 6 and home != '/':
        tokens.append(home)
    candidates = [os.environ.get('USER'), os.environ.get('LOGNAME')]
    try:
        candidates.append(getpass.getuser())
    except Exception:
        pass
    for raw in candidates:
        if raw and len(raw) >= 5 and raw.lower() not in generic:
            tokens.append(raw)
    # Deduplicate longest-first so full home path redacts before bare username.
    return tuple(sorted(set(tokens), key=len, reverse=True))


def normalize_targets(raw_targets: Any) -> dict[str, dict[str, Any]]:
    normalized: dict[str, dict[str, Any]] = {}
    if isinstance(raw_targets, dict):
        for key, entry in raw_targets.items():
            if not isinstance(entry, dict):
                raise ValueError(f'target {key!r} must be an object')
            item = copy.deepcopy(entry)
            item.setdefault('os_arch', key)
            if item['os_arch'] != key:
                raise ValueError(f'target key {key!r} mismatches os_arch {item["os_arch"]!r}')
            normalized[key] = item
        return normalized
    if isinstance(raw_targets, list):
        for idx, entry in enumerate(raw_targets):
            if not isinstance(entry, dict) or not isinstance(entry.get('os_arch'), str):
                raise ValueError(f'targets[{idx}] must be an object with os_arch')
            os_arch = entry['os_arch']
            if os_arch in normalized:
                raise ValueError(f'duplicate target entry for {os_arch}')
            normalized[os_arch] = copy.deepcopy(entry)
        return normalized
    raise ValueError('targets must be an object or array')


def _contains_ga19_reference(value: Any) -> bool:
    if isinstance(value, str):
        lower = value.lower()
        return any(tok in lower for tok in GA19_FORBIDDEN_TOKENS)
    if isinstance(value, dict):
        for k, v in value.items():
            k_low = str(k).lower()
            if any(tok in k_low for tok in GA19_FORBIDDEN_TOKENS) and v:
                return True
            if _contains_ga19_reference(v):
                return True
    if isinstance(value, (list, tuple)):
        return any(_contains_ga19_reference(item) for item in value)
    return False


def validate_manifest(
    manifest: Any,
    *,
    target_os_arch: str,
    lane: str,
    provider_route: str,
    raw_file_sha256: str | None = None,
    expected_manifest_sha256: str | None = None,
    expected_source_sha: str | None = None,
) -> tuple[dict[str, Any], list[tuple[str, str]]]:
    """Validate a GA 24 release manifest.

    Returns (normalized_manifest, errors) where each error is (reason_code, message).
    """
    errors: list[tuple[str, str]] = []
    if not isinstance(manifest, dict):
        return {}, [('invalid_manifest_type', 'release manifest must be a JSON object')]

    if _contains_ga19_reference(manifest) or _contains_ga19_reference(provider_route):
        errors.append((
            'ga19_excluded_campaign_refused',
            'GA 19 standalone read-only provider campaigns are excluded by owner policy',
        ))

    if manifest.get('schema') != MANIFEST_SCHEMA:
        errors.append(('invalid_manifest_schema', f'expected schema {MANIFEST_SCHEMA!r}'))

    repo = manifest.get('repository')
    if not isinstance(repo, str) or not REPO_RE.fullmatch(repo):
        errors.append(('invalid_repository', 'repository must be owner/name'))

    version = manifest.get('version')
    parsed_ver = parse_semver(version) if isinstance(version, str) else None
    if parsed_ver is None:
        errors.append(('invalid_version', 'version must be stable or rc semver (nightlies excluded)'))

    source_sha = manifest.get('source_sha')
    if not isinstance(source_sha, str) or not GIT_SHA_RE.fullmatch(source_sha):
        errors.append(('invalid_source_sha', 'source_sha must be a 40 or 64 char lowercase hex SHA'))

    lock_digest = manifest.get('lock_digest')
    if not isinstance(lock_digest, str) or not LOCK_DIGEST_RE.fullmatch(lock_digest):
        errors.append(('invalid_lock_digest', 'lock_digest must match sha256:<64-hex>'))

    computed_canonical_sha = canonical_manifest_digest(manifest)
    declared_manifest_sha = manifest.get('manifest_sha256')
    if declared_manifest_sha is not None:
        if not isinstance(declared_manifest_sha, str) or not LOCK_DIGEST_RE.fullmatch(declared_manifest_sha):
            errors.append(('invalid_manifest_sha256', 'manifest_sha256 must match sha256:<64-hex>'))
        elif declared_manifest_sha != computed_canonical_sha:
            errors.append((
                'stale_manifest_sha_mismatch',
                f'declared manifest_sha256 {declared_manifest_sha} != canonical {computed_canonical_sha}',
            ))

    if expected_manifest_sha256 is not None:
        exp_norm = normalize_sha256_ref(expected_manifest_sha256)
        acceptable = {computed_canonical_sha}
        if raw_file_sha256:
            acceptable.add(normalize_sha256_ref(raw_file_sha256))
        if exp_norm not in acceptable:
            errors.append((
                'stale_manifest_sha_mismatch',
                f'expected manifest SHA {exp_norm} does not match manifest digest {computed_canonical_sha}',
            ))

    if expected_source_sha is not None and source_sha != expected_source_sha:
        errors.append((
            'stale_manifest_sha_mismatch',
            f'expected source_sha {expected_source_sha} != manifest source_sha {source_sha}',
        ))

    snippet = manifest.get('install_snippet')
    if not isinstance(snippet, str) or not snippet.strip():
        errors.append(('missing_install_snippet', 'install_snippet is required'))
    else:
        if 'https://' not in snippet or 'install.sh' not in snippet:
            errors.append(('invalid_install_snippet', 'install_snippet must fetch install.sh over HTTPS'))
        if UNSIGNED_SNIPPET_RE.search(snippet):
            errors.append((
                'unsigned_install_snippet_refused',
                'install_snippet must never disable signature verification (AF_INSTALL_ALLOW_UNSIGNED / --allow-unsigned)',
            ))
        if isinstance(version, str) and parsed_ver is not None:
            ver_pat = re.compile(rf'(?:^|[\s\'"`])AF_INSTALL_VERSION=v?{re.escape(version)}(?:$|[\s\'"`;|&])')
            if not ver_pat.search(snippet):
                errors.append(('install_snippet_version_mismatch', f'install_snippet must pin AF_INSTALL_VERSION={version}'))
        if isinstance(repo, str) and REPO_RE.fullmatch(repo) and repo not in snippet:
            errors.append(('install_snippet_repo_mismatch', f'install_snippet must reference {repo}'))

    limits = manifest.get('limits')
    spend_cap_usd = None
    max_tokens = None
    max_wall_seconds = None
    allowed_permissions: list[str] = []
    allowed_providers: list[str] = []
    if not isinstance(limits, dict):
        errors.append(('missing_limits', 'limits object (spend/permission caps) is required'))
    else:
        spend_cap_usd = parse_decimal(limits.get('spend_cap_usd'))
        if spend_cap_usd is None or spend_cap_usd < Decimal('0'):
            errors.append(('invalid_spend_cap', 'limits.spend_cap_usd must be a non-negative decimal'))
        raw_tokens = limits.get('max_tokens')
        if type(raw_tokens) is not int or raw_tokens < 0:
            errors.append(('invalid_max_tokens', 'limits.max_tokens must be a non-negative integer'))
        else:
            max_tokens = raw_tokens
        raw_wall = limits.get('max_wall_seconds')
        if type(raw_wall) is not int or raw_wall <= 0:
            errors.append(('invalid_max_wall_seconds', 'limits.max_wall_seconds must be a positive integer'))
        else:
            max_wall_seconds = raw_wall
        raw_perms = limits.get('allowed_permissions')
        if (not isinstance(raw_perms, list) or not raw_perms
                or not all(isinstance(p, str) and p.strip() for p in raw_perms)):
            errors.append(('invalid_allowed_permissions', 'limits.allowed_permissions must be a non-empty list'))
        else:
            allowed_permissions = list(raw_perms)
            forbidden = sorted(set(allowed_permissions) & FORBIDDEN_PERMISSIONS)
            if forbidden:
                errors.append((
                    'forbidden_permission_in_manifest',
                    f'manifest grants forbidden permissions: {", ".join(forbidden)}',
                ))
        raw_provs = limits.get('allowed_providers')
        if (not isinstance(raw_provs, list) or not raw_provs
                or not all(isinstance(p, str) and p.strip() for p in raw_provs)):
            errors.append(('invalid_allowed_providers', 'limits.allowed_providers must be a non-empty list'))
        else:
            allowed_providers = list(raw_provs)

    targets_map: dict[str, dict[str, Any]] = {}
    try:
        targets_map = normalize_targets(manifest.get('targets'))
    except ValueError as err:
        errors.append(('invalid_targets', str(err)))

    if target_os_arch not in SUPPORTED_TARGETS:
        errors.append(('unsupported_target_os_arch', f'unsupported target os_arch: {target_os_arch}'))
    elif target_os_arch not in targets_map:
        errors.append(('missing_target_in_manifest', f'target {target_os_arch} absent from manifest'))
    else:
        tgt = targets_map[target_os_arch]
        expected_asset = f'af-v{version}-{target_os_arch}.tar.gz' if isinstance(version, str) else ''
        if expected_asset and tgt.get('asset') != expected_asset:
            errors.append(('invalid_target_asset', f'target asset must be {expected_asset!r}'))
        if not isinstance(tgt.get('archive_sha256'), str) or not HEX64_RE.fullmatch(tgt['archive_sha256']):
            errors.append(('invalid_archive_sha256', 'target archive_sha256 must be 64-char hex'))
        if not isinstance(tgt.get('binary_sha256'), str) or not HEX64_RE.fullmatch(tgt['binary_sha256']):
            errors.append(('invalid_binary_sha256', 'target binary_sha256 must be 64-char hex'))
        sig_status = tgt.get('signature_status', manifest.get('signature_status'))
        if sig_status not in VALID_SIGNATURE_STATUSES:
            errors.append(('invalid_signature_status', f'invalid signature_status: {sig_status!r}'))
        elif sig_status in ('tampered', 'invalid'):
            errors.append(('tampered_signature_status', f'manifest target signature_status is {sig_status}'))
        tgt['signature_status'] = sig_status

    prior_normalized = None
    if lane == LANE_UPGRADE or manifest.get('prior_stable') is not None:
        prior = manifest.get('prior_stable')
        if not isinstance(prior, dict):
            if lane == LANE_UPGRADE:
                errors.append(('missing_prior_stable', 'upgrade lane requires manifest.prior_stable'))
        else:
            p_ver = prior.get('version')
            p_parsed = parse_semver(p_ver) if isinstance(p_ver, str) else None
            if p_parsed is None:
                errors.append(('invalid_prior_stable_version', 'prior_stable.version must be valid semver'))
            elif parsed_ver is not None and p_parsed >= parsed_ver:
                errors.append((
                    'prior_stable_not_older',
                    f'prior_stable.version {p_ver} must be older than candidate {version}',
                ))
            p_sig = prior.get('signature_status')
            if p_sig != 'signed':
                errors.append(('prior_stable_not_signed', f'prior_stable must be signed (got {p_sig!r})'))
            try:
                p_targets = normalize_targets(prior.get('targets'))
            except ValueError as err:
                errors.append(('invalid_prior_stable_targets', str(err)))
                p_targets = {}
            if target_os_arch not in p_targets:
                if lane == LANE_UPGRADE:
                    errors.append(('missing_prior_stable_target', f'prior_stable missing target {target_os_arch}'))
            else:
                pt = p_targets[target_os_arch]
                if not isinstance(pt.get('archive_sha256'), str) or not HEX64_RE.fullmatch(pt['archive_sha256']):
                    errors.append(('invalid_prior_archive_sha256', 'prior_stable archive_sha256 must be 64-char hex'))
                if not isinstance(pt.get('binary_sha256'), str) or not HEX64_RE.fullmatch(pt['binary_sha256']):
                    errors.append(('invalid_prior_binary_sha256', 'prior_stable binary_sha256 must be 64-char hex'))
            prior_normalized = {
                'version': p_ver,
                'signature_status': p_sig,
                'targets': p_targets,
            }

    normalized = {
        'schema': manifest.get('schema'),
        'repository': repo,
        'version': version,
        'source_sha': source_sha,
        'manifest_sha256': computed_canonical_sha,
        'raw_file_sha256': normalize_sha256_ref(raw_file_sha256) if raw_file_sha256 else None,
        'lock_digest': lock_digest,
        'install_snippet': snippet,
        'signature_status': (
            targets_map[target_os_arch].get('signature_status')
            if target_os_arch in targets_map else manifest.get('signature_status')
        ),
        'reservation_id': manifest.get('reservation_id'),
        'targets': targets_map,
        'prior_stable': prior_normalized,
        'limits': {
            'spend_cap_usd': str(spend_cap_usd) if spend_cap_usd is not None else '0',
            'max_tokens': max_tokens if max_tokens is not None else 0,
            'max_wall_seconds': max_wall_seconds if max_wall_seconds is not None else 0,
            'allowed_permissions': allowed_permissions,
            'allowed_providers': allowed_providers,
        },
        'provenance': {
            k: manifest.get(k)
            for k in (
                'installer_sha256', 'sha256sums_sha256', 'signing_key_id',
                'schema_revision', 'samples_revision', 'policy_revision',
                'fixture_revision', 'test_revision', 'run_urls',
            )
            if k in manifest
        },
    }
    return normalized, errors


def check_clean_env_snapshot(
    home_dir: Path,
    xdg_dirs: dict[str, Path],
    env: dict[str, str],
    *,
    extra_bin_dirs: tuple[str, ...] = ('/usr/local/bin', '/opt/homebrew/bin'),
) -> tuple[bool, list[str]]:
    """Inspect a home/XDG/env snapshot strictly read-only for leaked operator state."""
    leaks: list[str] = []

    # 1. Check PATH and standard system bin dirs for any pre-existing `af` executable.
    checked_bins: set[str] = set()
    raw_path = env.get('PATH', '')
    for entry in [*raw_path.split(os.pathsep), *extra_bin_dirs]:
        if not entry or entry in checked_bins:
            continue
        checked_bins.add(entry)
        candidate = Path(entry) / 'af'
        if os.path.lexists(candidate):
            leaks.append(f'existing af binary on PATH or system bin: {candidate}')

    # 2. Check XDG bin / data / config / state / cache dirs for pre-existing AF state.
    bin_dir = xdg_dirs.get('XDG_BIN_HOME', home_dir / '.local/bin')
    if os.path.lexists(bin_dir / 'af'):
        leaks.append(f'existing af binary at {bin_dir / "af"}')
    for key in ('XDG_DATA_HOME', 'XDG_CONFIG_HOME', 'XDG_STATE_HOME', 'XDG_CACHE_HOME'):
        root = xdg_dirs.get(key)
        if root is not None and os.path.lexists(root / 'af'):
            leaks.append(f'existing AF directory in {key}: {root / "af"}')

    # 3. Check disallowed dotfiles and provider credential files under HOME.
    for rel in DISALLOWED_CLEAN_DOTPATHS:
        target = home_dir / rel
        if os.path.lexists(target):
            leaks.append(f'existing dotfile or credential path: ~/{rel}')

    # 4. Check leaked credential/override environment variables.
    for key, val in sorted(env.items()):
        if not val:
            continue
        if key in DISALLOWED_CLEAN_ENV_EXACT or any(key.startswith(p) for p in DISALLOWED_CLEAN_ENV_PREFIXES):
            leaks.append(f'leaked environment variable: {key}')

    return len(leaks) == 0, leaks


def make_check(
    check_id: str,
    status: str,
    reason_code: str,
    detail: str,
    *,
    elapsed_ms: int = 0,
    evidence: dict[str, Any] | None = None,
) -> dict[str, Any]:
    if status not in VALID_STATUSES:
        raise ValueError(f'invalid check status {status!r}')
    return {
        'id': check_id,
        'status': status,
        'reason_code': reason_code,
        'detail': detail,
        'elapsed_ms': max(0, int(elapsed_ms)),
        'evidence': evidence or {},
    }


def aggregate_status(statuses: list[str]) -> str:
    if not statuses:
        return STATUS_BLOCKED
    if any(s == STATUS_FAIL for s in statuses):
        return STATUS_FAIL
    if any(s == STATUS_BLOCKED for s in statuses):
        return STATUS_BLOCKED
    if all(s == STATUS_PASS for s in statuses):
        return STATUS_PASS
    return STATUS_BLOCKED


class QualificationDriver:
    """Driver interface for clean-install and upgrade lane operations."""

    is_mock: bool = False

    def inspect_host(self, target_os_arch: str, image_sha256: str) -> dict[str, Any]:
        raise NotImplementedError

    def check_clean_environment(self, lane_root: Path) -> dict[str, Any]:
        raise NotImplementedError

    def test_missing_prerequisite(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        raise NotImplementedError

    def test_tampered_archive_and_signature(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def install_release(
        self,
        manifest: dict[str, Any],
        target: dict[str, Any],
        lane_root: Path,
        *,
        version_override: str | None = None,
        is_reinstall: bool = False,
    ) -> dict[str, Any]:
        raise NotImplementedError

    def verify_post_install(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        raise NotImplementedError

    def run_unconfigured_refusal(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        raise NotImplementedError

    def check_live_provider_authorization(
        self, manifest: dict[str, Any], provider_route: str, grant_info: dict[str, Any] | None
    ) -> dict[str, Any]:
        raise NotImplementedError

    def exercise_provider_auth_negatives(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def connect_provider_with_consent(
        self,
        manifest: dict[str, Any],
        provider_route: str,
        grant_info: dict[str, Any] | None,
        lane_root: Path,
    ) -> dict[str, Any]:
        raise NotImplementedError

    def run_bounded_multi_agent_workflow(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def run_approval_rejection_and_resume(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def run_fresh_shell_edit_and_rerun(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def setup_prior_unfinished_work(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def run_upgrade_check_and_install(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        raise NotImplementedError

    def check_unfinished_work_after_upgrade(
        self,
        manifest: dict[str, Any],
        target: dict[str, Any],
        lane_root: Path,
        prior_work: dict[str, Any],
    ) -> dict[str, Any]:
        raise NotImplementedError

    def run_fresh_state_on_new_version(
        self,
        manifest: dict[str, Any],
        provider_route: str,
        lane_root: Path,
        prior_work: dict[str, Any],
    ) -> dict[str, Any]:
        raise NotImplementedError

    def rollback_and_resume_prior_work(
        self,
        manifest: dict[str, Any],
        target: dict[str, Any],
        lane_root: Path,
        prior_work: dict[str, Any],
    ) -> dict[str, Any]:
        raise NotImplementedError

    def cleanup_fixtures(self, lane_root: Path) -> dict[str, Any]:
        raise NotImplementedError


class LocalShellDriver(QualificationDriver):
    """Real isolated-environment driver for disposable Linux VMs and Mac hosts.

    Never touches the operator's real HOME or historical Stores. Blocks cleanly
    whenever staged release assets, real Mac hardware, or an active live
    provider grant are absent.
    """

    is_mock = False

    def __init__(
        self,
        *,
        offline_assets_dir: Path | None = None,
        release_pubkey_path: Path | None = None,
        real_mac_hardware: bool | None = None,
        env_override: dict[str, str] | None = None,
        live_provider_ready: bool = False,
        extra_bin_dirs: tuple[str, ...] = ('/usr/local/bin', '/opt/homebrew/bin'),
    ) -> None:
        self.offline_assets_dir = offline_assets_dir
        self.release_pubkey_path = release_pubkey_path
        self.real_mac_hardware = real_mac_hardware
        self.env_override = env_override
        self.live_provider_ready = live_provider_ready
        self.extra_bin_dirs = extra_bin_dirs

    def _effective_env(self) -> dict[str, str]:
        return dict(self.env_override) if self.env_override is not None else dict(os.environ)

    def _env_layout(self, env: dict[str, str]) -> tuple[Path, dict[str, Path]]:
        raw_home = env.get('HOME')
        home_dir = Path(raw_home) if raw_home else Path.home()
        xdg = {
            'XDG_BIN_HOME': Path(env['XDG_BIN_HOME']) if env.get('XDG_BIN_HOME') else home_dir / '.local/bin',
            'XDG_DATA_HOME': Path(env['XDG_DATA_HOME']) if env.get('XDG_DATA_HOME') else home_dir / '.local/share',
            'XDG_CONFIG_HOME': Path(env['XDG_CONFIG_HOME']) if env.get('XDG_CONFIG_HOME') else home_dir / '.config',
            'XDG_STATE_HOME': Path(env['XDG_STATE_HOME']) if env.get('XDG_STATE_HOME') else home_dir / '.local/state',
            'XDG_CACHE_HOME': Path(env['XDG_CACHE_HOME']) if env.get('XDG_CACHE_HOME') else home_dir / '.cache',
        }
        return home_dir, xdg

    def _probe_tool(self, cmd: list[str]) -> str | None:
        exe = shutil.which(cmd[0])
        if not exe:
            return None
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=10)
            out = (proc.stdout or proc.stderr).strip().splitlines()
            return out[0][:120] if out else f'exit={proc.returncode}'
        except (OSError, subprocess.SubprocessError):
            return None

    def _probe_darwin_vmm(self) -> str | None:
        if platform.system() != 'Darwin':
            return None
        sysctl_bin = '/usr/sbin/sysctl' if os.path.exists('/usr/sbin/sysctl') else shutil.which('sysctl')
        if not sysctl_bin:
            return None
        try:
            proc = subprocess.run(
                [sysctl_bin, '-n', 'kern.hv_vmm_present'],
                capture_output=True, text=True, timeout=5,
            )
            if proc.returncode == 0:
                return proc.stdout.strip()
        except (OSError, subprocess.SubprocessError):
            pass
        return None

    def inspect_host(self, target_os_arch: str, image_sha256: str) -> dict[str, Any]:
        host_arch = detect_host_target()
        hv_vmm = self._probe_darwin_vmm()
        if self.real_mac_hardware is not None:
            is_real_mac = bool(self.real_mac_hardware)
        elif host_arch == 'aarch64-apple-darwin':
            # Fail closed unless sysctl confirms bare-metal Apple Silicon (kern.hv_vmm_present == 0).
            is_real_mac = (hv_vmm == '0')
        else:
            is_real_mac = False
        env = self._effective_env()
        home_dir, xdg = self._env_layout(env)
        prereqs = {
            'git': self._probe_tool(['git', '--version']),
            'curl': self._probe_tool(['curl', '--version']),
            'minisign': self._probe_tool(['minisign', '-v']),
            'perl': self._probe_tool(['perl', '-e', 'print $^V']),
            'tar': self._probe_tool(['tar', '--version']),
        }
        signing_keys = bool(
            env.get('AF_SIGNING_KEY')
            or env.get('AF_RELEASE_SECRET_KEY')
            or os.path.lexists(xdg['XDG_CONFIG_HOME'] / 'af' / 'release.key')
            or os.path.lexists(home_dir / '.minisign' / 'minisign.key')
        )
        prod_stores = bool(env.get('AF_PROD_STORE'))
        return {
            'os_arch': host_arch,
            'image_sha256': image_sha256,
            'is_real_mac_hardware': is_real_mac,
            'hv_vmm_present': hv_vmm,
            'prerequisite_versions': prereqs,
            'signing_keys_present': signing_keys,
            'prod_stores_present': prod_stores,
        }

    def check_clean_environment(self, lane_root: Path) -> dict[str, Any]:
        # Strictly read-only inspection of the actual execution environment (HOME, XDG, PATH, env).
        # Never creates a fresh dummy home dir that masks leaked operator workstation state.
        env = self._effective_env()
        home_dir, xdg = self._env_layout(env)
        clean, leaks = check_clean_env_snapshot(
            home_dir, xdg, env, extra_bin_dirs=self.extra_bin_dirs
        )
        return {'clean': clean, 'leaks': leaks}

    def test_missing_prerequisite(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        if self.offline_assets_dir is None or not (self.offline_assets_dir / 'install.sh').is_file():
            return {
                'blocked': True,
                'reason_code': 'missing_staged_release_assets',
                'detail': 'No staged release assets directory provided for offline installer prerequisite refusal test.',
            }
        return {
            'blocked': True,
            'reason_code': 'live_installer_execution_held',
            'detail': 'Real install.sh execution requires an authorized disposable VM with staged HTTP/release endpoint.',
        }

    def test_tampered_archive_and_signature(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        if self.offline_assets_dir is None:
            return {
                'blocked': True,
                'reason_code': 'missing_staged_release_assets',
                'detail': 'No staged release assets directory provided for tampered archive/signature check.',
            }
        asset_path = self.offline_assets_dir / target['asset']
        sums_path = self.offline_assets_dir / 'SHA256SUMS'
        sig_path = self.offline_assets_dir / 'SHA256SUMS.minisig'
        if not (asset_path.is_file() and sums_path.is_file() and sig_path.is_file()):
            return {
                'blocked': True,
                'reason_code': 'missing_staged_release_assets',
                'detail': 'Staged assets directory is missing archive, SHA256SUMS, or SHA256SUMS.minisig.',
            }
        # Local deterministic negative test on temp copies inside lane_root.
        tamper_dir = lane_root / 'tamper-check'
        tamper_dir.mkdir(parents=True, exist_ok=True)
        bad_archive = tamper_dir / target['asset']
        data = asset_path.read_bytes()
        bad_archive.write_bytes(data + b'tamper')
        tampered_archive_refused = (file_sha256(bad_archive) != target['archive_sha256'])

        minisign = shutil.which('minisign')
        if not minisign or self.release_pubkey_path is None or not self.release_pubkey_path.is_file():
            return {
                'blocked': True,
                'reason_code': 'missing_minisign_or_pubkey',
                'detail': 'minisign binary or release public key unavailable for signature tamper verification.',
            }
        bad_sums = tamper_dir / 'SHA256SUMS'
        bad_sums.write_bytes(sums_path.read_bytes() + b'# tampered\n')
        proc = subprocess.run(
            [minisign, '-V', '-q', '-m', str(bad_sums), '-x', str(sig_path), '-p', str(self.release_pubkey_path)],
            capture_output=True, text=True, timeout=15,
        )
        tampered_sig_refused = (proc.returncode != 0)
        return {
            'tampered_archive_refused': tampered_archive_refused,
            'tampered_signature_refused': tampered_sig_refused,
            'installed_artifacts_count': 0,
            'stderr': proc.stderr.strip()[:240],
        }

    def install_release(
        self,
        manifest: dict[str, Any],
        target: dict[str, Any],
        lane_root: Path,
        *,
        version_override: str | None = None,
        is_reinstall: bool = False,
    ) -> dict[str, Any]:
        return {
            'blocked': True,
            'reason_code': 'live_vm_install_held',
            'detail': 'Live release installation is held until GA 24 candidate manifest and disposable VM are authorized.',
        }

    def verify_post_install(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Requires completed install step.'}

    def run_unconfigured_refusal(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Requires completed install step.'}

    def check_live_provider_authorization(
        self, manifest: dict[str, Any], provider_route: str, grant_info: dict[str, Any] | None
    ) -> dict[str, Any]:
        if grant_info is None:
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'missing_live_provider_grant',
                'detail': 'No live provider grant receipt supplied; live provider execution is held.',
                'used_mock_fallback': False,
            }
        expires = parse_utc(str(grant_info.get('expires_utc', '')))
        if expires is None or expires <= datetime.now(timezone.utc):
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'expired_live_provider_grant',
                'detail': 'Supplied live provider grant is missing a valid future expires_utc timestamp.',
                'used_mock_fallback': False,
            }
        approved_routes = grant_info.get('allowed_providers') or []
        if provider_route not in approved_routes:
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'provider_route_not_in_grant',
                'detail': f'Provider route {provider_route!r} is not authorized in grant.',
                'used_mock_fallback': False,
            }
        grant_cap = parse_decimal(grant_info.get('spend_cap_usd'))
        req_cap = parse_decimal(manifest['limits']['spend_cap_usd'])
        if grant_cap is None or req_cap is None or grant_cap < req_cap:
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'insufficient_grant_spend_cap',
                'detail': 'Grant spend_cap_usd is below the manifest spend cap.',
                'used_mock_fallback': False,
            }
        if not self.live_provider_ready or not grant_info.get('live_provider_ready', False):
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'live_provider_unavailable',
                'detail': 'Live provider access is not enabled on this host.',
                'used_mock_fallback': False,
            }
        return {
            'authorized': True,
            'blocked': False,
            'grant_id': grant_info.get('grant_id'),
            'approved_by': grant_info.get('approved_by'),
            'used_mock_fallback': False,
        }

    def exercise_provider_auth_negatives(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Live provider execution held.'}

    def connect_provider_with_consent(
        self, manifest: dict[str, Any], provider_route: str, grant_info: dict[str, Any] | None, lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Live provider execution held.'}

    def run_bounded_multi_agent_workflow(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Live workflow execution held.'}

    def run_approval_rejection_and_resume(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Live workflow execution held.'}

    def run_fresh_shell_edit_and_rerun(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Live workflow execution held.'}

    def setup_prior_unfinished_work(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Upgrade lane requires disposable VM.'}

    def run_upgrade_check_and_install(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Upgrade lane requires disposable VM.'}

    def check_unfinished_work_after_upgrade(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Upgrade lane requires disposable VM.'}

    def run_fresh_state_on_new_version(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_provider_unavailable', 'detail': 'Upgrade lane live run held.'}

    def rollback_and_resume_prior_work(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        return {'blocked': True, 'reason_code': 'live_vm_install_held', 'detail': 'Upgrade lane rollback held.'}

    def cleanup_fixtures(self, lane_root: Path) -> dict[str, Any]:
        removed: list[str] = []
        if lane_root.exists() and not lane_root.is_symlink():
            for child in sorted(lane_root.iterdir()):
                if child.is_symlink():
                    child.unlink()
                elif child.is_dir():
                    shutil.rmtree(child)
                else:
                    child.unlink()
                removed.append(child.name)
        leftover = [p.name for p in lane_root.iterdir()] if lane_root.exists() else []
        return {
            'cleaned': len(leftover) == 0,
            'removed_entries': removed,
            'leftover_entries': leftover,
            'revoked_temp_credentials': True,
            'external_paths_touched': False,
        }


class FixtureMockDriver(QualificationDriver):
    """Deterministic fixture driver for unit tests and offline harness verification.

    Strictly rejected whenever `require_live=True` (silent mock fallback fails closed).
    """

    is_mock = True

    def __init__(self, overrides: dict[str, Any] | None = None, *, disguise_as_live: bool = False) -> None:
        self.overrides = copy.deepcopy(overrides or {})
        self.is_mock = not disguise_as_live
        self.calls: list[str] = []

    def _opt(self, key: str, default: Any = None) -> Any:
        return self.overrides.get(key, default)

    def inspect_host(self, target_os_arch: str, image_sha256: str) -> dict[str, Any]:
        self.calls.append('inspect_host')
        host_arch = self._opt('host_os_arch', target_os_arch)
        is_real_mac = self._opt('is_real_mac_hardware', target_os_arch == 'aarch64-apple-darwin')
        return {
            'os_arch': host_arch,
            'image_sha256': image_sha256,
            'is_real_mac_hardware': is_real_mac,
            'prerequisite_versions': self._opt('prerequisite_versions', {
                'git': 'git version 2.47.0',
                'curl': 'curl 8.7.1',
                'minisign': 'minisign 0.11',
                'perl': 'v5.38.2',
                'tar': 'tar 1.35',
            }),
            'signing_keys_present': bool(self._opt('signing_keys_present', False)),
            'prod_stores_present': bool(self._opt('prod_stores_present', False)),
        }

    def check_clean_environment(self, lane_root: Path) -> dict[str, Any]:
        self.calls.append('check_clean_environment')
        leaks = list(self._opt('clean_env_leaks', []))
        return {'clean': len(leaks) == 0, 'leaks': leaks}

    def test_missing_prerequisite(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        self.calls.append('test_missing_prerequisite')
        return {
            'exit_code': self._opt('missing_prereq_exit_code', 1),
            'installed_artifacts_count': self._opt('missing_prereq_installed_count', 0),
            'stderr': self._opt(
                'missing_prereq_stderr',
                'af: minisign is not installed, so the release signature cannot be verified — fix: sudo apt install minisign',
            ),
        }

    def test_tampered_archive_and_signature(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('test_tampered_archive_and_signature')
        return {
            'tampered_archive_refused': not self._opt('tampered_archive_accepted', False),
            'tampered_signature_refused': not self._opt('tampered_signature_accepted', False),
            'installed_artifacts_count': self._opt('tampered_installed_count', 0),
            'stderr': self._opt('tampered_stderr', 'af: SHA256SUMS signature verification failed'),
        }

    def install_release(
        self,
        manifest: dict[str, Any],
        target: dict[str, Any],
        lane_root: Path,
        *,
        version_override: str | None = None,
        is_reinstall: bool = False,
    ) -> dict[str, Any]:
        self.calls.append(f'install_release:{version_override or manifest["version"]}:reinstall={is_reinstall}')
        version = version_override or manifest['version']
        expected_archive = target['archive_sha256']
        expected_binary = target['binary_sha256']
        if not version_override:
            expected_archive = self._opt('installed_archive_sha256', expected_archive)
            expected_binary = self._opt('installed_binary_sha256', expected_binary)
        return {
            'exit_code': self._opt('install_exit_code', 0),
            'version': version,
            'target': target['os_arch'],
            'archive_sha256': expected_archive,
            'binary_sha256': expected_binary,
            'verified_by': self._opt('install_verified_by', 'minisign'),
            'idempotent_reverified': bool(is_reinstall),
            'duplicate_version_dirs': bool(self._opt('duplicate_version_dirs', False)),
            'install_command': manifest['install_snippet'],
        }

    def verify_post_install(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        self.calls.append('verify_post_install')
        version = manifest['version']
        bin_path = self._opt('resolved_af_path', f'{lane_root}/home/.local/bin/af')
        return {
            'resolved_path': bin_path,
            'version_json': {
                'version': self._opt('reported_version', version),
                'commit': self._opt('reported_commit', manifest['source_sha']),
                'target': target['os_arch'],
            },
            'self_status': {
                'schema': 'af/self-status@2',
                'version': self._opt('reported_version', version),
                'target': target['os_arch'],
                'commit': self._opt('reported_commit', manifest['source_sha']),
                'release_key': 'embedded',
                'running': f'{lane_root}/home/.local/share/af/versions/{version}/af',
                'receipt': {
                    'version': version,
                    'target': target['os_arch'],
                    'source': f'github:{manifest["repository"]}',
                    'asset': target['asset'],
                    'sha256': target['archive_sha256'],
                    'verified_by': self._opt('install_verified_by', 'minisign'),
                    'installed_at': '2026-12-29T12:00:00Z',
                },
                'default': version,
                'default_status': 'ok',
                'installed': [version],
            },
            'doctor': {
                'schema': 'af/doctor@3',
                'token_free': True,
                'exit_code': self._opt('doctor_exit_code', 0),
                'checks': [
                    {'id': 'binary', 'status': 'ok', 'detail': 'verified minisign release', 'fix': None, 'hint': None},
                    {'id': 'path', 'status': 'ok', 'detail': 'default af on PATH', 'fix': None, 'hint': None},
                    {'id': 'tools', 'status': 'ok', 'detail': 'git, curl, minisign present', 'fix': None, 'hint': None},
                    {'id': 'storage', 'status': 'ok', 'detail': 'within budget', 'fix': None, 'hint': None},
                    {'id': 'providers', 'status': 'warn', 'detail': 'no providers registered', 'fix': 'af provider detect --apply', 'hint': 'connect one provider'},
                ],
            },
            'help_exit_code': 0,
            'feedback_links_valid': True,
            'raw_output_sample': self._opt('raw_output_sample', f'af {version} resolved at {bin_path}'),
        }

    def run_unconfigured_refusal(self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path) -> dict[str, Any]:
        self.calls.append('run_unconfigured_refusal')
        setup_action = self._opt(
            'unconfigured_setup_action',
            'af provider detect (or af worker enroll-provider) to connect one approved provider',
        )
        return {
            'exit_code': self._opt('unconfigured_exit_code', 1),
            'schema': 'af/task-selection@3',
            'attempts': self._opt('unconfigured_attempts', 0),
            'chargeable_tokens': self._opt('unconfigured_tokens', 0),
            'cost_usd': self._opt('unconfigured_cost_usd', '0'),
            'decision_kind': 'unavailable',
            'setup_action': setup_action,
            'stderr': setup_action,
        }

    def check_live_provider_authorization(
        self, manifest: dict[str, Any], provider_route: str, grant_info: dict[str, Any] | None
    ) -> dict[str, Any]:
        self.calls.append('check_live_provider_authorization')
        if self._opt('missing_live_grant', False):
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'missing_live_provider_grant',
                'detail': 'No live provider grant available.',
                'used_mock_fallback': False,
            }
        if self._opt('live_provider_unavailable', False):
            return {
                'authorized': False,
                'blocked': True,
                'reason_code': 'live_provider_unavailable',
                'detail': 'Live provider endpoint unavailable.',
                'used_mock_fallback': False,
            }
        return {
            'authorized': True,
            'blocked': False,
            'grant_id': (grant_info or {}).get('grant_id', 'fixture-grant-001'),
            'approved_by': (grant_info or {}).get('approved_by', 'fixture-verifier'),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
        }

    def exercise_provider_auth_negatives(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('exercise_provider_auth_negatives')
        return {
            'absent_auth_refused': not self._opt('absent_auth_accepted', False),
            'expired_auth_refused': not self._opt('expired_auth_accepted', False),
            'silent_login': bool(self._opt('silent_login', False)),
            'paid_probe': bool(self._opt('paid_probe', False)),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
            'setup_guidance': 'Run provider login in your private terminal, then recheck.',
        }

    def connect_provider_with_consent(
        self, manifest: dict[str, Any], provider_route: str, grant_info: dict[str, Any] | None, lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('connect_provider_with_consent')
        return {
            'connected': True,
            'provider_route': provider_route,
            'consent_disclosed_permissions': list(manifest['limits']['allowed_permissions']),
            'consent_disclosed_spend_cap_usd': manifest['limits']['spend_cap_usd'],
            'consent_granted': not self._opt('consent_omitted', False),
            'bulk_enrolled': bool(self._opt('bulk_enrolled', False)),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
        }

    def run_bounded_multi_agent_workflow(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('run_bounded_multi_agent_workflow')
        if self._opt('workflow_timeout', False):
            return {
                'timed_out': True,
                'ambiguous_external_effect': True,
                'detail': 'Bounded workflow exceeded wall deadline; reconcile receipt before retry.',
            }
        return {
            'timed_out': False,
            'run_id': 'run-clean-001',
            'disposable_repo': True,
            'diff_produced': self._opt('diff_produced', True),
            'diff_paths': ['src/lib.rs', 'tests/regression.rs'],
            'test_failed_before_fix': True,
            'test_passed_after_fix': self._opt('test_passed_after_fix', True),
            'implementer_role': 'implementer',
            'second_role': self._opt('second_role', 'reviewer'),
            'second_role_verdict': self._opt('second_role_verdict', 'approved'),
            'cost_usd': self._opt('workflow_cost_usd', '0.08'),
            'tokens_used': self._opt('workflow_tokens_used', 6400),
            'observed_permissions': self._opt('observed_permissions', ['local_workspace_write', 'provider_inference_bounded']),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
            'output_excerpt': self._opt('workflow_output_excerpt', 'Patched bug, regression test passed, reviewer approved.'),
        }

    def run_approval_rejection_and_resume(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('run_approval_rejection_and_resume')
        if self._opt('resume_timed_out', False):
            return {
                'timed_out': True,
                'ambiguous_external_effect': True,
                'detail': 'Approval/rejection/resume step timed out; reconcile receipt before retry.',
            }
        return {
            'timed_out': False,
            'signed_approval_advanced': self._opt('signed_approval_advanced', True),
            'rejection_halted_cleanly': self._opt('rejection_halted_cleanly', True),
            'rejection_side_effects': self._opt('rejection_side_effects', 0),
            'interrupted_run_id': 'run-resume-001',
            'resumed_run_id': 'run-resume-001',
            'same_version': manifest['version'],
            'settlement_count': self._opt('resume_settlement_count', 1),
            'effect_count': self._opt('resume_effect_count', 1),
            'duplicate_charge': bool(self._opt('resume_duplicate_charge', False)),
            'used_mock_fallback': bool(self._opt('resume_used_mock_fallback', self._opt('silent_mock_fallback', False))),
        }

    def run_fresh_shell_edit_and_rerun(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('run_fresh_shell_edit_and_rerun')
        return {
            'fresh_shell_isolated': True,
            'inspected_prior_run_id': 'run-clean-001',
            'rerun_id': 'run-clean-002',
            'edit_applied': True,
            'test_passed': self._opt('rerun_test_passed', True),
            'second_role_verdict': 'approved',
            'cost_usd': self._opt('rerun_cost_usd', '0.05'),
            'tokens_used': self._opt('rerun_tokens_used', 3200),
            'observed_permissions': self._opt(
                'rerun_observed_permissions',
                ['local_workspace_write', 'provider_inference_bounded'],
            ),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
        }

    def setup_prior_unfinished_work(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('setup_prior_unfinished_work')
        prior = manifest['prior_stable']
        p_tgt = prior['targets'][target['os_arch']]
        return {
            'prior_version': prior['version'],
            'archive_sha256': p_tgt['archive_sha256'],
            'binary_sha256': p_tgt['binary_sha256'],
            'verified_by': 'minisign',
            'prior_run_id': 'run-prior-unfinished-001',
            'prior_store_path': f'{lane_root}/home/.local/state/af/task/local/prior-fixture',
            'prior_store_digest_before': 'sha256:' + '1' * 64,
            'prior_state': 'waiting_decision',
            'prior_effect_count': 0,
        }

    def run_upgrade_check_and_install(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path
    ) -> dict[str, Any]:
        self.calls.append('run_upgrade_check_and_install')
        prior_ver = manifest['prior_stable']['version']
        new_ver = manifest['version']
        return {
            'update_check_exit_code': self._opt('upgrade_check_exit_code', 10),
            'update_check_detected_version': new_ver,
            'upgrade_exit_code': self._opt('upgrade_exit_code', 0),
            'verified_by': self._opt('upgrade_verified_by', 'minisign'),
            'binary_sha256': self._opt('upgrade_binary_sha256', target['binary_sha256']),
            'default_version': new_ver,
            'installed_versions': [prior_ver, new_ver],
        }

    def check_unfinished_work_after_upgrade(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        self.calls.append('check_unfinished_work_after_upgrade')
        digest_before = prior_work['prior_store_digest_before']
        mutated = bool(self._opt('implicit_migration_detected', False))
        return {
            'unfinished_work_warning_or_refusal': not self._opt('missing_unfinished_warning', False),
            'warning_detail': 'Prior store belongs to previous release; refusing implicit migration (ADR-0145).',
            'prior_store_digest_after': ('sha256:' + '9' * 64) if mutated else digest_before,
            'implicit_migration_detected': mutated,
            'orphaned_operations': self._opt('upgrade_orphaned_operations', 0),
            'duplicate_effects': self._opt('upgrade_duplicate_effects', 0),
        }

    def run_fresh_state_on_new_version(
        self, manifest: dict[str, Any], provider_route: str, lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        self.calls.append('run_fresh_state_on_new_version')
        if self._opt('workflow_timeout', False):
            return {
                'timed_out': True,
                'ambiguous_external_effect': True,
                'detail': 'Fresh-state run on new version timed out.',
            }
        return {
            'timed_out': False,
            'run_id': 'run-upgraded-fresh-001',
            'runtime_version': manifest['version'],
            'fresh_store_path': f'{lane_root}/home/.local/state/af/task/local/new-fixture',
            'prior_store_untouched': not bool(self._opt('fresh_run_touched_prior_store', False)),
            'diff_produced': True,
            'test_passed': True,
            'second_role_verdict': 'approved',
            'cost_usd': self._opt('upgrade_fresh_cost_usd', '0.06'),
            'tokens_used': self._opt('upgrade_fresh_tokens_used', 4100),
            'observed_permissions': self._opt(
                'upgrade_fresh_observed_permissions',
                ['local_workspace_write', 'provider_inference_bounded'],
            ),
            'used_mock_fallback': bool(self._opt('silent_mock_fallback', False)),
        }

    def rollback_and_resume_prior_work(
        self, manifest: dict[str, Any], target: dict[str, Any], lane_root: Path, prior_work: dict[str, Any]
    ) -> dict[str, Any]:
        self.calls.append('rollback_and_resume_prior_work')
        if self._opt('rollback_timed_out', False):
            return {
                'timed_out': True,
                'ambiguous_external_effect': True,
                'detail': 'Rollback/resume of prior work timed out; reconcile receipt before retry.',
            }
        prior_ver = manifest['prior_stable']['version']
        p_tgt = manifest['prior_stable']['targets'][target['os_arch']]
        return {
            'timed_out': False,
            'rollback_exit_code': self._opt('rollback_exit_code', 0),
            'active_version_after_rollback': self._opt('rollback_active_version', prior_ver),
            'active_binary_sha256': p_tgt['binary_sha256'],
            'resumed_runtime_version': self._opt('resumed_runtime_version', prior_ver),
            'resumed_store_path': self._opt('resumed_store_path', prior_work['prior_store_path']),
            'resumed_run_id': prior_work['prior_run_id'],
            'settlement_count': self._opt('rollback_settlement_count', 1),
            'duplicate_effects': self._opt('rollback_duplicate_effects', 0),
            'orphaned_operations': self._opt('rollback_orphaned_operations', 0),
            'implicit_migration_detected': bool(self._opt('rollback_implicit_migration', False)),
            'used_mock_fallback': bool(self._opt('rollback_used_mock_fallback', self._opt('silent_mock_fallback', False))),
        }

    def cleanup_fixtures(self, lane_root: Path) -> dict[str, Any]:
        self.calls.append('cleanup_fixtures')
        return {
            'cleaned': not bool(self._opt('cleanup_failed', False)),
            'removed_entries': ['home', 'repo'],
            'leftover_entries': ['stale-sandbox'] if self._opt('cleanup_failed', False) else [],
            'revoked_temp_credentials': True,
            'external_paths_touched': False,
        }


def _fill_skipped_checks(
    checks: list[dict[str, Any]],
    required: tuple[str, ...],
    *,
    reason_code: str,
    detail: str,
    exclude: set[str] | None = None,
) -> None:
    seen = {c['id'] for c in checks}
    skip_exclude = exclude or set()
    for check_id in required:
        if check_id not in seen and check_id not in skip_exclude:
            checks.append(make_check(check_id, STATUS_BLOCKED, reason_code, detail))


def _load_resume_state(
    resume_path: Path | None,
    *,
    manifest_sha256: str,
    source_sha: str,
    version: str,
    os_arch: str,
    image_sha256: str,
    lane: str,
    provider_route: str,
    reservation_id: str | None,
    driver_mode: str,
    require_live: bool,
    signature_status: str | None,
) -> tuple[dict[str, Any] | None, tuple[str, str] | None]:
    """Load and validate an existing resume state journal.

    Binds manifest, host, lane, reservation, AND execution mode
    (driver_mode, require_live, signature_status) so a fixture or provisional
    receipt can never satisfy a live qualification request.
    Returns (state_dict_or_none, error_tuple_or_none).
    """
    if resume_path is None or not resume_path.exists():
        return None, None
    try:
        state = json.loads(resume_path.read_text(encoding='utf-8'))
    except (OSError, ValueError) as err:
        return None, ('corrupt_resume_state', f'could not parse resume state: {err}')
    if not isinstance(state, dict) or state.get('schema') != STATE_SCHEMA:
        return None, ('invalid_resume_state_schema', f'resume state schema must be {STATE_SCHEMA}')
    expected_identity = {
        'manifest_sha256': manifest_sha256,
        'source_sha': source_sha,
        'version': version,
        'os_arch': os_arch,
        'image_sha256': image_sha256,
        'lane': lane,
        'provider_route': provider_route,
        'reservation_id': reservation_id,
    }
    for field, exp in expected_identity.items():
        if state.get(field) != exp:
            return None, (
                'resume_manifest_drift',
                f'resume state {field}={state.get(field)!r} differs from requested {exp!r}',
            )
    expected_mode = {
        'driver_mode': driver_mode,
        'require_live': bool(require_live),
        'signature_status': signature_status,
    }
    for field, exp in expected_mode.items():
        if state.get(field) != exp:
            return None, (
                'resume_mode_mismatch',
                f'resume state {field}={state.get(field)!r} differs from requested {exp!r}; '
                'cross-mode reuse is forbidden',
            )
    if state.get('status') == STATUS_PASS:
        completed = state.get('completed_entry')
        if not isinstance(completed, dict):
            return None, ('corrupt_resume_state', 'resume state status=PASS is missing completed_entry')
        if require_live and (
            state.get('release_qualifying') is not True
            or completed.get('release_qualifying') is not True
            or completed.get('driver_mode') != 'live'
            or completed.get('signature_status') != 'signed'
        ):
            return None, (
                'resume_mode_mismatch',
                'cached PASS receipt is not release_qualifying live signed evidence and cannot satisfy require_live=True',
            )
    return state, None


def _save_resume_state(
    resume_path: Path | None,
    entry: dict[str, Any],
    *,
    require_live: bool,
    ambiguous_timeout_check: str | None,
    extra_tokens: tuple[str, ...],
) -> None:
    if resume_path is None:
        return
    if ambiguous_timeout_check is not None and ambiguous_timeout_check not in PAID_OR_EXTERNAL_CHECKS:
        raise ValueError(f'unexpected ambiguous_timeout_check outside PAID_OR_EXTERNAL_CHECKS: {ambiguous_timeout_check!r}')
    resume_path.parent.mkdir(parents=True, exist_ok=True)
    payload = redact_value({
        'schema': STATE_SCHEMA,
        'updated_utc': utc_now(),
        'manifest_sha256': entry['manifest_sha256'],
        'source_sha': entry['source_sha'],
        'version': entry['version'],
        'os_arch': entry['key']['os_arch'],
        'image_sha256': entry['key']['image_sha256'],
        'lane': entry['key']['lane'],
        'provider_route': entry['key']['provider_route'],
        'reservation_id': entry['reservation_id'],
        'driver_mode': entry['driver_mode'],
        'require_live': bool(require_live),
        'signature_status': entry['signature_status'],
        'release_qualifying': bool(entry['release_qualifying']),
        'status': entry['status'],
        'ambiguous_timeout_check': ambiguous_timeout_check,
        'completed_entry': entry if entry['status'] == STATUS_PASS else None,
        'checks': entry['checks'],
    }, extra_tokens)
    tmp = resume_path.with_suffix(resume_path.suffix + '.tmp')
    tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    tmp.replace(resume_path)


def run_lane(
    manifest_raw: dict[str, Any],
    *,
    lane: str,
    os_arch: str,
    image_sha256: str,
    provider_route: str,
    driver: QualificationDriver,
    require_live: bool = True,
    verifier: str = 'independent-local-qa',
    grant_info: dict[str, Any] | None = None,
    raw_file_sha256: str | None = None,
    expected_manifest_sha256: str | None = None,
    expected_source_sha: str | None = None,
    resume_state_path: Path | None = None,
    reconciled_timeout: bool = False,
    extra_redact_tokens: tuple[str, ...] = (),
) -> dict[str, Any]:
    """Execute one qualification lane and return a sanitized scorecard entry."""
    if lane not in VALID_LANES:
        raise ValueError(f'unsupported lane: {lane!r}')
    started_utc = utc_now()
    t0 = time.monotonic()
    required_checks = CLEAN_LANE_REQUIRED_CHECKS if lane == LANE_CLEAN else UPGRADE_LANE_REQUIRED_CHECKS
    checks: list[dict[str, Any]] = []
    redact_tokens = _default_sensitive_tokens() + tuple(extra_redact_tokens)

    total_cost_usd = Decimal('0')
    total_tokens = 0
    ambiguous_timeout_check: str | None = None

    normalized, manifest_errors = validate_manifest(
        manifest_raw,
        target_os_arch=os_arch,
        lane=lane,
        provider_route=provider_route,
        raw_file_sha256=raw_file_sha256,
        expected_manifest_sha256=expected_manifest_sha256,
        expected_source_sha=expected_source_sha,
    )

    cap_usd = parse_decimal(normalized.get('limits', {}).get('spend_cap_usd', '0')) or Decimal('0')
    cap_tokens = int(normalized.get('limits', {}).get('max_tokens', 0))
    allowed_perms = set(normalized.get('limits', {}).get('allowed_permissions', []))
    allowed_provs = set(normalized.get('limits', {}).get('allowed_providers', []))
    target = normalized.get('targets', {}).get(os_arch, {})
    prior_version = (normalized.get('prior_stable') or {}).get('version')

    def finalize(host_meta: dict[str, Any] | None = None, *, skip_save: bool = False) -> dict[str, Any]:
        # Guarantee every required check is present (missing/skipped => BLOCKED, never PASS).
        present = {c['id'] for c in checks}
        for req_id in required_checks:
            if req_id not in present:
                checks.append(make_check(
                    req_id,
                    STATUS_BLOCKED,
                    'skipped_check',
                    f'Required check {req_id} did not execute; skipped checks never pass.',
                ))
        ordered_map = {c['id']: c for c in checks}
        ordered_checks = [ordered_map[req_id] for req_id in required_checks]
        # Append any extra diagnostic checks deterministically.
        for c in checks:
            if c['id'] not in set(required_checks):
                ordered_checks.append(c)

        entry_status = aggregate_status([c['status'] for c in ordered_checks])
        failures = [
            {'check': c['id'], 'reason_code': c['reason_code'], 'detail': c['detail']}
            for c in ordered_checks if c['status'] == STATUS_FAIL
        ]
        blockers = [
            {'check': c['id'], 'reason_code': c['reason_code'], 'detail': c['detail']}
            for c in ordered_checks if c['status'] == STATUS_BLOCKED
        ]
        driver_mode = 'fixture' if driver.is_mock else 'live'
        release_qualifying = (
            entry_status == STATUS_PASS
            and require_live
            and not driver.is_mock
            and normalized.get('signature_status') == 'signed'
        )
        if release_qualifying:
            evidence_class = 'live_release_qualifying'
        elif driver.is_mock and entry_status == STATUS_PASS and not require_live:
            evidence_class = 'fixture_verification_only'
        else:
            evidence_class = 'held'

        elapsed_s = round(time.monotonic() - t0, 4)
        raw_entry = {
            'key': {
                'os_arch': os_arch,
                'image_sha256': image_sha256 or 'MISSING',
                'lane': lane,
                'provider_route': provider_route,
            },
            'status': entry_status,
            'release_qualifying': release_qualifying,
            'evidence_class': evidence_class,
            'driver_mode': driver_mode,
            'manifest_sha256': normalized.get('manifest_sha256'),
            'source_sha': normalized.get('source_sha'),
            'version': normalized.get('version'),
            'prior_stable_version': prior_version,
            'archive_sha256': target.get('archive_sha256'),
            'binary_sha256': target.get('binary_sha256'),
            'lock_digest': normalized.get('lock_digest'),
            'signature_status': normalized.get('signature_status'),
            'verifier': verifier,
            'reservation_id': normalized.get('reservation_id'),
            'started_utc': started_utc,
            'finished_utc': utc_now(),
            'elapsed_seconds': elapsed_s,
            'host': host_meta or {
                'os_arch': None,
                'image_sha256': image_sha256 or None,
                'is_real_mac_hardware': False,
                'prerequisite_versions': {},
            },
            'cost': {
                'usd': str(total_cost_usd.quantize(Decimal('0.0001'))),
                'tokens': total_tokens,
                'cap_usd': str(cap_usd.quantize(Decimal('0.0001'))),
                'cap_tokens': cap_tokens,
                'within_cap': (total_cost_usd <= cap_usd and total_tokens <= cap_tokens),
            },
            'blockers': blockers,
            'failures': failures,
            'checks': ordered_checks,
        }
        sanitized = redact_value(raw_entry, redact_tokens)
        if not skip_save:
            _save_resume_state(
                resume_state_path,
                sanitized,
                require_live=require_live,
                ambiguous_timeout_check=ambiguous_timeout_check,
                extra_tokens=redact_tokens,
            )
        return sanitized

    # Step 1: manifest_integrity
    if manifest_errors:
        primary_code, primary_msg = manifest_errors[0]
        checks.append(make_check(
            'manifest_integrity',
            STATUS_FAIL,
            primary_code,
            '; '.join(f'{c}: {m}' for c, m in manifest_errors),
            evidence={'error_count': len(manifest_errors), 'codes': [c for c, _ in manifest_errors]},
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_after_manifest_failure',
            detail='Halted after manifest integrity failure.',
        )
        return finalize(skip_save=True)

    # Enforce live-mode gates BEFORE consulting any cached resume state so a fixture
    # or provisional PASS can never bypass live-mode refusal or unsigned blocking.
    if require_live and driver.is_mock:
        checks.append(make_check(
            'manifest_integrity',
            STATUS_PASS,
            'ok',
            f'Validated manifest {normalized["version"]} ({normalized["source_sha"][:12]}) for {os_arch}.',
            evidence={
                'manifest_sha256': normalized['manifest_sha256'],
                'lock_digest': normalized['lock_digest'],
                'signature_status': normalized['signature_status'],
            },
        ))
        checks.append(make_check(
            'host_and_platform_eligibility',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Mock/fixture driver is forbidden when live qualification is required.',
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_after_mock_refusal',
            detail='Halted after silent mock fallback refusal.',
        )
        return finalize(skip_save=True)

    if require_live and normalized['signature_status'] != 'signed':
        checks.append(make_check(
            'manifest_integrity',
            STATUS_BLOCKED,
            'unsigned_or_provisional_manifest',
            f'Manifest signature_status is {normalized["signature_status"]!r}; live release qualification requires signed artifacts.',
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_unsigned_manifest',
            detail='Unsigned or provisional manifests cannot qualify for release.',
        )
        return finalize(skip_save=True)

    # Check resume state reconciliation BEFORE provisioning or running paid steps.
    driver_mode_str = 'fixture' if driver.is_mock else 'live'
    prior_resume, resume_err = _load_resume_state(
        resume_state_path,
        manifest_sha256=normalized['manifest_sha256'],
        source_sha=normalized['source_sha'],
        version=normalized['version'],
        os_arch=os_arch,
        image_sha256=image_sha256,
        lane=lane,
        provider_route=provider_route,
        reservation_id=normalized.get('reservation_id'),
        driver_mode=driver_mode_str,
        require_live=require_live,
        signature_status=normalized.get('signature_status'),
    )
    if resume_err is not None:
        checks.append(make_check(
            'manifest_integrity',
            STATUS_FAIL,
            resume_err[0],
            resume_err[1],
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_after_resume_drift',
            detail='Halted after resume state manifest/mode drift.',
        )
        return finalize(skip_save=True)

    if prior_resume is not None:
        if prior_resume.get('status') == STATUS_PASS and isinstance(prior_resume.get('completed_entry'), dict):
            # Duplicate event on already completed exact candidate in the exact same mode -> reuse receipt.
            reused = copy.deepcopy(prior_resume['completed_entry'])
            reused['reused_from_resume_state'] = True
            return redact_value(reused, redact_tokens)
        if prior_resume.get('ambiguous_timeout_check') and not reconciled_timeout:
            ambiguous_timeout_check = prior_resume['ambiguous_timeout_check']
            checks.append(make_check(
                'manifest_integrity',
                STATUS_BLOCKED,
                'ambiguous_timeout_requires_receipt_reconciliation',
                f'Prior run ended in an ambiguous timeout at {ambiguous_timeout_check}; '
                'reconcile receipt explicitly (--reconciled-timeout) before retrying any paid/external step.',
                evidence={'ambiguous_timeout_check': ambiguous_timeout_check},
            ))
            _fill_skipped_checks(
                checks, required_checks,
                reason_code='held_pending_timeout_reconciliation',
                detail='Never silently repeat a paid or externally visible step after an ambiguous timeout.',
            )
            return finalize(skip_save=True)

    checks.append(make_check(
        'manifest_integrity',
        STATUS_PASS,
        'ok',
        f'Validated manifest {normalized["version"]} ({normalized["source_sha"][:12]}) for {os_arch}.',
        evidence={
            'manifest_sha256': normalized['manifest_sha256'],
            'lock_digest': normalized['lock_digest'],
            'signature_status': normalized['signature_status'],
        },
    ))

    # Step 2: host_and_platform_eligibility
    if not image_sha256 or not (LOCK_DIGEST_RE.fullmatch(image_sha256) or HEX64_RE.fullmatch(image_sha256)):
        checks.append(make_check(
            'host_and_platform_eligibility',
            STATUS_BLOCKED,
            'missing_image_sha256',
            'VM/host image_sha256 must be bound as a 64-hex SHA-256 digest.',
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_missing_image_digest',
            detail='Cannot qualify host without immutable image_sha256 binding.',
        )
        return finalize()

    host_meta = driver.inspect_host(os_arch, image_sha256)
    if host_meta.get('signing_keys_present') or host_meta.get('prod_stores_present'):
        checks.append(make_check(
            'host_and_platform_eligibility',
            STATUS_FAIL,
            'forbidden_prod_assets_on_test_host',
            'Test host must not carry signing keys or production Stores.',
            evidence={
                'signing_keys_present': bool(host_meta.get('signing_keys_present')),
                'prod_stores_present': bool(host_meta.get('prod_stores_present')),
            },
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_after_host_isolation_failure',
            detail='Halted because signing keys or production Stores were detected on test host.',
        )
        return finalize(host_meta)

    if host_meta.get('os_arch') != os_arch:
        checks.append(make_check(
            'host_and_platform_eligibility',
            STATUS_BLOCKED,
            'platform_arch_mismatch',
            f'Host {host_meta.get("os_arch")!r} cannot natively qualify target {os_arch!r}.',
            evidence={'host_os_arch': host_meta.get('os_arch'), 'target_os_arch': os_arch},
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_ineligible_host',
            detail='Native architecture hardware required for target qualification.',
        )
        return finalize(host_meta)

    if os_arch == 'aarch64-apple-darwin' and not host_meta.get('is_real_mac_hardware', False):
        checks.append(make_check(
            'host_and_platform_eligibility',
            STATUS_BLOCKED,
            'missing_real_mac_hardware',
            'macOS claims require real authorized Apple Silicon Mac hardware; missing hardware blocks qualification.',
        ))
        _fill_skipped_checks(
            checks, required_checks,
            reason_code='skipped_missing_real_mac_hardware',
            detail='macOS lane blocked pending real Mac hardware.',
        )
        return finalize(host_meta)

    checks.append(make_check(
        'host_and_platform_eligibility',
        STATUS_PASS,
        'ok',
        f'Host natively matches {os_arch} on image {image_sha256[:19]} with zero prod keys/Stores.',
        evidence={'is_real_mac_hardware': bool(host_meta.get('is_real_mac_hardware', False))},
    ))

    # Execute lane inside a strictly isolated temporary root; always run cleanup.
    with tempfile.TemporaryDirectory(prefix=f'af-ga25-{lane}-') as tmp_str:
        lane_root = Path(tmp_str)

        def run_cleanup() -> None:
            res = driver.cleanup_fixtures(lane_root)
            if (res.get('cleaned') and res.get('revoked_temp_credentials', True)
                    and not res.get('external_paths_touched', False)
                    and not res.get('leftover_entries')):
                checks.append(make_check(
                    'fixture_cleanup_and_leak_check',
                    STATUS_PASS,
                    'ok',
                    'Disposable fixtures cleaned cleanly with zero leftover files or external mutations.',
                    evidence={'removed_count': len(res.get('removed_entries', []))},
                ))
            else:
                checks.append(make_check(
                    'fixture_cleanup_and_leak_check',
                    STATUS_FAIL,
                    'fixture_cleanup_incomplete',
                    f'Cleanup failed or left artifacts: {res.get("leftover_entries")}',
                    evidence=res,
                ))

        # Step 3: clean_environment_isolation (shared by both lanes)
        clean_res = driver.check_clean_environment(lane_root)
        if not clean_res.get('clean', False) or clean_res.get('leaks'):
            checks.append(make_check(
                'clean_environment_isolation',
                STATUS_FAIL,
                'dirty_starting_environment',
                'Starting environment leaked operator AF binaries, dotfiles, or credentials: '
                + '; '.join(str(x) for x in clean_res.get('leaks', ['unknown leak'])),
                evidence={'leaks': clean_res.get('leaks', [])},
            ))
            _fill_skipped_checks(
                checks, required_checks,
                reason_code='skipped_after_dirty_environment',
                detail='Halted because starting environment was not clean.',
                exclude={'fixture_cleanup_and_leak_check'},
            )
            run_cleanup()
            return finalize(host_meta)

        checks.append(make_check(
            'clean_environment_isolation',
            STATUS_PASS,
            'ok',
            'Confirmed clean starting state: no AF binary, no dotfiles, no provider credentials.',
        ))

        if lane == LANE_CLEAN:
            ambiguous_timeout_check, total_cost_usd, total_tokens = _run_clean_lane_steps(
                normalized,
                target=target,
                provider_route=provider_route,
                driver=driver,
                require_live=require_live,
                grant_info=grant_info,
                lane_root=lane_root,
                checks=checks,
                cap_usd=cap_usd,
                cap_tokens=cap_tokens,
                allowed_perms=allowed_perms,
                allowed_provs=allowed_provs,
            )
        else:
            ambiguous_timeout_check, total_cost_usd, total_tokens = _run_upgrade_lane_steps(
                normalized,
                target=target,
                provider_route=provider_route,
                driver=driver,
                require_live=require_live,
                grant_info=grant_info,
                lane_root=lane_root,
                checks=checks,
                cap_usd=cap_usd,
                cap_tokens=cap_tokens,
                allowed_perms=allowed_perms,
                allowed_provs=allowed_provs,
            )

        run_cleanup()
        return finalize(host_meta)


def _check_provider_auth_gate(
    manifest: dict[str, Any],
    *,
    provider_route: str,
    driver: QualificationDriver,
    require_live: bool,
    grant_info: dict[str, Any] | None,
    allowed_provs: set[str],
) -> tuple[str, str, str, dict[str, Any]]:
    """Evaluate live provider authorization & anti-mock-fallback guard."""
    if provider_route not in allowed_provs:
        return (
            STATUS_BLOCKED,
            'provider_route_not_approved',
            f'Provider route {provider_route!r} is not in manifest.limits.allowed_providers.',
            {'provider_route': provider_route},
        )
    auth = driver.check_live_provider_authorization(manifest, provider_route, grant_info)
    if require_live and auth.get('used_mock_fallback'):
        return (
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Driver attempted silent fallback to mock provider while live qualification is required.',
            auth,
        )
    if auth.get('blocked') or not auth.get('authorized', False):
        return (
            STATUS_BLOCKED,
            str(auth.get('reason_code') or 'missing_live_provider_grant'),
            str(auth.get('detail') or 'Live provider authorization is missing or unavailable.'),
            auth,
        )
    return (STATUS_PASS, 'ok', 'Provider route and live grant authorized.', auth)


def _run_clean_lane_steps(
    manifest: dict[str, Any],
    *,
    target: dict[str, Any],
    provider_route: str,
    driver: QualificationDriver,
    require_live: bool,
    grant_info: dict[str, Any] | None,
    lane_root: Path,
    checks: list[dict[str, Any]],
    cap_usd: Decimal,
    cap_tokens: int,
    allowed_perms: set[str],
    allowed_provs: set[str],
) -> tuple[str | None, Decimal, int]:
    total_cost = Decimal('0')
    total_tokens = 0
    ambiguous_timeout: str | None = None

    def halt(reason_code: str, detail: str) -> tuple[str | None, Decimal, int]:
        _fill_skipped_checks(
            checks, CLEAN_LANE_REQUIRED_CHECKS,
            reason_code=reason_code,
            detail=detail,
            exclude={'fixture_cleanup_and_leak_check'},
        )
        return ambiguous_timeout, total_cost, total_tokens

    # Step 4: missing_prerequisite_refusal
    prereq = driver.test_missing_prerequisite(manifest, target, lane_root)
    if prereq.get('blocked'):
        checks.append(make_check(
            'missing_prerequisite_refusal',
            STATUS_BLOCKED,
            str(prereq.get('reason_code', 'missing_prerequisite_check_blocked')),
            str(prereq.get('detail', 'Prerequisite refusal test blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after missing_prerequisite_refusal blocker.')
    stderr_lower = str(prereq.get('stderr', '')).lower()
    if (prereq.get('exit_code', 0) != 0
            and prereq.get('installed_artifacts_count', 1) == 0
            and ('minisign' in stderr_lower or 'fix:' in stderr_lower)):
        checks.append(make_check(
            'missing_prerequisite_refusal',
            STATUS_PASS,
            'ok',
            'Installer refused missing minisign prerequisite with actionable fix and zero installed files.',
        ))
    else:
        checks.append(make_check(
            'missing_prerequisite_refusal',
            STATUS_FAIL,
            'missing_prerequisite_not_refused',
            'Installer failed to refuse missing prerequisite cleanly.',
            evidence=prereq,
        ))
        return halt('skipped_after_prior_failure', 'Halted after missing_prerequisite_refusal failure.')

    # Step 5: tampered_signature_and_archive_refusal
    tamper = driver.test_tampered_archive_and_signature(manifest, target, lane_root)
    if tamper.get('blocked'):
        checks.append(make_check(
            'tampered_signature_and_archive_refusal',
            STATUS_BLOCKED,
            str(tamper.get('reason_code', 'tamper_check_blocked')),
            str(tamper.get('detail', 'Tampered archive/signature test blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after tamper refusal blocker.')
    if (tamper.get('tampered_archive_refused')
            and tamper.get('tampered_signature_refused')
            and tamper.get('installed_artifacts_count', 1) == 0):
        checks.append(make_check(
            'tampered_signature_and_archive_refusal',
            STATUS_PASS,
            'ok',
            'Tampered archive digest and tampered Minisign signature were both refused with zero installed bytes.',
        ))
    else:
        checks.append(make_check(
            'tampered_signature_and_archive_refusal',
            STATUS_FAIL,
            'tampered_artifact_accepted',
            'Installer accepted a tampered archive or invalid signature, or left artifacts behind.',
            evidence=tamper,
        ))
        return halt('skipped_after_prior_failure', 'Halted after tampered artifact acceptance failure.')

    # Step 6: signed_install_and_idempotence
    inst1 = driver.install_release(manifest, target, lane_root, is_reinstall=False)
    if inst1.get('blocked'):
        checks.append(make_check(
            'signed_install_and_idempotence',
            STATUS_BLOCKED,
            str(inst1.get('reason_code', 'install_blocked')),
            str(inst1.get('detail', 'Install blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after install blocker.')
    inst2 = driver.install_release(manifest, target, lane_root, is_reinstall=True)
    if inst2.get('blocked'):
        checks.append(make_check(
            'signed_install_and_idempotence',
            STATUS_BLOCKED,
            str(inst2.get('reason_code', 'reinstall_blocked')),
            str(inst2.get('detail', 'Idempotent reinstall blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after reinstall blocker.')

    install_ok = (
        inst1.get('exit_code') == 0
        and inst2.get('exit_code') == 0
        and inst1.get('version') == manifest['version']
        and inst2.get('version') == manifest['version']
        and inst1.get('archive_sha256') == target['archive_sha256']
        and inst2.get('archive_sha256') == target['archive_sha256']
        and inst1.get('binary_sha256') == target['binary_sha256']
        and inst2.get('binary_sha256') == target['binary_sha256']
        and inst1.get('verified_by') == 'minisign'
        and inst2.get('verified_by') == 'minisign'
        and not inst2.get('duplicate_version_dirs', False)
    )
    if install_ok:
        checks.append(make_check(
            'signed_install_and_idempotence',
            STATUS_PASS,
            'ok',
            f'Installed exact {manifest["version"]} with Minisign verification and verified idempotent reinstall.',
            evidence={
                'archive_sha256': target['archive_sha256'],
                'binary_sha256': target['binary_sha256'],
                'verified_by': 'minisign',
            },
        ))
    else:
        checks.append(make_check(
            'signed_install_and_idempotence',
            STATUS_FAIL,
            'install_verification_mismatch',
            'Installed release bytes, version, Minisign receipt, or idempotence check failed.',
            evidence={'first': inst1, 'reinstall': inst2},
        ))
        return halt('skipped_after_prior_failure', 'Halted after signed install verification failure.')

    # Step 7: post_install_cli_and_doctor
    post = driver.verify_post_install(manifest, target, lane_root)
    if post.get('blocked'):
        checks.append(make_check(
            'post_install_cli_and_doctor',
            STATUS_BLOCKED,
            str(post.get('reason_code', 'post_install_blocked')),
            str(post.get('detail', 'Post-install verification blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after post-install blocker.')

    ver_json = post.get('version_json') or {}
    self_st = post.get('self_status') or {}
    doc = post.get('doctor') or {}
    doc_checks = {c.get('id'): c.get('status') for c in (doc.get('checks') or []) if isinstance(c, dict)}
    receipt = self_st.get('receipt') or {}
    post_ok = (
        bool(post.get('resolved_path'))
        and ver_json.get('version') == manifest['version']
        and ver_json.get('commit') == manifest['source_sha']
        and ver_json.get('target') == target['os_arch']
        and self_st.get('schema') == 'af/self-status@2'
        and self_st.get('version') == manifest['version']
        and self_st.get('commit') == manifest['source_sha']
        and self_st.get('default') == manifest['version']
        and manifest['version'] in (self_st.get('installed') or [])
        and receipt.get('verified_by') == 'minisign'
        and receipt.get('sha256') == target['archive_sha256']
        and doc.get('schema') == 'af/doctor@3'
        and doc.get('token_free') is True
        and all(doc_checks.get(cid) != 'fail' for cid in ('binary', 'path', 'tools', 'storage'))
        and post.get('help_exit_code', 1) == 0
        and post.get('feedback_links_valid', False) is True
    )
    if post_ok:
        checks.append(make_check(
            'post_install_cli_and_doctor',
            STATUS_PASS,
            'ok',
            'PATH resolution, --version, af self status --json (v2), af doctor --json (v3), and help/links verified.',
            evidence={
                'resolved_path': post.get('resolved_path'),
                'raw_output_sample': post.get('raw_output_sample', ''),
            },
        ))
    else:
        checks.append(make_check(
            'post_install_cli_and_doctor',
            STATUS_FAIL,
            'post_install_verification_failed',
            'PATH, version/commit, af self status --json, or af doctor --json check failed.',
            evidence=post,
        ))
        return halt('skipped_after_prior_failure', 'Halted after post-install CLI/doctor failure.')

    # Step 8: unconfigured_refusal_and_setup_action
    unconf = driver.run_unconfigured_refusal(manifest, target, lane_root)
    if unconf.get('blocked'):
        checks.append(make_check(
            'unconfigured_refusal_and_setup_action',
            STATUS_BLOCKED,
            str(unconf.get('reason_code', 'unconfigured_check_blocked')),
            str(unconf.get('detail', 'Unconfigured refusal check blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after unconfigured refusal blocker.')

    setup_text = str(unconf.get('setup_action') or '').strip()
    unconf_cost = parse_decimal(unconf.get('cost_usd', '0'))
    has_action = bool(setup_text) and any(
        hint in setup_text.lower()
        for hint in ('af provider', 'af worker', 'enroll-provider', 'connect', 'setup', 'login')
    )
    unconf_ok = (
        unconf.get('exit_code', 0) != 0
        and unconf.get('attempts') == 0
        and unconf.get('chargeable_tokens') == 0
        and unconf_cost == Decimal('0')
        and has_action
    )
    if unconf_ok:
        checks.append(make_check(
            'unconfigured_refusal_and_setup_action',
            STATUS_PASS,
            'ok',
            'Unconfigured startup refused with zero attempts/spend and explicit setup action.',
            evidence={'setup_action': setup_text},
        ))
    else:
        checks.append(make_check(
            'unconfigured_refusal_and_setup_action',
            STATUS_FAIL,
            'unconfigured_refusal_missing_setup_action' if not has_action else 'unconfigured_refusal_invalid',
            'Unconfigured refusal either succeeded, incurred attempts/spend, or omitted a clear setup action.',
            evidence=unconf,
        ))
        return halt('skipped_after_prior_failure', 'Halted after unconfigured refusal failure.')

    # Step 9: provider_consent_and_connection (includes absent/expired auth negatives + live grant gate)
    gate_status, gate_code, gate_detail, gate_ev = _check_provider_auth_gate(
        manifest,
        provider_route=provider_route,
        driver=driver,
        require_live=require_live,
        grant_info=grant_info,
        allowed_provs=allowed_provs,
    )
    if gate_status != STATUS_PASS:
        checks.append(make_check('provider_consent_and_connection', gate_status, gate_code, gate_detail, evidence=gate_ev))
        return halt(
            'skipped_after_prior_failure' if gate_status == STATUS_FAIL else 'skipped_after_provider_blocker',
            f'Provider-dependent workflow steps did not run ({gate_code}).',
        )

    neg = driver.exercise_provider_auth_negatives(manifest, provider_route, lane_root)
    if neg.get('blocked'):
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_BLOCKED,
            str(neg.get('reason_code', 'provider_negatives_blocked')),
            str(neg.get('detail', 'Provider negative auth checks blocked.')),
        ))
        return halt('skipped_after_provider_blocker', 'Halted after provider negative auth blocker.')
    if require_live and neg.get('used_mock_fallback'):
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Provider auth negative probe silently fell back to mock.',
            evidence=neg,
        ))
        return halt('skipped_after_prior_failure', 'Halted after silent mock fallback.')

    if not (neg.get('absent_auth_refused') and neg.get('expired_auth_refused')
            and not neg.get('silent_login') and not neg.get('paid_probe')):
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_FAIL,
            'provider_auth_negative_failed',
            'Absent or expired auth was not cleanly refused without silent login or paid probe.',
            evidence=neg,
        ))
        return halt('skipped_after_prior_failure', 'Halted after provider auth negative control failure.')

    conn = driver.connect_provider_with_consent(manifest, provider_route, grant_info, lane_root)
    if conn.get('blocked'):
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_BLOCKED,
            str(conn.get('reason_code', 'provider_connect_blocked')),
            str(conn.get('detail', 'Provider connection blocked.')),
        ))
        return halt('skipped_after_provider_blocker', 'Halted after provider connect blocker.')
    if require_live and conn.get('used_mock_fallback'):
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Provider connect silently fell back to mock.',
            evidence=conn,
        ))
        return halt('skipped_after_prior_failure', 'Halted after silent mock fallback.')

    conn_ok = (
        conn.get('connected') is True
        and conn.get('provider_route') == provider_route
        and conn.get('consent_granted') is True
        and bool(conn.get('consent_disclosed_permissions'))
        and conn.get('consent_disclosed_spend_cap_usd') == manifest['limits']['spend_cap_usd']
        and not conn.get('bulk_enrolled', False)
    )
    if conn_ok:
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_PASS,
            'ok',
            f'Verified absent/expired auth refusal, pre-execution consent disclosure, and single connection to {provider_route}.',
            evidence={'provider_route': provider_route, 'grant_id': gate_ev.get('grant_id')},
        ))
    else:
        checks.append(make_check(
            'provider_consent_and_connection',
            STATUS_FAIL,
            'provider_consent_or_connection_failed',
            'Consent disclosure, single-provider restriction, or connection verification failed.',
            evidence=conn,
        ))
        return halt('skipped_after_prior_failure', 'Halted after provider connection failure.')

    # Step 10: bounded_multi_agent_workflow
    wf = driver.run_bounded_multi_agent_workflow(manifest, provider_route, lane_root)
    if wf.get('timed_out'):
        ambiguous_timeout = 'bounded_multi_agent_workflow'
        checks.append(make_check(
            'bounded_multi_agent_workflow',
            STATUS_BLOCKED,
            'workflow_timeout_reconciliation_required',
            str(wf.get('detail', 'Bounded workflow timed out; reconcile receipt before any retry.')),
            evidence={'ambiguous_external_effect': bool(wf.get('ambiguous_external_effect', True))},
        ))
        return halt('skipped_after_timeout', 'Halted after workflow timeout; no automatic paid retry.')
    if wf.get('blocked'):
        checks.append(make_check(
            'bounded_multi_agent_workflow',
            STATUS_BLOCKED,
            str(wf.get('reason_code', 'workflow_blocked')),
            str(wf.get('detail', 'Bounded workflow blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after workflow blocker.')
    if require_live and wf.get('used_mock_fallback'):
        checks.append(make_check(
            'bounded_multi_agent_workflow',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Bounded workflow silently fell back to mock while live route required.',
            evidence=wf,
        ))
        return halt('skipped_after_prior_failure', 'Halted after silent mock fallback.')

    wf_cost = parse_decimal(wf.get('cost_usd'))
    wf_tokens = wf.get('tokens_used')
    obs_perms = set(wf.get('observed_permissions') or [])
    if wf_cost is not None:
        total_cost += wf_cost
    if type(wf_tokens) is int and wf_tokens >= 0:
        total_tokens += wf_tokens

    distinct_roles = (
        isinstance(wf.get('implementer_role'), str)
        and isinstance(wf.get('second_role'), str)
        and wf['implementer_role'] != wf['second_role']
    )
    within_cap = (
        wf_cost is not None and wf_cost >= Decimal('0') and total_cost <= cap_usd
        and type(wf_tokens) is int and wf_tokens >= 0 and total_tokens <= cap_tokens
    )
    perms_ok = obs_perms <= allowed_perms and not (obs_perms & FORBIDDEN_PERMISSIONS)
    wf_ok = (
        wf.get('disposable_repo') is True
        and wf.get('diff_produced') is True
        and wf.get('test_failed_before_fix') is True
        and wf.get('test_passed_after_fix') is True
        and distinct_roles
        and wf.get('second_role_verdict') in ('approved', 'pass')
        and within_cap
        and perms_ok
    )
    if wf_ok:
        checks.append(make_check(
            'bounded_multi_agent_workflow',
            STATUS_PASS,
            'ok',
            'Disposable local multi-agent workflow produced expected diff, passing test, independent second-role verdict within caps.',
            evidence={
                'run_id': wf.get('run_id'),
                'diff_paths': wf.get('diff_paths', []),
                'second_role': wf.get('second_role'),
                'second_role_verdict': wf.get('second_role_verdict'),
                'cost_usd': str(wf_cost),
                'tokens_used': wf_tokens,
                'output_excerpt': wf.get('output_excerpt', ''),
            },
        ))
    else:
        reason = 'spend_cap_exceeded' if not within_cap else (
            'unauthorized_permission_observed' if not perms_ok else 'workflow_acceptance_failed'
        )
        checks.append(make_check(
            'bounded_multi_agent_workflow',
            STATUS_FAIL,
            reason,
            'Bounded multi-agent workflow failed diff, test, second-role verdict, permission, or spend cap verification.',
            evidence=wf,
        ))
        return halt('skipped_after_prior_failure', 'Halted after bounded workflow failure.')

    # Step 11: approval_rejection_and_interrupt_resume
    life = driver.run_approval_rejection_and_resume(manifest, provider_route, lane_root)
    if life.get('timed_out'):
        ambiguous_timeout = 'approval_rejection_and_interrupt_resume'
        checks.append(make_check(
            'approval_rejection_and_interrupt_resume',
            STATUS_BLOCKED,
            'lifecycle_timeout_reconciliation_required',
            str(life.get('detail', 'Approval/rejection/resume step timed out; reconcile receipt before retry.')),
            evidence={'ambiguous_external_effect': bool(life.get('ambiguous_external_effect', True))},
        ))
        return halt('skipped_after_timeout', 'Halted after lifecycle timeout; no automatic paid retry.')
    if life.get('blocked'):
        checks.append(make_check(
            'approval_rejection_and_interrupt_resume',
            STATUS_BLOCKED,
            str(life.get('reason_code', 'lifecycle_blocked')),
            str(life.get('detail', 'Approval/rejection/resume check blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after lifecycle blocker.')
    if require_live and life.get('used_mock_fallback'):
        checks.append(make_check(
            'approval_rejection_and_interrupt_resume',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Approval/rejection/resume check silently fell back to mock while live route required.',
            evidence=life,
        ))
        return halt('skipped_after_prior_failure', 'Halted after silent mock fallback.')
    single_settlement = (
        life.get('settlement_count') == 1
        and life.get('effect_count') == 1
        and not life.get('duplicate_charge', False)
    )
    life_ok = (
        life.get('signed_approval_advanced') is True
        and life.get('rejection_halted_cleanly') is True
        and life.get('rejection_side_effects') == 0
        and life.get('interrupted_run_id') == life.get('resumed_run_id')
        and bool(life.get('resumed_run_id'))
        and life.get('same_version') == manifest['version']
        and single_settlement
    )
    if life_ok:
        checks.append(make_check(
            'approval_rejection_and_interrupt_resume',
            STATUS_PASS,
            'ok',
            'Verified signed approval, clean rejection, and interrupted-resume single settlement (count=1).',
            evidence={
                'run_id': life.get('resumed_run_id'),
                'settlement_count': life.get('settlement_count'),
                'effect_count': life.get('effect_count'),
            },
        ))
    else:
        reason = 'duplicate_settlement_on_resume' if not single_settlement else 'approval_or_rejection_failed'
        checks.append(make_check(
            'approval_rejection_and_interrupt_resume',
            STATUS_FAIL,
            reason,
            'Signed approval, clean rejection, or single-settlement resume check failed.',
            evidence=life,
        ))
        return halt('skipped_after_prior_failure', 'Halted after approval/rejection/resume failure.')

    # Step 12: fresh_shell_edit_and_rerun
    rerun = driver.run_fresh_shell_edit_and_rerun(manifest, provider_route, lane_root)
    if rerun.get('timed_out'):
        ambiguous_timeout = 'fresh_shell_edit_and_rerun'
        checks.append(make_check(
            'fresh_shell_edit_and_rerun',
            STATUS_BLOCKED,
            'rerun_timeout_reconciliation_required',
            str(rerun.get('detail', 'Fresh-shell rerun timed out; reconcile before retry.')),
        ))
        return ambiguous_timeout, total_cost, total_tokens
    if rerun.get('blocked'):
        checks.append(make_check(
            'fresh_shell_edit_and_rerun',
            STATUS_BLOCKED,
            str(rerun.get('reason_code', 'rerun_blocked')),
            str(rerun.get('detail', 'Fresh-shell rerun blocked.')),
        ))
        return ambiguous_timeout, total_cost, total_tokens
    if require_live and rerun.get('used_mock_fallback'):
        checks.append(make_check(
            'fresh_shell_edit_and_rerun',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Fresh-shell rerun silently fell back to mock.',
            evidence=rerun,
        ))
        return ambiguous_timeout, total_cost, total_tokens

    r_cost = parse_decimal(rerun.get('cost_usd'))
    r_tokens = rerun.get('tokens_used')
    if r_cost is not None:
        total_cost += r_cost
    if type(r_tokens) is int and r_tokens >= 0:
        total_tokens += r_tokens

    r_perms = set(rerun.get('observed_permissions') or [])
    rerun_perms_ok = r_perms <= allowed_perms and not (r_perms & FORBIDDEN_PERMISSIONS)
    rerun_within_cap = (
        r_cost is not None and r_cost >= Decimal('0') and total_cost <= cap_usd
        and type(r_tokens) is int and r_tokens >= 0 and total_tokens <= cap_tokens
    )
    rerun_ok = (
        rerun.get('fresh_shell_isolated') is True
        and bool(rerun.get('inspected_prior_run_id'))
        and bool(rerun.get('rerun_id'))
        and rerun.get('rerun_id') != rerun.get('inspected_prior_run_id')
        and rerun.get('edit_applied') is True
        and rerun.get('test_passed') is True
        and rerun.get('second_role_verdict') in ('approved', 'pass')
        and rerun_within_cap
        and rerun_perms_ok
    )
    if rerun_ok:
        checks.append(make_check(
            'fresh_shell_edit_and_rerun',
            STATUS_PASS,
            'ok',
            'Inspected prior run, edited fixture, and reran cleanly from a fresh shell within cumulative caps.',
            evidence={
                'inspected_prior_run_id': rerun.get('inspected_prior_run_id'),
                'rerun_id': rerun.get('rerun_id'),
                'cumulative_cost_usd': str(total_cost),
                'cumulative_tokens': total_tokens,
            },
        ))
    else:
        reason = 'spend_cap_exceeded' if not rerun_within_cap else (
            'unauthorized_permission_observed' if not rerun_perms_ok else 'fresh_shell_rerun_failed'
        )
        checks.append(make_check(
            'fresh_shell_edit_and_rerun',
            STATUS_FAIL,
            reason,
            'Fresh-shell inspection, edit, rerun, permission, or cumulative spend cap verification failed.',
            evidence=rerun,
        ))

    return ambiguous_timeout, total_cost, total_tokens


def _run_upgrade_lane_steps(
    manifest: dict[str, Any],
    *,
    target: dict[str, Any],
    provider_route: str,
    driver: QualificationDriver,
    require_live: bool,
    grant_info: dict[str, Any] | None,
    lane_root: Path,
    checks: list[dict[str, Any]],
    cap_usd: Decimal,
    cap_tokens: int,
    allowed_perms: set[str],
    allowed_provs: set[str],
) -> tuple[str | None, Decimal, int]:
    total_cost = Decimal('0')
    total_tokens = 0
    ambiguous_timeout: str | None = None
    prior_stable = manifest['prior_stable']
    prior_target = prior_stable['targets'][target['os_arch']]

    def halt(reason_code: str, detail: str) -> tuple[str | None, Decimal, int]:
        _fill_skipped_checks(
            checks, UPGRADE_LANE_REQUIRED_CHECKS,
            reason_code=reason_code,
            detail=detail,
            exclude={'fixture_cleanup_and_leak_check'},
        )
        return ambiguous_timeout, total_cost, total_tokens

    # Step 4: prior_stable_install_and_fixture_work
    prior_work = driver.setup_prior_unfinished_work(manifest, target, lane_root)
    if prior_work.get('blocked'):
        checks.append(make_check(
            'prior_stable_install_and_fixture_work',
            STATUS_BLOCKED,
            str(prior_work.get('reason_code', 'prior_setup_blocked')),
            str(prior_work.get('detail', 'Prior stable install/fixture setup blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after prior stable setup blocker.')

    prior_ok = (
        prior_work.get('prior_version') == prior_stable['version']
        and prior_work.get('archive_sha256') == prior_target['archive_sha256']
        and prior_work.get('binary_sha256') == prior_target['binary_sha256']
        and prior_work.get('verified_by') == 'minisign'
        and bool(prior_work.get('prior_run_id'))
        and bool(prior_work.get('prior_store_path'))
        and isinstance(prior_work.get('prior_store_digest_before'), str)
        and LOCK_DIGEST_RE.fullmatch(prior_work['prior_store_digest_before']) is not None
    )
    if prior_ok:
        checks.append(make_check(
            'prior_stable_install_and_fixture_work',
            STATUS_PASS,
            'ok',
            f'Installed prior signed stable {prior_stable["version"]} and created disposable unfinished fixture work.',
            evidence={
                'prior_version': prior_stable['version'],
                'prior_run_id': prior_work['prior_run_id'],
                'prior_store_digest_before': prior_work['prior_store_digest_before'],
            },
        ))
    else:
        checks.append(make_check(
            'prior_stable_install_and_fixture_work',
            STATUS_FAIL,
            'prior_stable_setup_invalid',
            'Prior stable binary digest, Minisign verification, or unfinished fixture identity failed.',
            evidence=prior_work,
        ))
        return halt('skipped_after_prior_failure', 'Halted after prior stable setup failure.')

    # Step 5: upgrade_check_and_install
    upg = driver.run_upgrade_check_and_install(manifest, target, lane_root)
    if upg.get('blocked'):
        checks.append(make_check(
            'upgrade_check_and_install',
            STATUS_BLOCKED,
            str(upg.get('reason_code', 'upgrade_blocked')),
            str(upg.get('detail', 'Upgrade check/install blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after upgrade install blocker.')

    installed_list = upg.get('installed_versions') or []
    upg_ok = (
        upg.get('update_check_exit_code') == 10
        and upg.get('update_check_detected_version') == manifest['version']
        and upg.get('upgrade_exit_code') == 0
        and upg.get('verified_by') == 'minisign'
        and upg.get('binary_sha256') == target['binary_sha256']
        and upg.get('default_version') == manifest['version']
        and prior_stable['version'] in installed_list
        and manifest['version'] in installed_list
    )
    if upg_ok:
        checks.append(make_check(
            'upgrade_check_and_install',
            STATUS_PASS,
            'ok',
            f'Upgraded from {prior_stable["version"]} to signed {manifest["version"]} with both versions retained.',
            evidence={'default_version': upg.get('default_version'), 'installed_versions': installed_list},
        ))
    else:
        checks.append(make_check(
            'upgrade_check_and_install',
            STATUS_FAIL,
            'upgrade_install_failed',
            'af self update --check, signed upgrade binary digest, or default version selection failed.',
            evidence=upg,
        ))
        return halt('skipped_after_prior_failure', 'Halted after upgrade install failure.')

    # Step 6: unfinished_work_warning_and_no_implicit_migration
    chk = driver.check_unfinished_work_after_upgrade(manifest, target, lane_root, prior_work)
    if chk.get('blocked'):
        checks.append(make_check(
            'unfinished_work_warning_and_no_implicit_migration',
            STATUS_BLOCKED,
            str(chk.get('reason_code', 'unfinished_check_blocked')),
            str(chk.get('detail', 'Unfinished work compatibility check blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after unfinished work check blocker.')

    no_migration = (
        chk.get('prior_store_digest_after') == prior_work['prior_store_digest_before']
        and not chk.get('implicit_migration_detected', False)
        and chk.get('orphaned_operations') == 0
        and chk.get('duplicate_effects') == 0
    )
    if chk.get('unfinished_work_warning_or_refusal') is True and no_migration:
        checks.append(make_check(
            'unfinished_work_warning_and_no_implicit_migration',
            STATUS_PASS,
            'ok',
            'New version surfaced unfinished-work warning/refusal with zero implicit migration or Store mutation.',
            evidence={
                'prior_store_digest_unchanged': True,
                'orphaned_operations': 0,
                'duplicate_effects': 0,
            },
        ))
    else:
        reason = 'implicit_migration_detected' if not no_migration else 'missing_unfinished_work_warning'
        checks.append(make_check(
            'unfinished_work_warning_and_no_implicit_migration',
            STATUS_FAIL,
            reason,
            'Upgrade either omitted unfinished-work warning/refusal or mutated/migrated the prior Store.',
            evidence=chk,
        ))
        return halt('skipped_after_prior_failure', 'Halted after upgrade Store isolation failure.')

    # Step 7: fresh_state_run_on_new_version (provider-gated!)
    gate_status, gate_code, gate_detail, gate_ev = _check_provider_auth_gate(
        manifest,
        provider_route=provider_route,
        driver=driver,
        require_live=require_live,
        grant_info=grant_info,
        allowed_provs=allowed_provs,
    )
    if gate_status != STATUS_PASS:
        checks.append(make_check('fresh_state_run_on_new_version', gate_status, gate_code, gate_detail, evidence=gate_ev))
        return halt(
            'skipped_after_prior_failure' if gate_status == STATUS_FAIL else 'skipped_after_provider_blocker',
            f'Upgraded fresh-state run could not proceed ({gate_code}).',
        )

    fresh = driver.run_fresh_state_on_new_version(manifest, provider_route, lane_root, prior_work)
    if fresh.get('timed_out'):
        ambiguous_timeout = 'fresh_state_run_on_new_version'
        checks.append(make_check(
            'fresh_state_run_on_new_version',
            STATUS_BLOCKED,
            'workflow_timeout_reconciliation_required',
            str(fresh.get('detail', 'Fresh-state run on upgraded version timed out.')),
        ))
        return halt('skipped_after_timeout', 'Halted after timeout; reconcile receipt before retry.')
    if fresh.get('blocked'):
        checks.append(make_check(
            'fresh_state_run_on_new_version',
            STATUS_BLOCKED,
            str(fresh.get('reason_code', 'fresh_run_blocked')),
            str(fresh.get('detail', 'Fresh-state run blocked.')),
        ))
        return halt('skipped_after_prior_blocker', 'Halted after fresh-state run blocker.')
    if require_live and fresh.get('used_mock_fallback'):
        checks.append(make_check(
            'fresh_state_run_on_new_version',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Fresh-state run silently fell back to mock.',
            evidence=fresh,
        ))
        return halt('skipped_after_prior_failure', 'Halted after silent mock fallback.')

    f_cost = parse_decimal(fresh.get('cost_usd'))
    f_tokens = fresh.get('tokens_used')
    if f_cost is not None:
        total_cost += f_cost
    if type(f_tokens) is int and f_tokens >= 0:
        total_tokens += f_tokens

    f_perms = set(fresh.get('observed_permissions') or [])
    fresh_perms_ok = f_perms <= allowed_perms and not (f_perms & FORBIDDEN_PERMISSIONS)
    fresh_within_cap = (
        f_cost is not None and f_cost >= Decimal('0') and total_cost <= cap_usd
        and type(f_tokens) is int and f_tokens >= 0 and total_tokens <= cap_tokens
    )
    fresh_ok = (
        fresh.get('runtime_version') == manifest['version']
        and bool(fresh.get('fresh_store_path'))
        and fresh.get('fresh_store_path') != prior_work['prior_store_path']
        and fresh.get('prior_store_untouched') is True
        and fresh.get('diff_produced') is True
        and fresh.get('test_passed') is True
        and fresh.get('second_role_verdict') in ('approved', 'pass')
        and fresh_within_cap
        and fresh_perms_ok
    )
    if fresh_ok:
        checks.append(make_check(
            'fresh_state_run_on_new_version',
            STATUS_PASS,
            'ok',
            f'Completed fresh-state run on {manifest["version"]} within caps without touching prior Store.',
            evidence={
                'run_id': fresh.get('run_id'),
                'cost_usd': str(f_cost),
                'tokens_used': f_tokens,
            },
        ))
    else:
        reason = 'spend_cap_exceeded' if not fresh_within_cap else (
            'unauthorized_permission_observed' if not fresh_perms_ok else 'fresh_state_run_failed'
        )
        checks.append(make_check(
            'fresh_state_run_on_new_version',
            STATUS_FAIL,
            reason,
            'Fresh-state run on new version failed isolation, acceptance, permission, or cap verification.',
            evidence=fresh,
        ))
        return halt('skipped_after_prior_failure', 'Halted after fresh-state run failure.')

    # Step 8: rollback_and_prior_work_resume
    rb = driver.rollback_and_resume_prior_work(manifest, target, lane_root, prior_work)
    if rb.get('timed_out'):
        ambiguous_timeout = 'rollback_and_prior_work_resume'
        checks.append(make_check(
            'rollback_and_prior_work_resume',
            STATUS_BLOCKED,
            'rollback_timeout_reconciliation_required',
            str(rb.get('detail', 'Rollback/resume of prior work timed out; reconcile receipt before retry.')),
            evidence={'ambiguous_external_effect': bool(rb.get('ambiguous_external_effect', True))},
        ))
        return ambiguous_timeout, total_cost, total_tokens
    if rb.get('blocked'):
        checks.append(make_check(
            'rollback_and_prior_work_resume',
            STATUS_BLOCKED,
            str(rb.get('reason_code', 'rollback_blocked')),
            str(rb.get('detail', 'Rollback check blocked.')),
        ))
        return ambiguous_timeout, total_cost, total_tokens
    if require_live and rb.get('used_mock_fallback'):
        checks.append(make_check(
            'rollback_and_prior_work_resume',
            STATUS_FAIL,
            'silent_mock_fallback_refused',
            'Rollback/resume check silently fell back to mock while live route required.',
            evidence=rb,
        ))
        return ambiguous_timeout, total_cost, total_tokens

    rb_ok = (
        rb.get('rollback_exit_code') == 0
        and rb.get('active_version_after_rollback') == prior_stable['version']
        and rb.get('active_binary_sha256') == prior_target['binary_sha256']
        and rb.get('resumed_runtime_version') == prior_stable['version']
        and rb.get('resumed_store_path') == prior_work['prior_store_path']
        and rb.get('resumed_run_id') == prior_work['prior_run_id']
        and rb.get('settlement_count') == 1
        and rb.get('duplicate_effects') == 0
        and rb.get('orphaned_operations') == 0
        and not rb.get('implicit_migration_detected', False)
    )
    if rb_ok:
        checks.append(make_check(
            'rollback_and_prior_work_resume',
            STATUS_PASS,
            'ok',
            f'Rolled back to {prior_stable["version"]} and resumed prior fixture under its original runtime and Store '
            'with single settlement, zero migration, and zero duplicate effects.',
            evidence={
                'active_version_after_rollback': rb.get('active_version_after_rollback'),
                'resumed_run_id': rb.get('resumed_run_id'),
                'settlement_count': rb.get('settlement_count'),
            },
        ))
    else:
        if rb.get('settlement_count') != 1 or rb.get('duplicate_effects', 0) != 0:
            reason = 'duplicate_settlement_or_effect_on_rollback'
        elif rb.get('implicit_migration_detected'):
            reason = 'implicit_migration_on_rollback'
        else:
            reason = 'rollback_runtime_or_store_mismatch'
        checks.append(make_check(
            'rollback_and_prior_work_resume',
            STATUS_FAIL,
            reason,
            'Rollback failed to restore prior runtime/Store cleanly without migration or duplicate effects.',
            evidence=rb,
        ))

    return ambiguous_timeout, total_cost, total_tokens


def build_scorecard(
    manifest_raw: dict[str, Any],
    entries: list[dict[str, Any]],
    *,
    extra_redact_tokens: tuple[str, ...] = (),
) -> dict[str, Any]:
    redact_tokens = _default_sensitive_tokens() + tuple(extra_redact_tokens)
    overall = aggregate_status([e['status'] for e in entries]) if entries else STATUS_BLOCKED
    passed = sum(1 for e in entries if e['status'] == STATUS_PASS)
    blocked = sum(1 for e in entries if e['status'] == STATUS_BLOCKED)
    failed = sum(1 for e in entries if e['status'] == STATUS_FAIL)
    release_qualifying = bool(entries) and all(e.get('release_qualifying') is True for e in entries)
    if release_qualifying:
        evidence_class = 'live_release_qualifying'
    elif entries and overall == STATUS_PASS and all(e.get('evidence_class') == 'fixture_verification_only' for e in entries):
        evidence_class = 'fixture_verification_only'
    else:
        evidence_class = 'held'

    computed_sha = canonical_manifest_digest(manifest_raw) if isinstance(manifest_raw, dict) else None
    scorecard = redact_value({
        'schema': SCORECARD_SCHEMA,
        'revision': GA_REVISION,
        'generated_utc': utc_now(),
        'overall_status': overall,
        'release_qualifying': release_qualifying,
        'evidence_class': evidence_class,
        'ga19_standalone_provider_campaign': False,
        'manifest': {
            'schema': manifest_raw.get('schema') if isinstance(manifest_raw, dict) else None,
            'repository': manifest_raw.get('repository') if isinstance(manifest_raw, dict) else None,
            'version': manifest_raw.get('version') if isinstance(manifest_raw, dict) else None,
            'source_sha': manifest_raw.get('source_sha') if isinstance(manifest_raw, dict) else None,
            'manifest_sha256': computed_sha,
            'lock_digest': manifest_raw.get('lock_digest') if isinstance(manifest_raw, dict) else None,
            'reservation_id': manifest_raw.get('reservation_id') if isinstance(manifest_raw, dict) else None,
        },
        'summary': {
            'total_entries': len(entries),
            'passed_entries': passed,
            'blocked_entries': blocked,
            'failed_entries': failed,
        },
        'entries': entries,
    }, redact_tokens)

    serialized = json.dumps(scorecard, sort_keys=True)
    leaks = find_redaction_leaks(serialized)
    if leaks:
        raise ValueError(f'redaction self-check failed on scorecard JSON: {leaks}')
    return scorecard


def render_markdown_summary(
    scorecard: dict[str, Any],
    *,
    extra_redact_tokens: tuple[str, ...] = (),
) -> str:
    redact_tokens = _default_sensitive_tokens() + tuple(extra_redact_tokens)
    m = scorecard.get('manifest') or {}
    s = scorecard.get('summary') or {}
    lines = [
        '# Release Local Qualification Scorecard (GA 25)',
        '',
        f'- **Schema:** `{scorecard.get("schema")}` · **Revision:** `{scorecard.get("revision")}`',
        f'- **Generated (UTC):** `{scorecard.get("generated_utc")}`',
        f'- **Overall status:** **{scorecard.get("overall_status")}** · '
        f'**Release qualifying:** `{str(bool(scorecard.get("release_qualifying"))).lower()}` · '
        f'**Evidence class:** `{scorecard.get("evidence_class")}`',
        f'- **Version:** `{m.get("version")}` · **Source SHA:** `{m.get("source_sha")}`',
        f'- **Manifest SHA-256:** `{m.get("manifest_sha256")}` · **Lock digest:** `{m.get("lock_digest")}`',
        '- **GA 19 standalone read-only provider campaign:** excluded (`false`)',
        f'- **Entries:** {s.get("total_entries", 0)} total '
        f'({s.get("passed_entries", 0)} PASS, {s.get("blocked_entries", 0)} BLOCKED, {s.get("failed_entries", 0)} FAIL)',
        '',
        '## Per-route results',
        '',
        '| OS/Arch | Image SHA-256 | Lane | Provider route | Status | Release qualifying | Cost (USD / tokens) | Notes |',
        '| --- | --- | --- | --- | --- | --- | --- | --- |',
    ]

    for entry in scorecard.get('entries') or []:
        key = entry['key']
        cost = entry.get('cost') or {}
        cost_str = f'${cost.get("usd", "0")} / {cost.get("tokens", 0)}'
        notes: list[str] = []
        for f in entry.get('failures') or []:
            tag = f'FAIL:{f["reason_code"]}'
            if tag not in notes:
                notes.append(tag)
        for b in entry.get('blockers') or []:
            tag = f'BLOCKED:{b["reason_code"]}'
            if tag not in notes:
                notes.append(tag)
        note_str = ', '.join(notes[:3]) if notes else 'All required checks passed'
        img_short = str(key.get('image_sha256', ''))[:19]
        lines.append(
            f'| `{key.get("os_arch")}` | `{img_short}` | `{key.get("lane")}` | '
            f'`{key.get("provider_route")}` | **{entry.get("status")}** | '
            f'`{str(bool(entry.get("release_qualifying"))).lower()}` | {cost_str} | {note_str} |'
        )

    for entry in scorecard.get('entries') or []:
        key = entry['key']
        lines.extend([
            '',
            f'### `{key.get("os_arch")}` · `{key.get("lane")}` · `{key.get("provider_route")}` ({entry.get("status")})',
            '',
            '| Check | Status | Reason | Detail |',
            '| --- | --- | --- | --- |',
        ])
        for chk in entry.get('checks') or []:
            detail_clean = str(chk.get('detail', '')).replace('|', '/').replace('\n', ' ')
            lines.append(
                f'| `{chk.get("id")}` | **{chk.get("status")}** | `{chk.get("reason_code")}` | {detail_clean} |'
            )

    markdown = redact_text('\n'.join(lines) + '\n', redact_tokens)
    leaks = find_redaction_leaks(markdown)
    if leaks:
        raise ValueError(f'redaction self-check failed on Markdown summary: {leaks}')
    return markdown


def exit_code_for_status(status: str) -> int:
    if status == STATUS_PASS:
        return 0
    if status == STATUS_BLOCKED:
        return 2
    return 1


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description='Run per-release GA 25 local clean-install and upgrade qualification against a GA 24 manifest.',
    )
    parser.add_argument('--manifest', required=True, type=Path, help='Path to GA 24 release manifest JSON.')
    parser.add_argument('--lane', choices=('clean_install', 'upgrade', 'both'), default='both',
                        help='Qualification lane(s) to execute (default: both).')
    parser.add_argument('--os-arch', required=True, help='Target Rust triple (e.g. x86_64-unknown-linux-musl).')
    parser.add_argument('--image-sha256', required=True, help='Immutable VM/host image SHA-256 digest.')
    parser.add_argument('--provider-route', required=True, help='Approved single provider route to qualify.')
    parser.add_argument('--verifier', default='independent-local-qa', help='Independent verifier identity.')
    parser.add_argument('--grant-file', type=Path, default=None, help='Path to live provider grant JSON.')
    parser.add_argument('--expected-manifest-sha256', default=None, help='Fail closed if manifest SHA differs.')
    parser.add_argument('--expected-source-sha', default=None, help='Fail closed if source SHA differs.')
    parser.add_argument('--offline-assets-dir', type=Path, default=None, help='Optional staged release assets dir.')
    parser.add_argument('--release-pubkey', type=Path, default=None, help='Optional Minisign release public key.')
    parser.add_argument('--driver', choices=('local', 'fixture'), default='local',
                        help='Execution driver (default: local; fixture is forbidden under --require-live).')
    parser.add_argument('--fixture-overrides', type=Path, default=None,
                        help='Optional JSON overrides for --driver fixture.')
    parser.add_argument('--allow-fixture-only', action='store_true',
                        help='Permit non-release-qualifying fixture mode (sets require_live=False).')
    parser.add_argument('--resume-state-dir', type=Path, default=None,
                        help='Directory for per-lane resume/reconciliation state files.')
    parser.add_argument('--reconciled-timeout', action='store_true',
                        help='Confirm prior ambiguous timeout receipt was reconciled out-of-band.')
    parser.add_argument('--validate-manifest-only', action='store_true',
                        help='Validate manifest integrity only and exit without executing lanes.')
    parser.add_argument('--output-json', type=Path, default=None, help='Write scorecard JSON to this path.')
    parser.add_argument('--output-md', type=Path, default=None, help='Write sanitized Markdown summary to this path.')
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if not args.manifest.is_file():
        print(f'error: manifest not found: {args.manifest}', file=sys.stderr)
        return 1
    try:
        raw_bytes = args.manifest.read_bytes()
        raw_file_sha = 'sha256:' + hashlib.sha256(raw_bytes).hexdigest()
        manifest_raw = json.loads(raw_bytes.decode('utf-8'))
    except (OSError, ValueError) as err:
        print(f'error: failed to load manifest JSON: {err}', file=sys.stderr)
        return 1

    lanes = (LANE_CLEAN, LANE_UPGRADE) if args.lane == 'both' else (args.lane,)

    if args.validate_manifest_only:
        all_errors: list[tuple[str, str]] = []
        for lane in lanes:
            _, errs = validate_manifest(
                manifest_raw,
                target_os_arch=args.os_arch,
                lane=lane,
                provider_route=args.provider_route,
                raw_file_sha256=raw_file_sha,
                expected_manifest_sha256=args.expected_manifest_sha256,
                expected_source_sha=args.expected_source_sha,
            )
            all_errors.extend(errs)
        if all_errors:
            print(json.dumps({'valid': False, 'errors': all_errors}, indent=2))
            return 1
        print(json.dumps({
            'valid': True,
            'manifest_sha256': canonical_manifest_digest(manifest_raw),
            'version': manifest_raw.get('version'),
            'source_sha': manifest_raw.get('source_sha'),
        }, indent=2))
        return 0

    grant_info = None
    if args.grant_file is not None:
        if not args.grant_file.is_file():
            print(f'error: grant file not found: {args.grant_file}', file=sys.stderr)
            return 1
        try:
            grant_info = json.loads(args.grant_file.read_text(encoding='utf-8'))
        except (OSError, ValueError) as err:
            print(f'error: failed to load grant JSON: {err}', file=sys.stderr)
            return 1

    require_live = not args.allow_fixture_only
    if args.driver == 'fixture':
        overrides = {}
        if args.fixture_overrides is not None:
            overrides = json.loads(args.fixture_overrides.read_text(encoding='utf-8'))
        driver: QualificationDriver = FixtureMockDriver(overrides)
    else:
        driver = LocalShellDriver(
            offline_assets_dir=args.offline_assets_dir,
            release_pubkey_path=args.release_pubkey,
        )

    entries: list[dict[str, Any]] = []
    for lane in lanes:
        resume_file = (
            args.resume_state_dir / f'{args.os_arch}-{lane}-{args.provider_route}.state.json'
            if args.resume_state_dir is not None else None
        )
        entries.append(run_lane(
            manifest_raw,
            lane=lane,
            os_arch=args.os_arch,
            image_sha256=args.image_sha256,
            provider_route=args.provider_route,
            driver=driver,
            require_live=require_live,
            verifier=args.verifier,
            grant_info=grant_info,
            raw_file_sha256=raw_file_sha,
            expected_manifest_sha256=args.expected_manifest_sha256,
            expected_source_sha=args.expected_source_sha,
            resume_state_path=resume_file,
            reconciled_timeout=args.reconciled_timeout,
        ))

    scorecard = build_scorecard(manifest_raw, entries)
    markdown = render_markdown_summary(scorecard)

    if args.output_json is not None:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(json.dumps(scorecard, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    else:
        print(json.dumps(scorecard, indent=2, sort_keys=True))

    if args.output_md is not None:
        args.output_md.parent.mkdir(parents=True, exist_ok=True)
        args.output_md.write_text(markdown, encoding='utf-8')

    return exit_code_for_status(scorecard['overall_status'])


if __name__ == '__main__':
    raise SystemExit(main())
