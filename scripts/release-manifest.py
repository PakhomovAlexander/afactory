#!/usr/bin/env python3
"""Repeatable per-version release manifest and qualification-gate automation (GA 24).

Binds one immutable af.release-manifest/1 document per version to exact repository,
source SHA, release commit SHA, target matrix, verified archive and executable
SHA-256 digests, minisign signature verification status, installer, .af/af.lock
digest, schema/example/policy/fixture/test revisions, upstream GA receipts
(01, 06, 11, 18, 20, 21), and explicit spend/signing authority.

Reuses the release controller's exclusive repository lease and reservation
semantics without modifying af.dev-release-run/3 state schema parity.
"""
import argparse
import contextlib
from datetime import datetime, timezone
import fcntl
import hashlib
import importlib.util
import json
import math
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.parse import urlsplit

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))
import devrec_records  # noqa: E402
import release_policy  # noqa: E402

MANIFEST_SCHEMA = 'af.release-manifest/1'
QUALIFICATION_SCHEMA = 'af.release-qualification/1'
GRANT_SCHEMA = 'af.release-grant/1'
PROVENANCE_SCHEMA = 'af.release-provenance/1'
EXT_REPORT_SCHEMA = 'afl/ext-test-report@1'
GA_REVISION = 'GA-20261229.2'

REQUIRED_UPSTREAM_RECEIPTS = ('01', '06', '11', '18', '20', '21')
EXCLUDED_GA_IDS = ('10', '19', '26', '35')
QUALIFICATION_GATES = ('25', '28', '32')
ACCEPTED_RECEIPT_STATES = ('accepted', 'verified', 'passed')
PASSING_CHECK_STATUSES = ('pass', 'passed', 'ok')
VALID_TEST_CLASSES = ('functional', 'e2e', 'uix', 'perf')
POISON_PATTERNS = (
    re.compile(r'https?://[^\s/@]+@', re.I),
    re.compile(r'(?:^|[\s"\'(])/(?:Users|home|var/folders|private/var)/'),
    re.compile(r'\bfile://', re.I),
    re.compile(r'\b(?:ghp_|github_pat_|x-access-token[:@]|bearer\s+[A-Za-z0-9._-]{8,})', re.I),
)

RELEASE_VERSION_RE = re.compile(
    r'^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-rc\.([1-9][0-9]*))?$'
)
SHA40_RE = re.compile(r'^[0-9a-f]{40}$')
SHA64_RE = re.compile(r'^[0-9a-f]{64}$')
DIGEST_RE = re.compile(r'^sha256:[0-9a-f]{64}$')
REPO_RE = re.compile(r'^[A-Za-z0-9-]+/[A-Za-z0-9_.-]+$')
ISO_UTC_RE = re.compile(r'^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$')
TARGET_RE = re.compile(r'^[a-z0-9_]+-(?:apple-darwin|unknown-linux-musl)$')
CHECKSUM_LINE_RE = re.compile(r'^([0-9a-f]{64})  (?:\./)?([A-Za-z0-9_.-]+)$')

STATE_LIMIT_BYTES = 512 * 1024
SMALL_FILE_LIMIT_BYTES = 1024 * 1024
CHECKSUM_LIMIT_BYTES = 64 * 1024


class ManifestError(ValueError):
    """Fail-closed release manifest or qualification-gate refusal."""


def _load_script_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise ManifestError(f'internal_error: cannot load module from {path}')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def canonical_json_bytes(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode('utf-8')


def pretty_json_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False) + '\n').encode('utf-8')


def sha256_bytes(data):
    return 'sha256:' + hashlib.sha256(data).hexdigest()


def compute_manifest_sha256(manifest):
    body = {key: value for key, value in manifest.items() if key != 'manifest_sha256'}
    return sha256_bytes(canonical_json_bytes(body))


def _ensure_no_symlink_components(path, stop_at=None):
    path = Path(os.path.abspath(path))
    stop = Path(os.path.abspath(stop_at)) if stop_at is not None else None
    chain = []
    current = path
    while True:
        chain.append(current)
        if stop is not None and current == stop:
            break
        if current.parent == current:
            break
        current = current.parent
    for component in reversed(chain):
        if os.path.lexists(component):
            meta = component.lstat()
            if stat.S_ISLNK(meta.st_mode):
                raise ManifestError(f'foreign_state: symlink refused at {component}')


def _read_regular_bytes(path, *, max_bytes=SMALL_FILE_LIMIT_BYTES, label='file'):
    path = Path(path)
    if not os.path.lexists(path):
        raise ManifestError(f'missing_input: {label} not found: {path}')
    if path.is_symlink() or not path.is_file():
        raise ManifestError(f'foreign_state: expected regular file for {label}: {path}')
    size = path.stat().st_size
    if max_bytes is not None and size > max_bytes:
        raise ManifestError(f'state_budget: {label} exceeds {max_bytes} bytes: {path}')
    with path.open('rb') as stream:
        data = stream.read(max_bytes + 1 if max_bytes is not None else -1)
    if max_bytes is not None and len(data) > max_bytes:
        raise ManifestError(f'state_budget: {label} exceeds {max_bytes} bytes: {path}')
    return data


def _read_json_object(path, *, max_bytes=SMALL_FILE_LIMIT_BYTES, label='JSON document'):
    raw = _read_regular_bytes(path, max_bytes=max_bytes, label=label)
    try:
        doc = json.loads(raw.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise ManifestError(f'invalid_json: malformed {label}: {error}') from error
    if not isinstance(doc, dict):
        raise ManifestError(f'invalid_json: expected JSON object for {label}')
    return doc, raw


def sha256_file(path, *, max_bytes=None, label='file'):
    path = Path(path)
    if not os.path.lexists(path):
        raise ManifestError(f'missing_input: {label} not found: {path}')
    if path.is_symlink() or not path.is_file():
        raise ManifestError(f'foreign_state: expected regular file for {label}: {path}')
    digest = hashlib.sha256()
    total = 0
    with path.open('rb') as stream:
        while True:
            chunk = stream.read(65536)
            if not chunk:
                break
            total += len(chunk)
            if max_bytes is not None and total > max_bytes:
                raise ManifestError(f'state_budget: {label} exceeds {max_bytes} bytes: {path}')
            digest.update(chunk)
    return 'sha256:' + digest.hexdigest(), total


def _sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic_write_bytes(path, data, *, mode=0o600):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.is_symlink():
        raise ManifestError(f'foreign_state: refusing symlink overwrite at {path}')
    temporary = path.with_name(f'.{path.name}.{os.getpid()}.tmp')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, mode)
    os.fchmod(fd, mode)
    try:
        with os.fdopen(fd, 'wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
        _sync_directory(path.parent)
    finally:
        temporary.unlink(missing_ok=True)


def atomic_write_json(path, doc, *, mode=0o600, max_bytes=STATE_LIMIT_BYTES):
    data = pretty_json_bytes(doc)
    if max_bytes is not None and len(data) > max_bytes:
        raise ManifestError(f'state_budget: document exceeds {max_bytes} bytes')
    atomic_write_bytes(path, data, mode=mode)
    return sha256_bytes(data)


@contextlib.contextmanager
def state_lease(directory, *, repo_root=None):
    """Acquire the exact same exclusive repository lease used by scripts/dev-release.py."""
    directory = Path(os.path.abspath(directory))
    _ensure_no_symlink_components(directory)
    if repo_root is not None:
        resolved_root = Path(repo_root).resolve()
        resolved_dir = directory.resolve()
        if resolved_dir == resolved_root or resolved_root in resolved_dir.parents:
            raise ManifestError('state_permissions: state directory must be outside source checkout')
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    meta = directory.lstat()
    if stat.S_ISLNK(meta.st_mode) or not stat.S_ISDIR(meta.st_mode) or meta.st_uid != os.getuid():
        raise ManifestError('state_permissions: require owned non-symlink state directory')
    if meta.st_mode & 0o077:
        raise ManifestError('state_permissions: chmod 700 the state directory')
    lock_path = directory / 'lock'
    if lock_path.is_symlink():
        raise ManifestError('foreign_state: lock symlink refused')
    fd = os.open(lock_path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'a') as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise ManifestError(
                'concurrent_release: another controller holds the repository lease'
            ) from error
        yield directory


def _parse_utc(timestamp, *, label='timestamp'):
    if not isinstance(timestamp, str) or not ISO_UTC_RE.fullmatch(timestamp):
        raise ManifestError(f'invalid_timestamp: {label} must be YYYY-MM-DDTHH:MM:SSZ')
    try:
        return datetime.strptime(timestamp, '%Y-%m-%dT%H:%M:%SZ').replace(tzinfo=timezone.utc)
    except ValueError as error:
        raise ManifestError(f'invalid_timestamp: invalid calendar date in {label}') from error


def _normalize_ga_id(value):
    if isinstance(value, int) and not isinstance(value, bool):
        value = f'{value:02d}'
    if not isinstance(value, str):
        raise ManifestError('invalid_receipt: GA receipt id must be a string')
    cleaned = value.strip().upper().removeprefix('GA-')
    if re.fullmatch(r'[0-9]', cleaned):
        cleaned = '0' + cleaned
    if cleaned in EXCLUDED_GA_IDS:
        raise ManifestError(
            f'excluded_ga_receipt: GA {cleaned} is excluded by owner decision and cannot gate release qualification'
        )
    return cleaned


def manifest_schema():
    digest = {'type': 'string', 'pattern': r'^sha256:[0-9a-f]{64}$'}
    nullable_digest = {'anyOf': [digest, {'type': 'null'}]}
    sha40 = {'type': 'string', 'pattern': r'^[0-9a-f]{40}$'}
    nullable_str = {'type': ['string', 'null']}
    tree_rev = {
        'type': 'object',
        'additionalProperties': False,
        'required': ['sha256', 'file_count', 'paths'],
        'properties': {
            'sha256': digest,
            'file_count': {'type': 'integer', 'minimum': 0},
            'paths': {'type': 'array', 'items': {'type': 'string'}},
        },
    }
    tests_rev = {
        'type': 'object',
        'additionalProperties': False,
        'required': ['sha256', 'file_count', 'paths', 'catalog_sha256'],
        'properties': {
            'sha256': digest,
            'file_count': {'type': 'integer', 'minimum': 0},
            'paths': {'type': 'array', 'items': {'type': 'string'}},
            'catalog_sha256': digest,
        },
    }
    artifact_entry = {
        'type': 'object',
        'additionalProperties': False,
        'required': [
            'archive_name', 'archive_sha256', 'archive_bytes',
            'executable_member', 'executable_sha256', 'executable_bytes',
            'provisional_only',
        ],
        'properties': {
            'archive_name': {'type': 'string', 'minLength': 1},
            'archive_sha256': nullable_digest,
            'archive_bytes': {'type': ['integer', 'null'], 'minimum': 1},
            'executable_member': {'const': 'af'},
            'executable_sha256': nullable_digest,
            'executable_bytes': {'type': ['integer', 'null'], 'minimum': 1},
            'provisional_only': {'type': 'boolean'},
        },
    }
    provenance_obj = {
        'type': 'object',
        'additionalProperties': False,
        'required': ['schema', 'version', 'source', 'repository', 'run_id', 'sha256'],
        'properties': {
            'schema': {'const': PROVENANCE_SCHEMA},
            'version': {'type': 'string', 'minLength': 1},
            'source': sha40,
            'repository': {'type': 'string', 'minLength': 1},
            'run_id': {'type': 'string', 'pattern': r'^[0-9]+$'},
            'sha256': digest,
        },
    }
    receipt_entry = {
        'type': 'object',
        'additionalProperties': False,
        'required': [
            'id', 'revision', 'state', 'source_sha',
            'manifest_sha256', 'receipt_sha256', 'verifier', 'checks_count',
        ],
        'properties': {
            'id': {'enum': list(REQUIRED_UPSTREAM_RECEIPTS)},
            'revision': {'const': GA_REVISION},
            'state': {'enum': list(ACCEPTED_RECEIPT_STATES)},
            'source_sha': sha40,
            'manifest_sha256': nullable_str,
            'receipt_sha256': digest,
            'verifier': {'type': 'string', 'minLength': 1},
            'checks_count': {'type': 'integer', 'minimum': 1},
        },
    }
    return {
        '$schema': 'https://json-schema.org/draft/2020-12/schema',
        '$id': 'urn:af:schema:release-manifest:1',
        'title': MANIFEST_SCHEMA,
        'type': 'object',
        'additionalProperties': False,
        'required': [
            'schema', 'ga_revision', 'manifest_sha256', 'mode', 'repository',
            'source_sha', 'release_commit_sha', 'version', 'tag', 'prerelease',
            'profile', 'controller_run_identity', 'targets', 'artifacts',
            'signature', 'installer', 'lock', 'components', 'validation',
            'upstream_receipts', 'authority', 'run_urls',
        ],
        'properties': {
            'schema': {'const': MANIFEST_SCHEMA},
            'ga_revision': {'const': GA_REVISION},
            'manifest_sha256': digest,
            'mode': {'enum': ['signed', 'provisional']},
            'repository': {'type': 'string', 'pattern': REPO_RE.pattern},
            'source_sha': sha40,
            'release_commit_sha': sha40,
            'version': {'type': 'string', 'pattern': RELEASE_VERSION_RE.pattern},
            'tag': {'type': 'string', 'minLength': 2},
            'prerelease': {'type': 'boolean'},
            'profile': {'enum': ['fast', 'full', 'custom']},
            'controller_run_identity': {'anyOf': [
                {'type': 'string', 'pattern': r'^[0-9a-f]{64}$'}, {'type': 'null'}
            ]},
            'targets': {
                'type': 'array', 'minItems': 1, 'uniqueItems': True,
                'items': {'type': 'string', 'pattern': TARGET_RE.pattern},
            },
            'artifacts': {'type': 'object', 'additionalProperties': artifact_entry},
            'signature': {
                'type': 'object',
                'additionalProperties': False,
                'required': [
                    'status', 'public_key_path', 'public_key_sha256',
                    'checksums_sha256', 'signature_sha256', 'trusted_comment',
                    'provenance', 'provisional_reason',
                ],
                'properties': {
                    'status': {'enum': ['verified', 'provisional_unsigned']},
                    'public_key_path': {'const': 'crates/af/keys/release.pub'},
                    'public_key_sha256': digest,
                    'checksums_sha256': nullable_digest,
                    'signature_sha256': nullable_digest,
                    'trusted_comment': nullable_str,
                    'provenance': {'anyOf': [provenance_obj, {'type': 'null'}]},
                    'provisional_reason': nullable_str,
                },
            },
            'installer': {
                'type': 'object',
                'additionalProperties': False,
                'required': ['path', 'sha256', 'embedded_release_key_matches'],
                'properties': {
                    'path': {'const': 'install.sh'},
                    'sha256': digest,
                    'embedded_release_key_matches': {'const': True},
                },
            },
            'lock': {
                'type': 'object',
                'additionalProperties': False,
                'required': ['path', 'sha256', 'pinned_version', 'digests', 'pin_mode', 'pin_status'],
                'properties': {
                    'path': {'const': '.af/af.lock'},
                    'sha256': digest,
                    'pinned_version': {'type': 'string', 'pattern': RELEASE_VERSION_RE.pattern},
                    'digests': {'type': 'object', 'additionalProperties': digest},
                    'pin_mode': {'enum': ['prospective', 'exact']},
                    'pin_status': {'enum': ['matches_manifest', 'pending_pin_pr']},
                },
            },
            'components': {
                'type': 'object',
                'additionalProperties': False,
                'required': [
                    'schemas', 'examples', 'policy', 'fixtures', 'tests',
                    'release_contract', 'native_reference_lock',
                ],
                'properties': {
                    'schemas': tree_rev,
                    'examples': tree_rev,
                    'policy': tree_rev,
                    'fixtures': tree_rev,
                    'tests': tests_rev,
                    'release_contract': {
                        'type': 'object',
                        'additionalProperties': False,
                        'required': ['path', 'sha256', 'schema', 'version', 'source', 'capabilities'],
                        'properties': {
                            'path': {'const': 'scripts/release-contract.json'},
                            'sha256': digest,
                            'schema': {'const': 'af.dev-release-contract/2'},
                            'version': {'type': 'string', 'pattern': RELEASE_VERSION_RE.pattern},
                            'source': sha40,
                            'capabilities': digest,
                        },
                    },
                    'native_reference_lock': {
                        'type': 'object',
                        'additionalProperties': False,
                        'required': [
                            'status', 'cross_os_claim_eligible', 'lock_sha256',
                            'report_sha256', 'note',
                        ],
                        'properties': {
                            'status': {'enum': ['verified', 'stale_hold']},
                            'cross_os_claim_eligible': {'type': 'boolean'},
                            'lock_sha256': nullable_digest,
                            'report_sha256': nullable_digest,
                            'note': {'type': 'string', 'minLength': 1},
                        },
                    },
                },
            },
            'validation': {
                'type': 'object',
                'additionalProperties': False,
                'required': ['profile', 'selected_classes', 'test_plan_sha256'],
                'properties': {
                    'profile': {'enum': ['fast', 'full', 'custom']},
                    'selected_classes': {'type': 'array', 'items': {'type': 'string'}},
                    'test_plan_sha256': nullable_digest,
                },
            },
            'upstream_receipts': {
                'type': 'object',
                'additionalProperties': False,
                'required': ['status', 'required_ids', 'receipts'],
                'properties': {
                    'status': {'enum': ['complete', 'workflow_only']},
                    'required_ids': {
                        'type': 'array',
                        'items': {'enum': list(REQUIRED_UPSTREAM_RECEIPTS)},
                    },
                    'receipts': {'type': 'object', 'additionalProperties': receipt_entry},
                },
            },
            'authority': {
                'type': 'object',
                'additionalProperties': False,
                'required': [
                    'status', 'grant_id', 'approved_by', 'spend_limit_usd',
                    'af_task_tokens_limit', 'signing_authorized', 'expires_utc', 'grant_sha256',
                ],
                'properties': {
                    'status': {'enum': ['granted', 'workflow_only']},
                    'grant_id': nullable_str,
                    'approved_by': nullable_str,
                    'spend_limit_usd': {'type': ['number', 'null'], 'minimum': 0},
                    'af_task_tokens_limit': {'type': ['integer', 'null'], 'minimum': 0},
                    'signing_authorized': {'type': ['boolean', 'null']},
                    'expires_utc': nullable_str,
                    'grant_sha256': nullable_digest,
                },
            },
            'run_urls': {
                'type': 'object',
                'additionalProperties': False,
                'required': ['release_workflow', 'pull_request', 'release_page', 'qualification_workflow'],
                'properties': {
                    'release_workflow': nullable_str,
                    'pull_request': nullable_str,
                    'release_page': nullable_str,
                    'qualification_workflow': nullable_str,
                },
            },
        },
    }


def qualification_schema():
    digest = {'type': 'string', 'pattern': r'^sha256:[0-9a-f]{64}$'}
    nullable_digest = {'anyOf': [digest, {'type': 'null'}]}
    nullable_str = {'type': ['string', 'null']}
    gate_entry = {
        'type': 'object',
        'additionalProperties': False,
        'required': [
            'status', 'manifest_sha256', 'receipt_sha256', 'run_url',
            'updated', 'invalidated_reason',
        ],
        'properties': {
            'status': {'enum': ['pending', 'complete', 'invalidated', 'failed']},
            'manifest_sha256': nullable_digest,
            'receipt_sha256': nullable_digest,
            'run_url': nullable_str,
            'updated': {'type': ['integer', 'null']},
            'invalidated_reason': nullable_str,
        },
    }
    return {
        '$schema': 'https://json-schema.org/draft/2020-12/schema',
        '$id': 'urn:af:schema:release-qualification:1',
        'title': QUALIFICATION_SCHEMA,
        'type': 'object',
        'additionalProperties': False,
        'required': [
            'schema', 'ga_revision', 'repository', 'version', 'tag',
            'controller_run_identity', 'manifest_sha256', 'invocation_count',
            'reuse_count', 'charge_count', 'status', 'created', 'updated',
            'steps', 'gates', 'history',
        ],
        'properties': {
            'schema': {'const': QUALIFICATION_SCHEMA},
            'ga_revision': {'const': GA_REVISION},
            'repository': {'type': 'string', 'pattern': REPO_RE.pattern},
            'version': {'type': 'string', 'pattern': RELEASE_VERSION_RE.pattern},
            'tag': {'type': 'string', 'minLength': 2},
            'controller_run_identity': {'anyOf': [
                {'type': 'string', 'pattern': r'^[0-9a-f]{64}$'}, {'type': 'null'}
            ]},
            'manifest_sha256': digest,
            'invocation_count': {'type': 'integer', 'minimum': 1},
            'reuse_count': {'type': 'integer', 'minimum': 0},
            'charge_count': {'type': 'integer', 'minimum': 1},
            'status': {'enum': ['in_progress', 'ready_for_qualification', 'qualified', 'invalidated', 'failed']},
            'created': {'type': 'integer'},
            'updated': {'type': 'integer'},
            'steps': {'type': 'object'},
            'gates': {
                'type': 'object',
                'additionalProperties': False,
                'required': list(QUALIFICATION_GATES),
                'properties': {gate: gate_entry for gate in QUALIFICATION_GATES},
            },
            'history': {'type': 'array', 'items': {'type': 'object'}},
        },
    }


def _is_nonneg_int(value):
    return type(value) is int and value >= 0


def _is_pos_int(value):
    return type(value) is int and value > 0


def _is_nonneg_number(value):
    return not isinstance(value, bool) and isinstance(value, (int, float)) and math.isfinite(value) and value >= 0


def _is_digest(value):
    return isinstance(value, str) and bool(DIGEST_RE.fullmatch(value))


def _is_sha40(value):
    return isinstance(value, str) and bool(SHA40_RE.fullmatch(value))


def _is_sha64(value):
    return isinstance(value, str) and bool(SHA64_RE.fullmatch(value))


def _reject_poisoned_string(value, label):
    if not isinstance(value, str):
        return
    if '\0' in value:
        raise ManifestError(f'invalid_manifest: NUL byte refused in {label}')
    for pattern in POISON_PATTERNS:
        if pattern.search(value):
            raise ManifestError(
                f'unredacted_secret_or_path: {label} contains credential-bearing URL or local host path'
            )


def _reject_poisoned_strings(node, path='manifest'):
    if isinstance(node, str):
        _reject_poisoned_string(node, path)
    elif isinstance(node, dict):
        for key, value in node.items():
            if isinstance(key, str):
                _reject_poisoned_string(key, f'{path}.{key}')
            _reject_poisoned_strings(value, f'{path}.{key}')
    elif isinstance(node, list):
        for index, item in enumerate(node):
            _reject_poisoned_strings(item, f'{path}[{index}]')


def _validate_safe_url(value, label):
    if value is None:
        return None
    if not isinstance(value, str) or not value.strip():
        raise ManifestError(f'invalid_manifest: {label} must be a non-empty https URL or null')
    cleaned = value.strip()
    if any(ch.isspace() or ord(ch) < 32 for ch in cleaned):
        raise ManifestError(f'invalid_manifest: {label} contains whitespace or control characters')
    _reject_poisoned_string(cleaned, label)
    parsed = urlsplit(cleaned)
    if (parsed.scheme != 'https' or not parsed.hostname
            or parsed.username is not None or parsed.password is not None
            or '@' in parsed.netloc):
        raise ManifestError(
            f'invalid_manifest: {label} must be a credential-free https:// URL'
        )
    return cleaned


def _validate_receipt_state(state, *, ga_id, error_code):
    if not isinstance(state, str):
        raise ManifestError(
            f'{error_code}: GA {ga_id} state is {state!r}, expected accepted/verified/passed'
        )
    normalized = state.strip().lower()
    if normalized not in ACCEPTED_RECEIPT_STATES:
        raise ManifestError(
            f'{error_code}: GA {ga_id} state is {state!r}, expected accepted/verified/passed'
        )
    return normalized


def _validate_receipt_checks(checks, *, ga_id, error_code):
    if not isinstance(checks, list) or not checks:
        raise ManifestError(f'{error_code}: GA {ga_id} has no recorded passing checks')
    for index, item in enumerate(checks):
        if isinstance(item, str):
            if not item.strip():
                raise ManifestError(f'{error_code}: GA {ga_id} checks[{index}] is blank')
            _reject_poisoned_string(item, f'GA {ga_id} checks[{index}]')
        elif isinstance(item, dict):
            if not item:
                raise ManifestError(f'{error_code}: GA {ga_id} checks[{index}] is empty')
            status_fields = [key for key in ('status', 'result') if key in item]
            if not status_fields:
                raise ManifestError(
                    f'{error_code}: GA {ga_id} checks[{index}] dict missing explicit status/result'
                )
            for field in status_fields:
                val = item[field]
                if not isinstance(val, str) or val.strip().lower() not in PASSING_CHECK_STATUSES:
                    raise ManifestError(
                        f'{error_code}: GA {ga_id} checks[{index}].{field} is {val!r}; refusing non-passing check'
                    )
        else:
            raise ManifestError(f'{error_code}: GA {ga_id} checks[{index}] has unsupported type')


def _validate_rel_paths(paths, label):
    if not isinstance(paths, list) or any(not isinstance(p, str) or not p for p in paths):
        raise ManifestError(f'invalid_manifest: {label} must be a list of relative paths')
    for rel in paths:
        if rel.startswith('/') or '\\' in rel or '..' in rel.split('/'):
            raise ManifestError(f'invalid_manifest: unsafe path {rel!r} in {label}')
        _reject_poisoned_string(rel, label)


def _validate_tree_rev(obj, label, *, require_nonempty=False, require_catalog=False):
    expected_keys = {'sha256', 'file_count', 'paths'}
    if require_catalog:
        expected_keys.add('catalog_sha256')
    if not isinstance(obj, dict) or set(obj) != expected_keys:
        raise ManifestError(f'invalid_manifest: invalid {label} component structure')
    if not _is_digest(obj['sha256']):
        raise ManifestError(f'invalid_manifest: invalid sha256 in {label}')
    if not _is_nonneg_int(obj['file_count']):
        raise ManifestError(f'invalid_manifest: invalid file_count in {label}')
    if require_nonempty and obj['file_count'] < 1:
        raise ManifestError(f'invalid_manifest: {label} must contain at least one file')
    _validate_rel_paths(obj['paths'], f'{label}.paths')
    if require_catalog and not _is_digest(obj['catalog_sha256']):
        raise ManifestError(f'invalid_manifest: invalid catalog_sha256 in {label}')


def validate_manifest(manifest):
    if not isinstance(manifest, dict):
        raise ManifestError('invalid_manifest: manifest must be a JSON object')
    schema = manifest_schema()
    expected_keys = set(schema['required'])
    if set(manifest) != expected_keys:
        missing = sorted(expected_keys - set(manifest))
        extra = sorted(set(manifest) - expected_keys)
        raise ManifestError(f'invalid_manifest: key mismatch missing={missing} extra={extra}')
    _reject_poisoned_strings(manifest)
    if manifest['schema'] != MANIFEST_SCHEMA:
        raise ManifestError('invalid_manifest: unsupported manifest schema')
    if manifest['ga_revision'] != GA_REVISION:
        raise ManifestError('invalid_manifest: unsupported GA revision')
    if not _is_digest(manifest['manifest_sha256']):
        raise ManifestError('invalid_manifest: malformed manifest_sha256')
    recomputed = compute_manifest_sha256(manifest)
    if manifest['manifest_sha256'] != recomputed:
        raise ManifestError(
            f'invalid_manifest: manifest_sha256 mismatch (recorded {manifest["manifest_sha256"]}, '
            f'computed {recomputed})'
        )
    if not isinstance(manifest['repository'], str) or not REPO_RE.fullmatch(manifest['repository']):
        raise ManifestError('invalid_manifest: invalid repository')
    for field in ('source_sha', 'release_commit_sha'):
        if not _is_sha40(manifest[field]):
            raise ManifestError(f'invalid_manifest: invalid {field}')
    version = manifest['version']
    if not isinstance(version, str) or not RELEASE_VERSION_RE.fullmatch(version):
        raise ManifestError('invalid_manifest: invalid version')
    if manifest['tag'] != 'v' + version:
        raise ManifestError('invalid_manifest: tag differs from version')
    if type(manifest['prerelease']) is not bool or manifest['prerelease'] != ('-rc.' in version):
        raise ManifestError('invalid_manifest: prerelease disagrees with version')
    if manifest['profile'] not in ('fast', 'full', 'custom'):
        raise ManifestError(f'invalid_manifest: invalid profile {manifest["profile"]!r}')
    ctrl_id = manifest['controller_run_identity']
    if ctrl_id is not None and not _is_sha64(ctrl_id):
        raise ManifestError('invalid_manifest: controller_run_identity must be 64-hex or null')
    mode = manifest['mode']
    if mode not in ('signed', 'provisional'):
        raise ManifestError('invalid_manifest: unsupported mode')
    targets = manifest['targets']
    if (not isinstance(targets, list) or not targets
            or any(not isinstance(t, str) or not TARGET_RE.fullmatch(t) for t in targets)
            or targets != sorted(set(targets))):
        raise ManifestError('invalid_manifest: invalid targets list')
    artifacts = manifest['artifacts']
    if not isinstance(artifacts, dict) or sorted(artifacts) != targets:
        raise ManifestError('invalid_manifest: artifacts keys differ from targets')
    for target, row in artifacts.items():
        if not isinstance(row, dict) or set(row) != {
            'archive_name', 'archive_sha256', 'archive_bytes',
            'executable_member', 'executable_sha256', 'executable_bytes', 'provisional_only',
        }:
            raise ManifestError(f'invalid_manifest: invalid artifact row for {target}')
        if row['archive_name'] != f'af-v{version}-{target}.tar.gz':
            raise ManifestError(f'invalid_manifest: archive name mismatch for {target}')
        if row['executable_member'] != 'af' or type(row['provisional_only']) is not bool:
            raise ManifestError(f'invalid_manifest: invalid executable metadata for {target}')
        if mode == 'signed':
            if row['provisional_only']:
                raise ManifestError(f'invalid_manifest: signed manifest cannot mark {target} provisional')
            for dfield in ('archive_sha256', 'executable_sha256'):
                if not _is_digest(row[dfield]):
                    raise ManifestError(f'invalid_manifest: missing/invalid {dfield} for {target}')
            for bfield in ('archive_bytes', 'executable_bytes'):
                if not _is_pos_int(row[bfield]):
                    raise ManifestError(f'invalid_manifest: missing/invalid {bfield} for {target}')
        else:
            if not row['provisional_only']:
                raise ManifestError(f'invalid_manifest: provisional manifest must mark {target} provisional_only')
            nullable_fields = (
                row['archive_sha256'], row['archive_bytes'],
                row['executable_sha256'], row['executable_bytes'],
            )
            if not all(v is None for v in nullable_fields):
                if (not _is_digest(row['archive_sha256']) or not _is_digest(row['executable_sha256'])
                        or not _is_pos_int(row['archive_bytes']) or not _is_pos_int(row['executable_bytes'])):
                    raise ManifestError(f'invalid_manifest: malformed provisional artifact fields for {target}')
    sig = manifest['signature']
    if not isinstance(sig, dict) or set(sig) != {
        'status', 'public_key_path', 'public_key_sha256', 'checksums_sha256',
        'signature_sha256', 'trusted_comment', 'provenance', 'provisional_reason',
    }:
        raise ManifestError('invalid_manifest: invalid signature object')
    if sig['public_key_path'] != 'crates/af/keys/release.pub' or not _is_digest(sig['public_key_sha256']):
        raise ManifestError('invalid_manifest: invalid release public key metadata')
    if mode == 'signed':
        if sig['status'] != 'verified' or sig['provisional_reason'] is not None:
            raise ManifestError('invalid_signature: signed manifest requires verified signature status')
        if (not _is_digest(sig['checksums_sha256'])
                or not _is_digest(sig['signature_sha256'])
                or sig['trusted_comment'] != f'af v{version}'
                or not isinstance(sig['provenance'], dict)):
            raise ManifestError('invalid_signature: incomplete signed metadata')
        prov = sig['provenance']
        if (set(prov) != {'schema', 'version', 'source', 'repository', 'run_id', 'sha256'}
                or prov['schema'] != PROVENANCE_SCHEMA
                or prov['version'] != version
                or prov['source'] != manifest['release_commit_sha']
                or prov['repository'] != manifest['repository']
                or not isinstance(prov['run_id'], str)
                or not re.fullmatch(r'[0-9]+', prov['run_id'])
                or not _is_digest(prov['sha256'])):
            raise ManifestError('provenance_mismatch: manifest provenance disagrees with release identity')
    else:
        if (sig['status'] != 'provisional_unsigned'
                or not isinstance(sig['provisional_reason'], str)
                or not sig['provisional_reason'].strip()
                or sig['checksums_sha256'] is not None
                or sig['signature_sha256'] is not None
                or sig['trusted_comment'] is not None
                or sig['provenance'] is not None):
            raise ManifestError('invalid_manifest: provisional manifest must record provisional_unsigned reason only')
    installer = manifest['installer']
    if (not isinstance(installer, dict)
            or set(installer) != {'path', 'sha256', 'embedded_release_key_matches'}
            or installer['path'] != 'install.sh'
            or not _is_digest(installer['sha256'])
            or installer['embedded_release_key_matches'] is not True):
        raise ManifestError('installer_key_mismatch: invalid installer record')
    lock = manifest['lock']
    if (not isinstance(lock, dict)
            or set(lock) != {'path', 'sha256', 'pinned_version', 'digests', 'pin_mode', 'pin_status'}
            or lock['path'] != '.af/af.lock'
            or not _is_digest(lock['sha256'])
            or not isinstance(lock['pinned_version'], str)
            or not RELEASE_VERSION_RE.fullmatch(lock['pinned_version'])
            or lock['pin_mode'] not in ('prospective', 'exact')
            or lock['pin_status'] not in ('matches_manifest', 'pending_pin_pr')
            or not isinstance(lock['digests'], dict)
            or not lock['digests']
            or any(not isinstance(k, str) or not TARGET_RE.fullmatch(k) or not _is_digest(v)
                   for k, v in lock['digests'].items())):
        raise ManifestError('invalid_pin: invalid lock record in manifest')
    if lock['pin_mode'] == 'exact' and lock['pin_status'] != 'matches_manifest':
        raise ManifestError('invalid_pin: exact pin mode requires matches_manifest status')
    if lock['pin_status'] == 'matches_manifest':
        if lock['pinned_version'] != version:
            raise ManifestError('invalid_pin: pinned_version disagrees with manifest version')
        if sorted(lock['digests']) != targets:
            raise ManifestError('invalid_pin: lock targets disagree with manifest targets')
        for target in targets:
            if artifacts[target]['archive_sha256'] is None or artifacts[target]['archive_sha256'] != lock['digests'][target]:
                raise ManifestError(f'invalid_pin: lock digest mismatch for {target}')

    components = manifest['components']
    expected_components = {
        'schemas', 'examples', 'policy', 'fixtures', 'tests',
        'release_contract', 'native_reference_lock',
    }
    if not isinstance(components, dict) or set(components) != expected_components:
        raise ManifestError('invalid_manifest: invalid components structure')
    _validate_tree_rev(components['schemas'], 'components.schemas', require_nonempty=True)
    _validate_tree_rev(components['examples'], 'components.examples')
    _validate_tree_rev(components['policy'], 'components.policy', require_nonempty=True)
    _validate_tree_rev(components['fixtures'], 'components.fixtures')
    _validate_tree_rev(components['tests'], 'components.tests', require_catalog=True)
    rc = components['release_contract']
    if (not isinstance(rc, dict)
            or set(rc) != {'path', 'sha256', 'schema', 'version', 'source', 'capabilities'}
            or rc['path'] != 'scripts/release-contract.json'
            or not _is_digest(rc['sha256'])
            or rc['schema'] != 'af.dev-release-contract/2'
            or not isinstance(rc['version'], str)
            or not RELEASE_VERSION_RE.fullmatch(rc['version'])
            or not _is_sha40(rc['source'])
            or not _is_digest(rc['capabilities'])):
        raise ManifestError('invalid_manifest: invalid components.release_contract')
    if mode == 'signed' and (rc['version'] != version or rc['source'] != manifest['source_sha']):
        raise ManifestError(
            'stale_release_contract: signed manifest release_contract version/source disagrees with manifest'
        )
    nrl = components['native_reference_lock']
    if (not isinstance(nrl, dict)
            or set(nrl) != {'status', 'cross_os_claim_eligible', 'lock_sha256', 'report_sha256', 'note'}
            or nrl['status'] not in ('verified', 'stale_hold')
            or type(nrl['cross_os_claim_eligible']) is not bool
            or not isinstance(nrl['note'], str) or not nrl['note'].strip()):
        raise ManifestError('invalid_manifest: invalid components.native_reference_lock')
    if nrl['status'] == 'verified':
        if (nrl['cross_os_claim_eligible'] is not True
                or not _is_digest(nrl['lock_sha256'])
                or not _is_digest(nrl['report_sha256'])):
            raise ManifestError(
                'native_reference_unqualified: verified native_reference_lock requires '
                'cross_os_claim_eligible=true, lock_sha256, and report_sha256'
            )
    else:
        if (nrl['cross_os_claim_eligible'] is not False
                or nrl['lock_sha256'] is not None
                or nrl['report_sha256'] is not None):
            raise ManifestError(
                'native_reference_unqualified: stale_hold native_reference_lock cannot claim cross_os_claim_eligible'
            )

    validation = manifest['validation']
    if (not isinstance(validation, dict)
            or set(validation) != {'profile', 'selected_classes', 'test_plan_sha256'}
            or validation['profile'] != manifest['profile']
            or not isinstance(validation['selected_classes'], list)
            or not validation['selected_classes']
            or len(set(validation['selected_classes'])) != len(validation['selected_classes'])
            or any(c not in VALID_TEST_CLASSES for c in validation['selected_classes'])
            or (validation['test_plan_sha256'] is not None and not _is_digest(validation['test_plan_sha256']))):
        raise ManifestError('invalid_manifest: invalid validation object')

    upstream = manifest['upstream_receipts']
    if (not isinstance(upstream, dict)
            or set(upstream) != {'status', 'required_ids', 'receipts'}
            or upstream['status'] not in ('complete', 'workflow_only')
            or not isinstance(upstream['required_ids'], list)
            or tuple(upstream['required_ids']) != REQUIRED_UPSTREAM_RECEIPTS
            or not isinstance(upstream['receipts'], dict)):
        raise ManifestError('invalid_manifest: invalid upstream_receipts structure')
    receipt_keys = {
        'id', 'revision', 'state', 'source_sha',
        'manifest_sha256', 'receipt_sha256', 'verifier', 'checks_count',
    }
    for key, entry in upstream['receipts'].items():
        if key in EXCLUDED_GA_IDS or key not in REQUIRED_UPSTREAM_RECEIPTS:
            raise ManifestError(f'excluded_ga_receipt: invalid upstream receipt id {key!r}')
        if not isinstance(entry, dict) or set(entry) != receipt_keys:
            raise ManifestError(f'invalid_manifest: invalid upstream receipt entry for GA {key}')
        entry_id = _normalize_ga_id(entry.get('id'))
        if entry_id != key:
            raise ManifestError(
                f'invalid_manifest: upstream receipt key {key!r} disagrees with entry id {entry_id!r}'
            )
        if entry['revision'] != GA_REVISION:
            raise ManifestError(f'stale_upstream_receipt: GA {key} revision differs from {GA_REVISION}')
        _validate_receipt_state(entry['state'], ga_id=key, error_code='unaccepted_upstream_receipt')
        if not _is_sha40(entry['source_sha']):
            raise ManifestError(f'stale_upstream_receipt: GA {key} source_sha must be 40-hex')
        if key != '01' and entry['source_sha'] not in (manifest['source_sha'], manifest['release_commit_sha']):
            raise ManifestError(
                f'stale_upstream_receipt: GA {key} source_sha {entry["source_sha"]} differs from manifest source'
            )
        if entry['manifest_sha256'] is not None and (
                not isinstance(entry['manifest_sha256'], str) or not entry['manifest_sha256'].strip()):
            raise ManifestError(f'invalid_manifest: GA {key} manifest_sha256 must be non-empty string or null')
        if not _is_digest(entry['receipt_sha256']):
            raise ManifestError(f'invalid_manifest: GA {key} receipt_sha256 malformed')
        if not isinstance(entry['verifier'], str) or not entry['verifier'].strip():
            raise ManifestError(f'invalid_manifest: GA {key} verifier missing')
        if not _is_pos_int(entry['checks_count']):
            raise ManifestError(f'invalid_manifest: GA {key} checks_count must be positive integer')
    if upstream['status'] == 'workflow_only' and upstream['receipts']:
        raise ManifestError('invalid_manifest: workflow_only upstream_receipts must be empty')
    if upstream['status'] == 'complete' and set(upstream['receipts']) != set(REQUIRED_UPSTREAM_RECEIPTS):
        raise ManifestError('missing_upstream_receipt: complete upstream receipts require 01, 06, 11, 18, 20, 21')

    authority = manifest['authority']
    if (not isinstance(authority, dict)
            or set(authority) != {
                'status', 'grant_id', 'approved_by', 'spend_limit_usd',
                'af_task_tokens_limit', 'signing_authorized', 'expires_utc', 'grant_sha256',
            }
            or authority['status'] not in ('granted', 'workflow_only')):
        raise ManifestError('invalid_manifest: invalid authority structure')
    if authority['status'] == 'granted':
        if (not isinstance(authority['grant_id'], str) or not authority['grant_id'].strip()
                or not isinstance(authority['approved_by'], str) or not authority['approved_by'].strip()
                or not _is_nonneg_number(authority['spend_limit_usd'])
                or not _is_nonneg_int(authority['af_task_tokens_limit'])
                or type(authority['signing_authorized']) is not bool
                or not _is_digest(authority['grant_sha256'])):
            raise ManifestError('missing_grant: incomplete or malformed grant authority in manifest')
        _parse_utc(authority['expires_utc'], label='authority.expires_utc')
    else:
        for field in (
            'grant_id', 'approved_by', 'spend_limit_usd', 'af_task_tokens_limit',
            'signing_authorized', 'expires_utc', 'grant_sha256',
        ):
            if authority[field] is not None:
                raise ManifestError(f'invalid_manifest: workflow_only authority.{field} must be null')

    run_urls = manifest['run_urls']
    expected_url_keys = {'release_workflow', 'pull_request', 'release_page', 'qualification_workflow'}
    if not isinstance(run_urls, dict) or set(run_urls) != expected_url_keys:
        raise ManifestError('invalid_manifest: invalid run_urls object')
    for key, value in run_urls.items():
        _validate_safe_url(value, f'run_urls.{key}')
    return manifest


def validate_qualification(state):
    if not isinstance(state, dict):
        raise ManifestError('foreign_state: qualification state must be an object')
    expected = set(qualification_schema()['required'])
    if set(state) != expected:
        raise ManifestError('foreign_state: qualification state has missing or unknown fields')
    if state['schema'] != QUALIFICATION_SCHEMA or state['ga_revision'] != GA_REVISION:
        raise ManifestError('foreign_state: unsupported qualification schema or GA revision')
    if not isinstance(state['repository'], str) or not REPO_RE.fullmatch(state['repository']):
        raise ManifestError('foreign_state: invalid qualification repository')
    if not isinstance(state['version'], str) or not RELEASE_VERSION_RE.fullmatch(state['version']):
        raise ManifestError('foreign_state: invalid qualification version')
    if state['tag'] != 'v' + state['version']:
        raise ManifestError('foreign_state: qualification tag mismatch')
    if state['controller_run_identity'] is not None and not _is_sha64(state['controller_run_identity']):
        raise ManifestError('foreign_state: invalid qualification controller_run_identity')
    if not _is_digest(state['manifest_sha256']):
        raise ManifestError('foreign_state: invalid qualification manifest_sha256')
    if (not _is_pos_int(state['invocation_count'])
            or not _is_nonneg_int(state['reuse_count'])
            or not _is_pos_int(state['charge_count'])
            or type(state['created']) is not int
            or type(state['updated']) is not int):
        raise ManifestError('foreign_state: invalid qualification counters or timestamps')
    if state['status'] not in ('in_progress', 'ready_for_qualification', 'qualified', 'invalidated', 'failed'):
        raise ManifestError('foreign_state: invalid qualification status')
    if not isinstance(state['steps'], dict) or not isinstance(state['history'], list):
        raise ManifestError('foreign_state: invalid qualification steps or history')
    if not isinstance(state['gates'], dict) or set(state['gates']) != set(QUALIFICATION_GATES):
        raise ManifestError('foreign_state: qualification gates must be exactly 25, 28, 32')
    gate_keys = {'status', 'manifest_sha256', 'receipt_sha256', 'run_url', 'updated', 'invalidated_reason'}
    for gate_id, row in state['gates'].items():
        if (not isinstance(row, dict) or set(row) != gate_keys
                or row['status'] not in ('pending', 'complete', 'invalidated', 'failed')
                or (row['manifest_sha256'] is not None and not _is_digest(row['manifest_sha256']))
                or (row['receipt_sha256'] is not None and not _is_digest(row['receipt_sha256']))
                or (row['updated'] is not None and type(row['updated']) is not int)
                or (row['invalidated_reason'] is not None and not isinstance(row['invalidated_reason'], str))):
            raise ManifestError(f'foreign_state: invalid gate row for GA {gate_id}')
        if row['run_url'] is not None:
            _validate_safe_url(row['run_url'], f'gates.{gate_id}.run_url')
    return state


def tree_digest(root, rel_paths):
    root = Path(root).resolve()
    files = {}
    used_roots = []
    for rel in sorted(set(rel_paths)):
        target = root / rel
        if not os.path.lexists(target):
            continue
        _ensure_no_symlink_components(target, stop_at=root)
        used_roots.append(rel)
        if target.is_file():
            files[rel] = target
        elif target.is_dir():
            for current_root, dirnames, filenames in os.walk(target, followlinks=False):
                dirnames.sort()
                filenames.sort()
                base = Path(current_root)
                for dirname in dirnames:
                    candidate = base / dirname
                    if candidate.is_symlink():
                        raise ManifestError(f'foreign_state: symlink refused in component tree: {candidate}')
                for filename in filenames:
                    candidate = base / filename
                    if candidate.is_symlink() or not candidate.is_file():
                        raise ManifestError(f'foreign_state: non-regular component file refused: {candidate}')
                    files[candidate.relative_to(root).as_posix()] = candidate
        else:
            raise ManifestError(f'foreign_state: unsupported component path: {target}')
    hasher = hashlib.sha256()
    for rel_key in sorted(files):
        data = files[rel_key].read_bytes()
        hasher.update(rel_key.encode('utf-8') + b'\0' + str(len(data)).encode('ascii') + b'\0' + data + b'\0')
    return {
        'sha256': 'sha256:' + hasher.hexdigest(),
        'file_count': len(files),
        'paths': used_roots,
    }


def inspect_archive(archive_path, expected_archive_name, *, expected_executable_sha256=None):
    archive_path = Path(archive_path)
    if archive_path.name != expected_archive_name:
        raise ManifestError(
            f'archive_inventory_mismatch: expected archive {expected_archive_name}, got {archive_path.name}'
        )
    archive_sha256, archive_bytes = sha256_file(archive_path, label=expected_archive_name)
    exe_digest = None
    exe_bytes = None
    try:
        with tarfile.open(archive_path, 'r:gz') as bundle:
            for member in bundle.getmembers():
                raw_name = member.name
                parts = Path(raw_name).parts
                if raw_name.startswith('/') or '..' in parts:
                    raise ManifestError(
                        f'invalid_archive_member: unsafe archive path {raw_name!r} in {expected_archive_name}'
                    )
                normalized = raw_name[2:] if raw_name.startswith('./') else raw_name
                if normalized == 'af':
                    if not member.isfile() or member.issym() or member.islnk():
                        raise ManifestError(
                            f'invalid_archive_member: executable member af in {expected_archive_name} must be a regular file'
                        )
                    if exe_digest is not None:
                        raise ManifestError(
                            f'invalid_archive_member: duplicate af executable member in {expected_archive_name}'
                        )
                    extracted = bundle.extractfile(member)
                    if extracted is None:
                        raise ManifestError(
                            f'invalid_archive_member: unreadable af executable in {expected_archive_name}'
                        )
                    hasher = hashlib.sha256()
                    count = 0
                    while True:
                        chunk = extracted.read(65536)
                        if not chunk:
                            break
                        count += len(chunk)
                        hasher.update(chunk)
                    if count == 0:
                        raise ManifestError(
                            f'invalid_archive_member: empty af executable in {expected_archive_name}'
                        )
                    exe_digest = 'sha256:' + hasher.hexdigest()
                    exe_bytes = count
    except (tarfile.TarError, EOFError, OSError) as error:
        raise ManifestError(
            f'invalid_archive_member: unreadable release archive {expected_archive_name}: {error}'
        ) from error
    if exe_digest is None:
        raise ManifestError(
            f'invalid_archive_member: missing af executable in {expected_archive_name}'
        )
    if expected_executable_sha256 is not None and exe_digest != expected_executable_sha256:
        raise ManifestError(
            f'executable_hash_mismatch: {expected_archive_name} executable {exe_digest} '
            f'differs from expected {expected_executable_sha256}'
        )
    return {
        'archive_name': expected_archive_name,
        'archive_sha256': archive_sha256,
        'archive_bytes': archive_bytes,
        'executable_member': 'af',
        'executable_sha256': exe_digest,
        'executable_bytes': exe_bytes,
        'provisional_only': False,
    }


def verify_signed_bundle(
    assets_dir,
    dist_dir,
    *,
    repo,
    version,
    release_commit_sha,
    targets,
    release_pub_path,
    expected_executables=None,
):
    assets_dir = Path(assets_dir)
    dist_dir = Path(dist_dir)
    release_pub_path = Path(release_pub_path)
    pub_sha, _ = sha256_file(release_pub_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='release.pub')

    sums_path = assets_dir / 'SHA256SUMS'
    sig_path = assets_dir / 'SHA256SUMS.minisig'
    if not os.path.lexists(sums_path):
        raise ManifestError(f'missing_signature: SHA256SUMS missing in {assets_dir}')
    if not os.path.lexists(sig_path):
        raise ManifestError(f'missing_signature: SHA256SUMS.minisig missing in {assets_dir}')
    sums_bytes = _read_regular_bytes(sums_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='SHA256SUMS')
    sig_bytes = _read_regular_bytes(sig_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='SHA256SUMS.minisig')

    minisign = shutil.which('minisign')
    if not minisign:
        raise ManifestError('required_tool: minisign is required to verify signed release bundles')
    result = subprocess.run(
        [minisign, '-V', '-q', '-m', str(sums_path), '-x', str(sig_path), '-p', str(release_pub_path)],
        capture_output=True, text=True, timeout=30,
    )
    if result.returncode != 0:
        raise ManifestError('invalid_signature: SHA256SUMS.minisig failed verification against release.pub')

    try:
        sig_lines = sig_bytes.decode('ascii').splitlines()
    except UnicodeDecodeError as error:
        raise ManifestError('invalid_signature: non-ASCII minisign signature') from error
    expected_comment = f'af v{version}'
    if len(sig_lines) != 4 or sig_lines[2] != f'trusted comment: {expected_comment}':
        raise ManifestError(
            f'invalid_signature: trusted comment differs from expected {expected_comment!r}'
        )

    sums = {}
    try:
        sums_lines = sums_bytes.decode('ascii').splitlines()
    except UnicodeDecodeError as error:
        raise ManifestError('invalid_signature: non-ASCII SHA256SUMS') from error
    for line in sums_lines:
        match = CHECKSUM_LINE_RE.fullmatch(line)
        if not match or match[2] in sums:
            raise ManifestError('invalid_signature: malformed or duplicate SHA256SUMS entry')
        sums[match[2]] = match[1]

    expected_archives = {target: f'af-v{version}-{target}.tar.gz' for target in targets}
    expected_signed_files = set(expected_archives.values()) | {'release-provenance.json'}
    if set(sums) != expected_signed_files:
        raise ManifestError(
            f'archive_inventory_mismatch: signed SHA256SUMS inventory {sorted(sums)} '
            f'differs from expected {sorted(expected_signed_files)}'
        )

    if not dist_dir.is_dir() or dist_dir.is_symlink():
        raise ManifestError(f'missing_input: dist directory missing: {dist_dir}')
    present_archives = {p.name for p in dist_dir.iterdir() if p.name.endswith('.tar.gz')}
    if present_archives != set(expected_archives.values()):
        raise ManifestError(
            f'archive_inventory_mismatch: archive directory contains {sorted(present_archives)}, '
            f'expected {sorted(expected_archives.values())}'
        )

    artifacts = {}
    expected_executables = expected_executables or {}
    for target in targets:
        name = expected_archives[target]
        info = inspect_archive(
            dist_dir / name,
            name,
            expected_executable_sha256=expected_executables.get(target),
        )
        signed_digest = 'sha256:' + sums[name]
        if info['archive_sha256'] != signed_digest:
            raise ManifestError(
                f'archive_hash_mismatch: {name} actual {info["archive_sha256"]} '
                f'differs from signed {signed_digest}'
            )
        artifacts[target] = info

    prov_path = dist_dir / 'release-provenance.json'
    if not os.path.lexists(prov_path):
        prov_path = assets_dir / 'release-provenance.json'
    prov_doc, prov_raw = _read_json_object(prov_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='release-provenance.json')
    prov_sha = sha256_bytes(prov_raw)
    if prov_sha != 'sha256:' + sums['release-provenance.json']:
        raise ManifestError('archive_hash_mismatch: release-provenance.json differs from signed SHA256SUMS')
    if (set(prov_doc) != {'schema', 'version', 'source', 'repository', 'run_id'}
            or prov_doc['schema'] != PROVENANCE_SCHEMA
            or prov_doc['version'] != version
            or prov_doc['source'] != release_commit_sha
            or prov_doc['repository'] != repo
            or not re.fullmatch(r'[0-9]+', str(prov_doc['run_id']))):
        raise ManifestError('provenance_mismatch: release-provenance.json disagrees with release identity')

    signature = {
        'status': 'verified',
        'public_key_path': 'crates/af/keys/release.pub',
        'public_key_sha256': pub_sha,
        'checksums_sha256': sha256_bytes(sums_bytes),
        'signature_sha256': sha256_bytes(sig_bytes),
        'trusted_comment': expected_comment,
        'provenance': {**prov_doc, 'sha256': prov_sha},
        'provisional_reason': None,
    }
    return artifacts, signature


def verify_provisional_bundle(dist_dir, *, version, targets, release_pub_path, reason, expected_executables=None):
    pub_sha, _ = sha256_file(release_pub_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='release.pub')
    artifacts = {}
    expected_executables = expected_executables or {}
    if dist_dir is not None:
        dist_dir = Path(dist_dir)
        if not dist_dir.is_dir() or dist_dir.is_symlink():
            raise ManifestError(f'missing_input: dist directory missing: {dist_dir}')
        for target in targets:
            name = f'af-v{version}-{target}.tar.gz'
            info = inspect_archive(
                dist_dir / name,
                name,
                expected_executable_sha256=expected_executables.get(target),
            )
            info['provisional_only'] = True
            artifacts[target] = info
    else:
        for target in targets:
            artifacts[target] = {
                'archive_name': f'af-v{version}-{target}.tar.gz',
                'archive_sha256': None,
                'archive_bytes': None,
                'executable_member': 'af',
                'executable_sha256': None,
                'executable_bytes': None,
                'provisional_only': True,
            }
    signature = {
        'status': 'provisional_unsigned',
        'public_key_path': 'crates/af/keys/release.pub',
        'public_key_sha256': pub_sha,
        'checksums_sha256': None,
        'signature_sha256': None,
        'trusted_comment': None,
        'provenance': None,
        'provisional_reason': reason or 'source rehearsal prior to signed publication',
    }
    return artifacts, signature


def verify_installer(repo_root, release_pub_path, *, published_installer=None):
    repo_root = Path(repo_root)
    installer_path = repo_root / 'install.sh'
    installer_bytes = _read_regular_bytes(installer_path, label='install.sh')
    if published_installer is not None and os.path.lexists(published_installer):
        published_bytes = _read_regular_bytes(published_installer, label='published install.sh')
        if published_bytes != installer_bytes:
            raise ManifestError('installer_key_mismatch: published install.sh differs from source checkout')
    pub_text = _read_regular_bytes(release_pub_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='release.pub').decode('utf-8').strip()
    installer_text = installer_bytes.decode('utf-8')
    match = re.search(r"^RELEASE_PUB='([^']*)'$", installer_text, re.M)
    if not match or match.group(1).strip() != pub_text:
        raise ManifestError('installer_key_mismatch: install.sh embedded RELEASE_PUB differs from crates/af/keys/release.pub')
    return {
        'path': 'install.sh',
        'sha256': sha256_bytes(installer_bytes),
        'embedded_release_key_matches': True,
    }


def verify_lock_and_pin(
    repo_root,
    *,
    version,
    targets,
    artifacts,
    pin_mode='prospective',
    promote_from=None,
    verify_pin_script=True,
):
    if pin_mode not in ('prospective', 'exact'):
        raise ManifestError(f'invalid_pin: unsupported pin_mode {pin_mode!r}')
    repo_root = Path(repo_root)
    lock_path = repo_root / '.af/af.lock'
    lock_bytes = _read_regular_bytes(lock_path, max_bytes=SMALL_FILE_LIMIT_BYTES, label='.af/af.lock')
    lock_sha = sha256_bytes(lock_bytes)

    af_pin = _load_script_module('release_manifest_af_pin', SCRIPTS_DIR / 'af-pin.py')
    try:
        pinned_version, raw_digests = af_pin.pin(lock_bytes.decode('utf-8'))
    except Exception as error:
        raise ManifestError(f'invalid_pin: cannot parse .af/af.lock: {error}') from error
    if not isinstance(pinned_version, str) or not RELEASE_VERSION_RE.fullmatch(pinned_version):
        raise ManifestError(f'invalid_pin: invalid pinned af version {pinned_version!r}')
    if not raw_digests or any(value is None or not SHA64_RE.fullmatch(value) for value in raw_digests.values()):
        raise ManifestError('invalid_pin: .af/af.lock contains missing or malformed target digests')
    digests = {target: 'sha256:' + value for target, value in sorted(raw_digests.items())}

    pin_script = repo_root / 'scripts/af-pin.py'
    env = {**os.environ, 'AF_PIN_TARGET_BASE': ''}

    def run_pin_cmd(argv):
        if not verify_pin_script:
            return
        if not pin_script.is_file() or pin_script.is_symlink():
            raise ManifestError('invalid_pin: scripts/af-pin.py missing in checkout')
        result = subprocess.run(
            [sys.executable, '-I', str(pin_script), *argv],
            cwd=repo_root, env=env, capture_output=True, text=True, timeout=60,
        )
        if result.returncode != 0:
            detail = (result.stderr or result.stdout).strip().splitlines()
            summary = detail[0] if detail else f'exit {result.returncode}'
            raise ManifestError(f'invalid_pin: af-pin.py refused lock ({summary})')

    if pin_mode == 'exact':
        if pinned_version != version:
            raise ManifestError(f'invalid_pin: .af/af.lock pins {pinned_version}, expected exact {version}')
        if sorted(digests) != targets:
            raise ManifestError('invalid_pin: .af/af.lock targets differ from release matrix')
        for target in targets:
            expected = artifacts[target]['archive_sha256']
            if expected is None:
                raise ManifestError('invalid_pin: exact pin mode requires built archive digests')
            if digests[target] != expected:
                raise ManifestError(
                    f'invalid_pin: .af/af.lock digest for {target} ({digests[target]}) '
                    f'differs from verified archive ({expected})'
                )
        run_pin_cmd(['--check'])
        pin_status = 'matches_manifest'
    else:
        if pinned_version == version:
            if sorted(digests) != targets:
                raise ManifestError('invalid_pin: .af/af.lock targets differ from release matrix')
            for target in targets:
                expected = artifacts[target]['archive_sha256']
                if expected is not None and digests[target] != expected:
                    raise ManifestError(
                        f'invalid_pin: .af/af.lock digest for {target} ({digests[target]}) '
                        f'differs from verified archive ({expected})'
                    )
            run_pin_cmd(['--check'])
            pin_status = 'matches_manifest'
        else:
            changelog_text = _read_regular_bytes(
                repo_root / 'CHANGELOG.md', max_bytes=4 * 1024 * 1024, label='CHANGELOG.md'
            ).decode('utf-8')
            sections = release_policy.release_sections(changelog_text)
            if version in sections:
                if '-rc.' not in version and promote_from and pinned_version != promote_from:
                    raise ManifestError(
                        f'invalid_pin: stable promotion from {promote_from} requires .af/af.lock to pin '
                        f'{promote_from}, found {pinned_version}'
                    )
                run_pin_cmd(['--check'])
            else:
                argv = ['--check-next', version]
                if '-rc.' not in version and promote_from:
                    argv += ['--from', promote_from]
                run_pin_cmd(argv)
            pin_status = 'pending_pin_pr'

    return {
        'path': '.af/af.lock',
        'sha256': lock_sha,
        'pinned_version': pinned_version,
        'digests': digests,
        'pin_mode': pin_mode,
        'pin_status': pin_status,
    }


def verify_native_reference_lock(report_path, *, source_sha, release_commit_sha):
    if report_path is None:
        return {
            'status': 'stale_hold',
            'cross_os_claim_eligible': False,
            'lock_sha256': None,
            'report_sha256': None,
            'note': (
                'GA-01 disposition: cross-OS native extension qualification remains on HOLD until '
                'AFL_REFERENCE_APPROVED_LOCK is refreshed for this candidate and Qualify passes'
            ),
        }
    doc, raw = _read_json_object(report_path, label='native reference report')
    if doc.get('schema') != EXT_REPORT_SCHEMA:
        raise ManifestError(f'native_reference_unqualified: expected schema {EXT_REPORT_SCHEMA}')
    if doc.get('cross_os_claim_eligible') is not True:
        raise ManifestError('native_reference_unqualified: cross_os_claim_eligible is not true')
    lock_digest = doc.get('closure_digest') or doc.get('lock_sha256')
    if not isinstance(lock_digest, str) or not DIGEST_RE.fullmatch(lock_digest):
        raise ManifestError('native_reference_unqualified: missing valid lock closure_digest')
    report_source = doc.get('source_sha')
    if report_source is not None and report_source not in (source_sha, release_commit_sha):
        raise ManifestError(
            f'native_reference_unqualified: report source_sha {report_source} does not match candidate'
        )
    return {
        'status': 'verified',
        'cross_os_claim_eligible': True,
        'lock_sha256': lock_digest,
        'report_sha256': sha256_bytes(raw),
        'note': 'Verified afl/ext-test-report@1 with refreshed AFL_REFERENCE_APPROVED_LOCK',
    }


def collect_components(
    repo_root,
    *,
    version,
    source_sha,
    release_commit_sha,
    verify_release_contract=True,
    native_reference_report=None,
):
    repo_root = Path(repo_root).resolve()
    contract_path = repo_root / 'scripts/release-contract.json'
    contract_doc, contract_raw = _read_json_object(contract_path, label='scripts/release-contract.json')
    if (set(contract_doc) != {'schema', 'version', 'source', 'capabilities'}
            or contract_doc['schema'] != 'af.dev-release-contract/2'
            or not RELEASE_VERSION_RE.fullmatch(str(contract_doc['version']))
            or not SHA40_RE.fullmatch(str(contract_doc['source']))
            or not DIGEST_RE.fullmatch(str(contract_doc['capabilities']))):
        raise ManifestError('stale_release_contract: malformed scripts/release-contract.json')
    if verify_release_contract:
        contract_mod = _load_script_module('release_manifest_contract', SCRIPTS_DIR / 'release-contract.py')
        try:
            checked_version = contract_mod.check(repo_root, verify_bound=True)
        except Exception as error:
            raise ManifestError(f'stale_release_contract: {error}') from error
        if checked_version != version or contract_doc['version'] != version:
            raise ManifestError(
                f'stale_release_contract: release-contract version {contract_doc["version"]} '
                f'differs from manifest version {version}'
            )
        if contract_doc['source'] != source_sha:
            raise ManifestError(
                f'stale_release_contract: release-contract source {contract_doc["source"]} '
                f'differs from approved source_sha {source_sha}'
            )

    test_classes_mod = _load_script_module('release_manifest_test_classes', SCRIPTS_DIR / 'test-classes.py')
    try:
        catalog_sha = sha256_bytes(test_classes_mod.catalog_bytes(repo_root))
    except Exception as error:
        raise ManifestError(f'stale_release_contract: cannot render test catalog: {error}') from error

    schemas_rev = tree_digest(repo_root, ['schemas'])
    if schemas_rev['file_count'] == 0:
        raise ManifestError('missing_input: schemas/ directory is empty or missing')

    examples_rev = tree_digest(repo_root, ['examples', '.af/afl'])
    policy_rev = tree_digest(repo_root, [
        '.config/devrec/.devrec',
        '.af/af.toml',
        '.af/code-policy.toml',
        '.af/report-policy.toml',
        '.af/task-catalog.toml',
        'scripts/release_policy.py',
        'scripts/release-contract.json',
    ])
    if policy_rev['file_count'] == 0:
        raise ManifestError('missing_input: release policy files are missing')

    fixtures_rev = tree_digest(repo_root, [
        'fixtures/telemetry-bench',
        'fixtures/performance/kernel-measure',
        'fixtures/issue-workflows',
    ])
    tests_rev = tree_digest(repo_root, [
        'scripts/test-classes.py',
        'scripts/test-dev-release.py',
        'scripts/test-release-contract.py',
        'scripts/test-release-resolve.py',
        'scripts/test-release-manifest.py',
    ])
    tests_rev['catalog_sha256'] = catalog_sha

    return {
        'schemas': schemas_rev,
        'examples': examples_rev,
        'policy': policy_rev,
        'fixtures': fixtures_rev,
        'tests': tests_rev,
        'release_contract': {
            'path': 'scripts/release-contract.json',
            'sha256': sha256_bytes(contract_raw),
            'schema': contract_doc['schema'],
            'version': contract_doc['version'],
            'source': contract_doc['source'],
            'capabilities': contract_doc['capabilities'],
        },
        'native_reference_lock': verify_native_reference_lock(
            native_reference_report, source_sha=source_sha, release_commit_sha=release_commit_sha
        ),
    }


def _git_is_ancestor(repo_root, ancestor_sha, descendant_sha):
    result = subprocess.run(
        ['git', 'merge-base', '--is-ancestor', ancestor_sha, descendant_sha],
        cwd=repo_root, capture_output=True, text=True, timeout=30,
    )
    return result.returncode == 0


def verify_upstream_receipts(
    receipts_dir,
    *,
    source_sha,
    release_commit_sha,
    baseline_source_sha=None,
    repo_root=None,
    require_all=True,
):
    if receipts_dir is None:
        if require_all:
            raise ManifestError(
                'missing_upstream_receipt: upstream receipts required for '
                + ', '.join(REQUIRED_UPSTREAM_RECEIPTS)
            )
        return {
            'status': 'workflow_only',
            'required_ids': list(REQUIRED_UPSTREAM_RECEIPTS),
            'receipts': {},
        }

    receipts_dir = Path(receipts_dir)
    if receipts_dir.is_symlink() or not receipts_dir.is_dir():
        raise ManifestError(f'missing_upstream_receipt: receipts directory missing: {receipts_dir}')

    discovered = []
    for entry in sorted(receipts_dir.iterdir()):
        if entry.is_symlink():
            raise ManifestError(f'foreign_state: symlink refused in receipts directory: {entry}')
        if entry.is_file() and entry.suffix == '.json':
            match = re.fullmatch(r'(?:GA-)?([0-9]+)(?:-receipt)?\.json', entry.name, re.I)
            if match:
                _normalize_ga_id(match.group(1))
            discovered.append(entry)
        elif entry.is_dir():
            match = re.fullmatch(r'GA-([0-9]+)[A-Z]?', entry.name, re.I)
            if match:
                _normalize_ga_id(match.group(1))
            receipt_file = entry / 'receipt.json'
            if os.path.lexists(receipt_file):
                discovered.append(receipt_file)

    verified = {}
    for path in discovered:
        doc, raw = _read_json_object(path, label=f'upstream receipt {path.name}')
        ga_id = _normalize_ga_id(doc.get('id'))
        if ga_id not in REQUIRED_UPSTREAM_RECEIPTS:
            raise ManifestError(
                f'invalid_receipt: unexpected upstream receipt id {ga_id!r}; '
                f'expected only {", ".join(REQUIRED_UPSTREAM_RECEIPTS)}'
            )
        if ga_id in verified:
            raise ManifestError(f'invalid_receipt: duplicate upstream receipt for GA {ga_id}')
        if doc.get('revision') != GA_REVISION:
            raise ManifestError(
                f'stale_upstream_receipt: GA {ga_id} revision {doc.get("revision")!r} != {GA_REVISION!r}'
            )
        state = _validate_receipt_state(
            doc.get('state'), ga_id=ga_id, error_code='unaccepted_upstream_receipt'
        )
        checks = doc.get('checks')
        _validate_receipt_checks(checks, ga_id=ga_id, error_code='unaccepted_upstream_receipt')
        verifier = doc.get('verifier')
        if not isinstance(verifier, str) or not verifier.strip():
            raise ManifestError(f'unaccepted_upstream_receipt: GA {ga_id} missing verifier identity')
        _reject_poisoned_string(verifier, f'GA {ga_id} verifier')
        rec_source = doc.get('source_sha')
        if not isinstance(rec_source, str) or not SHA40_RE.fullmatch(rec_source):
            raise ManifestError(f'stale_upstream_receipt: GA {ga_id} missing valid 40-hex source_sha')
        if ga_id == '01':
            expected_base = baseline_source_sha or source_sha
            if rec_source != expected_base:
                raise ManifestError(
                    f'stale_upstream_receipt: GA 01 source_sha {rec_source} differs from baseline {expected_base}'
                )
            if (baseline_source_sha and baseline_source_sha != source_sha
                    and repo_root is not None and (Path(repo_root) / '.git').exists()):
                if not _git_is_ancestor(repo_root, baseline_source_sha, source_sha):
                    raise ManifestError(
                        f'stale_upstream_receipt: GA 01 baseline {baseline_source_sha} is not an ancestor of {source_sha}'
                    )
        else:
            if rec_source not in (source_sha, release_commit_sha):
                raise ManifestError(
                    f'stale_upstream_receipt: GA {ga_id} source_sha {rec_source} is stale '
                    f'(expected {source_sha} or {release_commit_sha})'
                )
            if doc.get('blocker'):
                raise ManifestError(
                    f'blocked_upstream_receipt: GA {ga_id} carries unresolved blocker: {doc["blocker"]}'
                )
        rec_manifest = doc.get('manifest_sha256')
        if rec_manifest is not None and not isinstance(rec_manifest, str):
            raise ManifestError(f'invalid_receipt: GA {ga_id} manifest_sha256 must be string or null')
        verified[ga_id] = {
            'id': ga_id,
            'revision': doc['revision'],
            'state': state,
            'source_sha': rec_source,
            'manifest_sha256': rec_manifest,
            'receipt_sha256': sha256_bytes(raw),
            'verifier': verifier.strip(),
            'checks_count': len(checks),
        }

    missing = [ga_id for ga_id in REQUIRED_UPSTREAM_RECEIPTS if ga_id not in verified]
    if missing:
        raise ManifestError(f'missing_upstream_receipt: missing required GA receipts: {", ".join(missing)}')

    return {
        'status': 'complete',
        'required_ids': list(REQUIRED_UPSTREAM_RECEIPTS),
        'receipts': {ga_id: verified[ga_id] for ga_id in REQUIRED_UPSTREAM_RECEIPTS},
    }


def verify_grant(
    grant_path,
    *,
    repository,
    version,
    source_sha,
    require_grant=True,
    require_signing=True,
    now_utc=None,
):
    if grant_path is None:
        if require_grant:
            raise ManifestError('missing_grant: explicit spend and signing authority grant is required')
        return {
            'status': 'workflow_only',
            'grant_id': None,
            'approved_by': None,
            'spend_limit_usd': None,
            'af_task_tokens_limit': None,
            'signing_authorized': None,
            'expires_utc': None,
            'grant_sha256': None,
        }

    doc, raw = _read_json_object(grant_path, label='authority grant')
    allowed_fields = {
        'schema', 'grant_id', 'approved_by', 'spend_limit_usd', 'af_task_tokens_limit',
        'signing_authorized', 'expires_utc', 'repository', 'allowed_version',
        'allowed_source_sha', 'allowed_ga_ids', 'notes',
    }
    required_fields = {
        'schema', 'grant_id', 'approved_by', 'spend_limit_usd', 'af_task_tokens_limit',
        'signing_authorized', 'expires_utc',
    }
    if not required_fields <= set(doc) or set(doc) - allowed_fields:
        raise ManifestError('missing_grant: authority grant has missing or unsupported fields')
    if doc['schema'] != GRANT_SCHEMA:
        raise ManifestError(f'missing_grant: unsupported grant schema {doc["schema"]!r}')
    if not isinstance(doc['grant_id'], str) or not doc['grant_id'].strip():
        raise ManifestError('missing_grant: grant_id must be non-empty')
    if not isinstance(doc['approved_by'], str) or not doc['approved_by'].strip():
        raise ManifestError('missing_grant: approved_by must be non-empty')
    _reject_poisoned_string(doc['grant_id'], 'grant.grant_id')
    _reject_poisoned_string(doc['approved_by'], 'grant.approved_by')
    spend = doc['spend_limit_usd']
    if (isinstance(spend, bool) or not isinstance(spend, (int, float))
            or not math.isfinite(spend) or spend < 0):
        raise ManifestError('missing_grant: spend_limit_usd must be a finite non-negative number')
    tokens = doc['af_task_tokens_limit']
    if type(tokens) is not int or tokens < 0:
        raise ManifestError('missing_grant: af_task_tokens_limit must be a non-negative integer')
    signing = doc['signing_authorized']
    if type(signing) is not bool:
        raise ManifestError('missing_signing_authority: signing_authorized must be boolean')
    if require_signing and not signing:
        raise ManifestError('missing_signing_authority: grant does not authorize release signing')
    expires = _parse_utc(doc['expires_utc'], label='grant.expires_utc')
    now = _parse_utc(now_utc, label='now_utc') if now_utc is not None else datetime.now(timezone.utc)
    if expires <= now:
        raise ManifestError(
            f'expired_grant: grant {doc["grant_id"]} expired at {doc["expires_utc"]}'
        )
    if 'repository' in doc and doc['repository'] != repository:
        raise ManifestError(
            f'grant_scope_mismatch: grant repository {doc["repository"]!r} differs from {repository!r}'
        )
    if 'allowed_version' in doc and doc['allowed_version'] != version:
        raise ManifestError(
            f'grant_scope_mismatch: grant allowed_version {doc["allowed_version"]!r} differs from {version!r}'
        )
    if 'allowed_source_sha' in doc and doc['allowed_source_sha'] != source_sha:
        raise ManifestError(
            f'grant_scope_mismatch: grant allowed_source_sha {doc["allowed_source_sha"]!r} differs from {source_sha!r}'
        )
    if 'allowed_ga_ids' in doc:
        if not isinstance(doc['allowed_ga_ids'], list) or not doc['allowed_ga_ids']:
            raise ManifestError('grant_scope_mismatch: allowed_ga_ids must be a non-empty list')
        normalized_ga_ids = [_normalize_ga_id(item) for item in doc['allowed_ga_ids']]
        if '24' not in normalized_ga_ids:
            raise ManifestError(
                'grant_scope_mismatch: grant allowed_ga_ids does not authorize GA 24'
            )

    return {
        'status': 'granted',
        'grant_id': doc['grant_id'].strip(),
        'approved_by': doc['approved_by'].strip(),
        'spend_limit_usd': spend,
        'af_task_tokens_limit': tokens,
        'signing_authorized': signing,
        'expires_utc': doc['expires_utc'],
        'grant_sha256': sha256_bytes(raw),
    }


def _resolve_test_plan(test_plan_json=None, test_plan_file=None, *, release_commit_sha, version):
    raw = None
    if test_plan_file is not None:
        doc, raw = _read_json_object(test_plan_file, label='test plan')
    elif test_plan_json:
        raw = test_plan_json.encode('utf-8')
        try:
            doc = json.loads(test_plan_json)
        except json.JSONDecodeError as error:
            raise ManifestError(f'invalid_json: malformed --test-plan-json: {error}') from error
        if not isinstance(doc, dict):
            raise ManifestError('invalid_json: test plan must be a JSON object')
    else:
        return None
    tc = _load_script_module('release_manifest_tc_validate', SCRIPTS_DIR / 'test-classes.py')
    try:
        tc.validate_plan(doc)
    except ValueError as error:
        raise ManifestError(f'stale_validation_plan: {error}') from error
    if doc.get('sha') != release_commit_sha or doc.get('version') != version:
        raise ManifestError(
            f'stale_validation_plan: plan sha/version ({doc.get("sha")}, {doc.get("version")}) '
            f'differs from release ({release_commit_sha}, {version})'
        )
    return {
        'profile': doc['profile'],
        'selected_classes': list(doc['selected']),
        'test_plan_sha256': sha256_bytes(canonical_json_bytes(doc)),
    }


def build_manifest(
    *,
    repo_root,
    repository,
    version,
    source_sha,
    release_commit_sha=None,
    assets_dir=None,
    dist_dir=None,
    provisional=False,
    provisional_reason=None,
    profile='fast',
    controller_run_identity=None,
    pin_mode='prospective',
    promote_from=None,
    verify_pin_script=True,
    verify_release_contract=True,
    receipts_dir=None,
    baseline_source_sha=None,
    grant_path=None,
    require_cut_gate=False,
    now_utc=None,
    test_plan_json=None,
    test_plan_file=None,
    native_reference_report=None,
    expected_executables=None,
    run_urls=None,
):
    repo_root = Path(repo_root).resolve()
    if not REPO_RE.fullmatch(str(repository)):
        raise ManifestError(f'invalid_manifest: invalid repository {repository!r}')
    if not RELEASE_VERSION_RE.fullmatch(str(version)):
        raise ManifestError(f'invalid_manifest: invalid release version {version!r}')
    if not SHA40_RE.fullmatch(str(source_sha)):
        raise ManifestError(f'invalid_manifest: invalid source_sha {source_sha!r}')
    release_commit_sha = release_commit_sha or source_sha
    if not SHA40_RE.fullmatch(str(release_commit_sha)):
        raise ManifestError(f'invalid_manifest: invalid release_commit_sha {release_commit_sha!r}')
    if controller_run_identity is not None and not SHA64_RE.fullmatch(str(controller_run_identity)):
        raise ManifestError('invalid_manifest: controller_run_identity must be 64-hex or null')
    if require_cut_gate and provisional:
        raise ManifestError('unsigned_candidate: real release cut requires signed artifacts, not --provisional')

    matrix = release_policy.build_matrix(repo_root)
    targets = sorted(row['target'] for row in matrix['include'])
    release_pub_path = repo_root / 'crates/af/keys/release.pub'

    if provisional:
        mode = 'provisional'
        artifacts, signature = verify_provisional_bundle(
            dist_dir,
            version=version,
            targets=targets,
            release_pub_path=release_pub_path,
            reason=provisional_reason,
            expected_executables=expected_executables,
        )
    else:
        if assets_dir is None:
            raise ManifestError('missing_signature: signed manifest requires --assets-dir with signed bundle')
        mode = 'signed'
        artifacts, signature = verify_signed_bundle(
            assets_dir,
            dist_dir if dist_dir is not None else assets_dir,
            repo=repository,
            version=version,
            release_commit_sha=release_commit_sha,
            targets=targets,
            release_pub_path=release_pub_path,
            expected_executables=expected_executables,
        )

    published_installer = Path(assets_dir) / 'install.sh' if assets_dir is not None else None
    installer = verify_installer(repo_root, release_pub_path, published_installer=published_installer)
    lock = verify_lock_and_pin(
        repo_root,
        version=version,
        targets=targets,
        artifacts=artifacts,
        pin_mode=pin_mode,
        promote_from=promote_from,
        verify_pin_script=verify_pin_script,
    )
    components = collect_components(
        repo_root,
        version=version,
        source_sha=source_sha,
        release_commit_sha=release_commit_sha,
        verify_release_contract=verify_release_contract,
        native_reference_report=native_reference_report,
    )
    upstream = verify_upstream_receipts(
        receipts_dir,
        source_sha=source_sha,
        release_commit_sha=release_commit_sha,
        baseline_source_sha=baseline_source_sha,
        repo_root=repo_root,
        require_all=require_cut_gate or (receipts_dir is not None),
    )
    authority = verify_grant(
        grant_path,
        repository=repository,
        version=version,
        source_sha=source_sha,
        require_grant=require_cut_gate or (grant_path is not None),
        require_signing=not provisional,
        now_utc=now_utc,
    )

    plan_info = _resolve_test_plan(
        test_plan_json=test_plan_json,
        test_plan_file=test_plan_file,
        release_commit_sha=release_commit_sha,
        version=version,
    )
    if plan_info is None:
        if profile not in ('fast', 'full', 'custom'):
            raise ManifestError(f'invalid_manifest: invalid profile {profile!r}')
        selected = ['functional', 'e2e', 'uix', 'perf'] if profile == 'full' else ['functional', 'e2e', 'uix']
        validation = {'profile': profile, 'selected_classes': selected, 'test_plan_sha256': None}
    else:
        validation = plan_info
        profile = plan_info['profile']

    urls = {
        'release_workflow': None,
        'pull_request': None,
        'release_page': None,
        'qualification_workflow': None,
    }
    if run_urls:
        unknown_url_keys = set(run_urls) - set(urls)
        if unknown_url_keys:
            raise ManifestError(f'invalid_manifest: unknown run_urls keys {sorted(unknown_url_keys)}')
        for key, value in run_urls.items():
            urls[key] = _validate_safe_url(value, f'run_urls.{key}')

    manifest = {
        'schema': MANIFEST_SCHEMA,
        'ga_revision': GA_REVISION,
        'mode': mode,
        'repository': repository,
        'source_sha': source_sha,
        'release_commit_sha': release_commit_sha,
        'version': version,
        'tag': 'v' + version,
        'prerelease': '-rc.' in version,
        'profile': profile,
        'controller_run_identity': controller_run_identity,
        'targets': targets,
        'artifacts': artifacts,
        'signature': signature,
        'installer': installer,
        'lock': lock,
        'components': components,
        'validation': validation,
        'upstream_receipts': upstream,
        'authority': authority,
        'run_urls': urls,
    }
    manifest['manifest_sha256'] = compute_manifest_sha256(manifest)
    return validate_manifest(manifest)


def emit_downstream_inputs(manifest, output_dir, *, allow_provisional=False):
    """Emit target checksums, lock check inputs, and GA 11/12/25/28/32 inputs from one manifest."""
    validate_manifest(manifest)
    if manifest['mode'] != 'signed' and not allow_provisional:
        raise ManifestError('unsigned_candidate: signed manifest required to emit release qualification inputs')

    output_dir = Path(output_dir)
    _ensure_no_symlink_components(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    for sub in ('checksums', 'lock', 'docs', 'qualification'):
        (output_dir / sub).mkdir(parents=True, exist_ok=True)

    repo = manifest['repository']
    version = manifest['version']
    tag = manifest['tag']
    msha = manifest['manifest_sha256']
    prerelease = manifest['prerelease']
    channel = 'rc' if prerelease else 'stable'
    base_download = f'https://github.com/{repo}/releases/download/{tag}'
    release_url = manifest['run_urls']['release_page'] or f'https://github.com/{repo}/releases/tag/{tag}'

    emitted = {}

    def record_bytes(rel_path, data):
        target_path = output_dir / rel_path
        atomic_write_bytes(target_path, data, mode=0o644)
        emitted[rel_path] = sha256_bytes(data)

    def record_json(rel_path, doc):
        record_bytes(rel_path, pretty_json_bytes(doc))

    targets_summary = {}
    for target in manifest['targets']:
        art = manifest['artifacts'][target]
        arch_hex = art['archive_sha256'].removeprefix('sha256:') if art['archive_sha256'] else 'PROVISIONAL_UNSIGNED'
        exe_hex = art['executable_sha256'].removeprefix('sha256:') if art['executable_sha256'] else 'PROVISIONAL_UNSIGNED'
        lines = [
            f'# manifest_sha256: {msha}',
            f'# version: {version} target: {target} mode: {manifest["mode"]}',
            f'{arch_hex}  {art["archive_name"]}',
            f'{exe_hex}  {target}/af',
        ]
        record_bytes(f'checksums/{target}.sha256', ('\n'.join(lines) + '\n').encode('utf-8'))
        targets_summary[target] = {
            'archive_name': art['archive_name'],
            'archive_url': f'{base_download}/{art["archive_name"]}',
            'archive_sha256': art['archive_sha256'],
            'archive_bytes': art['archive_bytes'],
            'executable_member': art['executable_member'],
            'executable_sha256': art['executable_sha256'],
            'executable_bytes': art['executable_bytes'],
            'checksum_file': f'checksums/{target}.sha256',
        }

    record_json('checksums/targets.json', {
        'schema': 'af.release-target-checksums/1',
        'manifest_sha256': msha,
        'repository': repo,
        'version': version,
        'tag': tag,
        'mode': manifest['mode'],
        'signature_status': manifest['signature']['status'],
        'checksums_sha256': manifest['signature']['checksums_sha256'],
        'signature_sha256': manifest['signature']['signature_sha256'],
        'public_key_sha256': manifest['signature']['public_key_sha256'],
        'targets': targets_summary,
    })

    expected_lock_digests = {
        target: manifest['artifacts'][target]['archive_sha256']
        for target in manifest['targets']
    }
    lock_toml_lines = [
        '[af]',
        f'version = "{version}"',
        '',
        '[af.digests]',
        *[f'{target} = "{expected_lock_digests[target]}"' for target in manifest['targets']],
    ]
    record_json('lock/pin-check-input.json', {
        'schema': 'af.release-lock-input/1',
        'manifest_sha256': msha,
        'repository': repo,
        'version': version,
        'tag': tag,
        'mode': manifest['mode'],
        'targets': manifest['targets'],
        'expected_digests': expected_lock_digests,
        'expected_af_lock_section': '\n'.join(lock_toml_lines) + '\n',
        'current_lock_sha256': manifest['lock']['sha256'],
        'current_pinned_version': manifest['lock']['pinned_version'],
        'pin_status': manifest['lock']['pin_status'],
        'release_pub_sha256': manifest['signature']['public_key_sha256'],
        'checksums_sha256': manifest['signature']['checksums_sha256'],
        'signature_sha256': manifest['signature']['signature_sha256'],
        'pin_commands': {
            'prepare_pr': f'bash scripts/pin-release.sh {version} --pr',
            'verify_check': 'python3 -I scripts/af-pin.py --check',
            'verify_next': f'python3 -I scripts/af-pin.py --check-next {version}',
        },
    })

    install_cmd = (
        f"curl --proto '=https' --tlsv1.2 -fsSL {base_download}/install.sh | "
        f"AF_INSTALL_VERSION={version} sh"
    )
    record_json('docs/ga-11-github-docs.json', {
        'schema': 'af.release-docs-input/1',
        'consumer_ga': '11',
        'manifest_sha256': msha,
        'repository': repo,
        'version': version,
        'tag': tag,
        'channel': channel,
        'prerelease': prerelease,
        'release_url': release_url,
        'installer_url': f'{base_download}/install.sh',
        'installer_sha256': manifest['installer']['sha256'],
        'install_command': install_cmd,
        'examples_sha256': manifest['components']['examples']['sha256'],
        'schemas_sha256': manifest['components']['schemas']['sha256'],
        'targets': targets_summary,
        'native_reference_cross_os_eligible': manifest['components']['native_reference_lock']['cross_os_claim_eligible'],
    })

    ga12_doc = {
        'schema': 'af.release-website-input/1',
        'consumer_ga': '12',
        'manifest_sha256': msha,
        'site_hostname': 'af.apkhmv.xyz',
        'repository': repo,
        'version': version,
        'tag': tag,
        'channel': channel,
        'prerelease': prerelease,
        'release_url': release_url,
        'installer_url': f'{base_download}/install.sh',
        'installer_sha256': manifest['installer']['sha256'],
        'install_command': install_cmd,
        'checksums_url': f'{base_download}/SHA256SUMS',
        'signature_url': f'{base_download}/SHA256SUMS.minisig',
        'checksums_sha256': manifest['signature']['checksums_sha256'],
        'signature_sha256': manifest['signature']['signature_sha256'],
        'public_key_sha256': manifest['signature']['public_key_sha256'],
        'llms_txt_eligible': (not prerelease) and manifest['mode'] == 'signed',
        'examples_sha256': manifest['components']['examples']['sha256'],
        'targets': targets_summary,
    }
    record_json('docs/ga-12-website-manifest.json', ga12_doc)
    ga12_sha = emitted['docs/ga-12-website-manifest.json']

    record_json('qualification/ga-25-local-input.json', {
        'schema': 'af.release-qualification-input/1',
        'consumer_ga': '25',
        'manifest_sha256': msha,
        'ga_revision': manifest['ga_revision'],
        'mode': manifest['mode'],
        'repository': repo,
        'source_sha': manifest['source_sha'],
        'release_commit_sha': manifest['release_commit_sha'],
        'version': version,
        'tag': tag,
        'targets': manifest['targets'],
        'artifacts': manifest['artifacts'],
        'installer': manifest['installer'],
        'install_command': install_cmd,
        'rollback_baseline_version': manifest['lock']['pinned_version'],
        'authority': manifest['authority'],
        'required_upstream_receipts': list(REQUIRED_UPSTREAM_RECEIPTS),
        'components': {
            'examples_sha256': manifest['components']['examples']['sha256'],
            'fixtures_sha256': manifest['components']['fixtures']['sha256'],
            'policy_sha256': manifest['components']['policy']['sha256'],
            'tests_sha256': manifest['components']['tests']['sha256'],
        },
        'run_urls': manifest['run_urls'],
    })

    record_json('qualification/ga-28-distributed-input.json', {
        'schema': 'af.release-qualification-input/1',
        'consumer_ga': '28',
        'manifest_sha256': msha,
        'ga_revision': manifest['ga_revision'],
        'mode': manifest['mode'],
        'repository': repo,
        'source_sha': manifest['source_sha'],
        'release_commit_sha': manifest['release_commit_sha'],
        'version': version,
        'tag': tag,
        'targets': manifest['targets'],
        'artifacts': manifest['artifacts'],
        'native_reference_lock': manifest['components']['native_reference_lock'],
        'authority': manifest['authority'],
        'required_upstream_receipts': list(REQUIRED_UPSTREAM_RECEIPTS),
        'run_urls': manifest['run_urls'],
    })

    if manifest['mode'] == 'signed':
        record_json('qualification/ga-32-replay-input.json', {
            'schema': 'af.release-replay-input/1',
            'consumer_ga': '32',
            'manifest_sha256': msha,
            'ga_revision': manifest['ga_revision'],
            'repository': repo,
            'source_sha': manifest['source_sha'],
            'release_commit_sha': manifest['release_commit_sha'],
            'version': version,
            'tag': tag,
            'prerelease': prerelease,
            'release_url': release_url,
            'anonymous_downloads': {
                'install_sh': f'{base_download}/install.sh',
                'checksums': f'{base_download}/SHA256SUMS',
                'signature': f'{base_download}/SHA256SUMS.minisig',
                'provenance': f'{base_download}/release-provenance.json',
                'archives': {t: f'{base_download}/{manifest["artifacts"][t]["archive_name"]}' for t in manifest['targets']},
            },
            'expected_digests': {
                'installer_sha256': manifest['installer']['sha256'],
                'public_key_sha256': manifest['signature']['public_key_sha256'],
                'checksums_sha256': manifest['signature']['checksums_sha256'],
                'signature_sha256': manifest['signature']['signature_sha256'],
                'provenance_sha256': manifest['signature']['provenance']['sha256'],
                'archives': {t: manifest['artifacts'][t]['archive_sha256'] for t in manifest['targets']},
                'executables': {t: manifest['artifacts'][t]['executable_sha256'] for t in manifest['targets']},
                'lock_digests': expected_lock_digests,
                'website_manifest_sha256': ga12_sha,
            },
            'native_reference_lock': manifest['components']['native_reference_lock'],
        })

    index_body = {
        'schema': 'af.release-manifest-inputs-index/1',
        'manifest_sha256': msha,
        'version': version,
        'tag': tag,
        'mode': manifest['mode'],
        'files': dict(sorted(emitted.items())),
    }
    index_body['inputs_sha256'] = sha256_bytes(canonical_json_bytes(index_body))
    atomic_write_json(output_dir / 'inputs-index.json', index_body, mode=0o644)
    return index_body


def verify_emitted_inputs(manifest, inputs_dir):
    validate_manifest(manifest)
    inputs_dir = Path(inputs_dir)
    index_path = inputs_dir / 'inputs-index.json'
    index, _ = _read_json_object(index_path, label='inputs-index.json')
    if index.get('schema') != 'af.release-manifest-inputs-index/1':
        raise ManifestError('invalid_manifest: unexpected inputs-index schema')
    if index.get('manifest_sha256') != manifest['manifest_sha256']:
        raise ManifestError(
            f'manifest_drift: inputs-index binds {index.get("manifest_sha256")}, '
            f'expected {manifest["manifest_sha256"]}'
        )
    expected_files = {
        *[f'checksums/{t}.sha256' for t in manifest['targets']],
        'checksums/targets.json',
        'lock/pin-check-input.json',
        'docs/ga-11-github-docs.json',
        'docs/ga-12-website-manifest.json',
        'qualification/ga-25-local-input.json',
        'qualification/ga-28-distributed-input.json',
    }
    if manifest['mode'] == 'signed':
        expected_files.add('qualification/ga-32-replay-input.json')
    files = index.get('files')
    if not isinstance(files, dict) or set(files) != expected_files:
        raise ManifestError('manifest_drift: emitted inputs inventory differs from manifest')
    check_copy = {k: v for k, v in index.items() if k != 'inputs_sha256'}
    if index.get('inputs_sha256') != sha256_bytes(canonical_json_bytes(check_copy)):
        raise ManifestError('manifest_drift: inputs_sha256 tampered')
    for rel_path, expected_sha in sorted(files.items()):
        actual_sha, _ = sha256_file(inputs_dir / rel_path, max_bytes=SMALL_FILE_LIMIT_BYTES, label=rel_path)
        if actual_sha != expected_sha:
            raise ManifestError(f'manifest_drift: emitted file {rel_path} differs from index')
    return index


def _initial_gates():
    return {
        gate: {
            'status': 'pending',
            'manifest_sha256': None,
            'receipt_sha256': None,
            'run_url': None,
            'updated': None,
            'invalidated_reason': None,
        }
        for gate in QUALIFICATION_GATES
    }


def _recompute_qual_status(qual):
    gates = qual['gates']
    manifest_sha = qual['manifest_sha256']
    if all(g['status'] == 'complete' and g['manifest_sha256'] == manifest_sha for g in gates.values()):
        return 'qualified'
    if any(g['status'] == 'failed' for g in gates.values()):
        return 'failed'
    steps = qual['steps']
    if (steps.get('manifest_freeze', {}).get('status') == 'complete'
            and steps.get('emit_inputs', {}).get('status') == 'complete'):
        return 'ready_for_qualification'
    return 'in_progress'


def _verify_controller_reservation(state_dir, manifest):
    run_path = Path(state_dir) / 'run.json'
    if not os.path.lexists(run_path):
        return None
    dev_release = _load_script_module('release_manifest_dev_release', SCRIPTS_DIR / 'dev-release.py')
    try:
        run_state = dev_release.load(run_path)
    except Exception as error:
        raise ManifestError(f'foreign_state: invalid controller run.json: {error}') from error
    plan = run_state['plan']
    if plan['repo'] != manifest['repository']:
        raise ManifestError(
            f'reservation_conflict: controller reservation repo {plan["repo"]} != {manifest["repository"]}'
        )
    if plan['version'] != manifest['version']:
        raise ManifestError(
            f'version_conflict: controller reservation holds version {plan["version"]}; '
            f'cannot bind {manifest["version"]}'
        )
    if plan['source'] != manifest['source_sha']:
        raise ManifestError(
            f'reservation_conflict: controller reservation source {plan["source"]} != {manifest["source_sha"]}'
        )
    expected_commit = run_state.get('merged') or run_state.get('candidate')
    if expected_commit is not None and manifest['release_commit_sha'] != expected_commit:
        raise ManifestError(
            f'reservation_conflict: release_commit_sha {manifest["release_commit_sha"]} '
            f'differs from controller commit {expected_commit}'
        )
    if (manifest['controller_run_identity'] is not None
            and manifest['controller_run_identity'] != run_state['identity']):
        raise ManifestError('reservation_conflict: controller_run_identity differs from run.json')
    return run_state


def reconcile_qualification_state(
    state_dir,
    manifest,
    *,
    emit_inputs_dir=None,
    repo_root=None,
    resume_only=False,
    allow_provisional=False,
    hold_lease=True,
    simulate_interrupt_after=None,
):
    """Idempotently freeze/resume one manifest under the repository lease.

    - Duplicate identical manifest -> reuses existing manifest, completed steps,
      and valid 25/28/32 receipts with zero additional charge_count.
    - Interrupted run -> resumes only incomplete safe steps for the same manifest.
    - Different version while active reservation exists -> fails closed.
    - Changed input producing a new manifest_sha256 -> archives old manifest and
      invalidates prior 25/28/32 gate results (or fails closed in resume_only mode).
    """
    validate_manifest(manifest)

    def _run(locked_dir):
        _verify_controller_reservation(locked_dir, manifest)
        mdir = locked_dir / 'manifest'
        mdir.mkdir(parents=True, exist_ok=True, mode=0o700)
        if mdir.is_symlink():
            raise ManifestError('foreign_state: manifest state directory symlink refused')
        manifest_path = mdir / 'manifest.json'
        qual_path = mdir / 'qualification.json'
        history_dir = mdir / 'history'
        inputs_target = Path(emit_inputs_dir) if emit_inputs_dir is not None else (mdir / 'inputs')

        now = int(time.time())
        existing_qual = None
        existing_manifest = None
        if os.path.lexists(qual_path):
            existing_qual, _ = _read_json_object(qual_path, max_bytes=STATE_LIMIT_BYTES, label='qualification.json')
            validate_qualification(existing_qual)
        if os.path.lexists(manifest_path):
            existing_manifest, _ = _read_json_object(manifest_path, max_bytes=STATE_LIMIT_BYTES, label='manifest.json')
            validate_manifest(existing_manifest)

        if (existing_qual is None) != (existing_manifest is None):
            raise ManifestError('foreign_state: incomplete manifest/qualification state pair')

        if resume_only and existing_qual is None:
            raise ManifestError('missing_run: no manifest reservation to resume')

        if existing_qual is not None:
            if existing_qual['manifest_sha256'] != existing_manifest['manifest_sha256']:
                raise ManifestError('foreign_state: manifest.json and qualification.json disagree')
            if existing_qual['repository'] != manifest['repository']:
                raise ManifestError('reservation_conflict: state directory belongs to another repository')
            if existing_qual['version'] != manifest['version']:
                raise ManifestError(
                    f'version_conflict: active reservation holds version {existing_qual["version"]}; '
                    f'never allocate version {manifest["version"]} concurrently'
                )

            if existing_qual['manifest_sha256'] == manifest['manifest_sha256']:
                # Identical inputs -> idempotent reuse and safe resume of any incomplete step.
                qual = existing_qual
                qual['invocation_count'] += 1
                qual['reuse_count'] += 1
                qual['updated'] = now

                emit_step = qual['steps'].get('emit_inputs', {})
                inputs_valid = False
                if (emit_step.get('status') == 'complete'
                        and emit_step.get('manifest_sha256') == manifest['manifest_sha256']
                        and os.path.lexists(inputs_target / 'inputs-index.json')):
                    try:
                        verified_index = verify_emitted_inputs(manifest, inputs_target)
                        inputs_valid = (verified_index['inputs_sha256'] == emit_step.get('inputs_sha256'))
                    except ManifestError:
                        inputs_valid = False

                resumed_steps = []
                if not inputs_valid:
                    index = emit_downstream_inputs(manifest, inputs_target, allow_provisional=allow_provisional)
                    qual['steps']['emit_inputs'] = {
                        'status': 'complete',
                        'manifest_sha256': manifest['manifest_sha256'],
                        'inputs_sha256': index['inputs_sha256'],
                        'output_dir': str(inputs_target),
                        'at': now,
                    }
                    resumed_steps.append('emit_inputs')

                qual['status'] = _recompute_qual_status(qual)
                atomic_write_json(qual_path, qual)
                return {
                    'reused': True,
                    'resumed_steps': resumed_steps,
                    'superseded_manifest_sha256': None,
                    'invalidated_gates': [],
                    'manifest_path': str(manifest_path),
                    'qualification_path': str(qual_path),
                    'inputs_dir': str(inputs_target),
                    'manifest': existing_manifest,
                    'qualification': qual,
                }

            # Same version, different manifest_sha256 -> drift on resume or superseding invalidation.
            old_sha = existing_qual['manifest_sha256']
            if resume_only:
                raise ManifestError(
                    f'manifest_drift: inputs changed from reserved {old_sha} to {manifest["manifest_sha256"]}; '
                    'refuse silent mutation during resume'
                )

            history_dir.mkdir(parents=True, exist_ok=True, mode=0o700)
            old_hex = old_sha.removeprefix('sha256:')
            archive_path = history_dir / f'{existing_manifest["version"]}-{old_hex}.json'
            if not os.path.lexists(archive_path):
                atomic_write_json(archive_path, existing_manifest)

            invalidated = []
            gates = existing_qual['gates']
            for gate_id in QUALIFICATION_GATES:
                row = gates[gate_id]
                if row['status'] in ('complete', 'failed') or row['manifest_sha256'] is not None:
                    invalidated.append(gate_id)
                gates[gate_id] = {
                    'status': 'invalidated',
                    'manifest_sha256': row['manifest_sha256'],
                    'receipt_sha256': row['receipt_sha256'],
                    'run_url': row['run_url'],
                    'updated': now,
                    'invalidated_reason': f'manifest_changed: {old_sha} -> {manifest["manifest_sha256"]}',
                }

            qual = existing_qual
            qual['manifest_sha256'] = manifest['manifest_sha256']
            qual['controller_run_identity'] = manifest['controller_run_identity']
            qual['invocation_count'] += 1
            qual['charge_count'] += 1
            qual['updated'] = now
            qual['history'].append({
                'manifest_sha256': old_sha,
                'superseded_by': manifest['manifest_sha256'],
                'invalidated_gates': invalidated,
                'reason': 'manifest_changed',
                'at': now,
            })
            qual['steps'] = {
                'manifest_freeze': {
                    'status': 'complete',
                    'manifest_sha256': manifest['manifest_sha256'],
                    'at': now,
                },
                'emit_inputs': {
                    'status': 'pending',
                    'manifest_sha256': None,
                    'inputs_sha256': None,
                    'output_dir': str(inputs_target),
                    'at': None,
                },
            }
            qual['status'] = 'invalidated'
            atomic_write_json(manifest_path, manifest)
            atomic_write_json(qual_path, qual)
            if simulate_interrupt_after == 'manifest_freeze':
                raise KeyboardInterrupt('simulated interruption after manifest_freeze')

            index = emit_downstream_inputs(manifest, inputs_target, allow_provisional=allow_provisional)
            qual['steps']['emit_inputs'] = {
                'status': 'complete',
                'manifest_sha256': manifest['manifest_sha256'],
                'inputs_sha256': index['inputs_sha256'],
                'output_dir': str(inputs_target),
                'at': now,
            }
            qual['status'] = _recompute_qual_status(qual)
            atomic_write_json(qual_path, qual)
            return {
                'reused': False,
                'resumed_steps': [],
                'superseded_manifest_sha256': old_sha,
                'invalidated_gates': invalidated,
                'manifest_path': str(manifest_path),
                'qualification_path': str(qual_path),
                'inputs_dir': str(inputs_target),
                'manifest': manifest,
                'qualification': qual,
            }

        # Brand-new reservation for this version.
        qual = {
            'schema': QUALIFICATION_SCHEMA,
            'ga_revision': GA_REVISION,
            'repository': manifest['repository'],
            'version': manifest['version'],
            'tag': manifest['tag'],
            'controller_run_identity': manifest['controller_run_identity'],
            'manifest_sha256': manifest['manifest_sha256'],
            'invocation_count': 1,
            'reuse_count': 0,
            'charge_count': 1,
            'status': 'in_progress',
            'created': now,
            'updated': now,
            'steps': {
                'manifest_freeze': {
                    'status': 'complete',
                    'manifest_sha256': manifest['manifest_sha256'],
                    'at': now,
                },
                'emit_inputs': {
                    'status': 'pending',
                    'manifest_sha256': None,
                    'inputs_sha256': None,
                    'output_dir': str(inputs_target),
                    'at': None,
                },
            },
            'gates': _initial_gates(),
            'history': [],
        }
        atomic_write_json(manifest_path, manifest)
        atomic_write_json(qual_path, qual)
        if simulate_interrupt_after == 'manifest_freeze':
            raise KeyboardInterrupt('simulated interruption after manifest_freeze')

        index = emit_downstream_inputs(manifest, inputs_target, allow_provisional=allow_provisional)
        qual['steps']['emit_inputs'] = {
            'status': 'complete',
            'manifest_sha256': manifest['manifest_sha256'],
            'inputs_sha256': index['inputs_sha256'],
            'output_dir': str(inputs_target),
            'at': now,
        }
        qual['status'] = _recompute_qual_status(qual)
        atomic_write_json(qual_path, qual)
        return {
            'reused': False,
            'resumed_steps': [],
            'superseded_manifest_sha256': None,
            'invalidated_gates': [],
            'manifest_path': str(manifest_path),
            'qualification_path': str(qual_path),
            'inputs_dir': str(inputs_target),
            'manifest': manifest,
            'qualification': qual,
        }

    if hold_lease:
        with state_lease(state_dir, repo_root=repo_root) as locked:
            return _run(locked)
    return _run(Path(state_dir))


def record_gate_result(state_dir, *, gate_id, receipt_path, repo_root=None, hold_lease=True):
    """Record a verified GA 25, 28, or 32 receipt against the active manifest digest."""
    normalized_gate = _normalize_ga_id(gate_id)
    if normalized_gate not in QUALIFICATION_GATES:
        raise ManifestError(
            f'invalid_gate: gate {normalized_gate!r} is not one of {", ".join(QUALIFICATION_GATES)}'
        )

    def _run(locked_dir):
        mdir = locked_dir / 'manifest'
        manifest_path = mdir / 'manifest.json'
        qual_path = mdir / 'qualification.json'
        if not os.path.lexists(manifest_path) or not os.path.lexists(qual_path):
            raise ManifestError('missing_run: freeze release manifest before recording gate results')
        manifest, _ = _read_json_object(manifest_path, max_bytes=STATE_LIMIT_BYTES, label='manifest.json')
        qual, _ = _read_json_object(qual_path, max_bytes=STATE_LIMIT_BYTES, label='qualification.json')
        validate_manifest(manifest)
        validate_qualification(qual)
        if manifest['manifest_sha256'] != qual['manifest_sha256']:
            raise ManifestError('foreign_state: manifest.json and qualification.json disagree')

        receipt, raw = _read_json_object(receipt_path, label=f'GA {normalized_gate} receipt')
        receipt_sha = sha256_bytes(raw)
        rec_id = _normalize_ga_id(receipt.get('id'))
        if rec_id != normalized_gate:
            raise ManifestError(f'invalid_receipt: receipt id {rec_id!r} differs from gate {normalized_gate!r}')
        if receipt.get('revision') != GA_REVISION:
            raise ManifestError(f'stale_qualification_receipt: receipt revision differs from {GA_REVISION}')
        if receipt.get('manifest_sha256') != manifest['manifest_sha256']:
            raise ManifestError(
                f'stale_qualification_receipt: GA {normalized_gate} receipt binds '
                f'{receipt.get("manifest_sha256")!r}, expected active {manifest["manifest_sha256"]!r}'
            )
        rec_source = receipt.get('source_sha')
        if rec_source is not None and rec_source not in (manifest['source_sha'], manifest['release_commit_sha']):
            raise ManifestError(
                f'stale_qualification_receipt: GA {normalized_gate} receipt source_sha {rec_source!r} differs from manifest'
            )
        if normalized_gate == '32' and manifest['mode'] != 'signed':
            raise ManifestError('unsigned_candidate: GA 32 final replay requires a signed manifest')
        _validate_receipt_state(
            receipt.get('state'), ga_id=normalized_gate, error_code='unaccepted_qualification_receipt'
        )
        checks = receipt.get('checks')
        _validate_receipt_checks(
            checks, ga_id=normalized_gate, error_code='unaccepted_qualification_receipt'
        )
        verifier = receipt.get('verifier')
        if not isinstance(verifier, str) or not verifier.strip():
            raise ManifestError(
                f'unaccepted_qualification_receipt: GA {normalized_gate} missing verifier identity'
            )
        _reject_poisoned_string(verifier, f'GA {normalized_gate} verifier')
        if receipt.get('blocker'):
            raise ManifestError(
                f'unaccepted_qualification_receipt: GA {normalized_gate} has unresolved blocker: {receipt["blocker"]}'
            )

        existing = qual['gates'][normalized_gate]
        if (existing['status'] == 'complete'
                and existing['manifest_sha256'] == manifest['manifest_sha256']
                and existing['receipt_sha256'] == receipt_sha):
            return {'reused': True, 'gate': normalized_gate, 'qualification': qual}

        now = int(time.time())
        run_url = receipt.get('run_url')
        if run_url is not None:
            run_url = _validate_safe_url(run_url, f'GA {normalized_gate} run_url')
        qual['gates'][normalized_gate] = {
            'status': 'complete',
            'manifest_sha256': manifest['manifest_sha256'],
            'receipt_sha256': receipt_sha,
            'run_url': run_url,
            'updated': now,
            'invalidated_reason': None,
        }
        qual['updated'] = now
        qual['status'] = _recompute_qual_status(qual)
        atomic_write_json(qual_path, qual)
        return {'reused': False, 'gate': normalized_gate, 'qualification': qual}

    if hold_lease:
        with state_lease(state_dir, repo_root=repo_root) as locked:
            return _run(locked)
    return _run(Path(state_dir))


def verify_manifest_on_disk(
    manifest_path,
    *,
    repo_root=None,
    assets_dir=None,
    dist_dir=None,
    inputs_dir=None,
    release_pub=None,
    require_signed=False,
    require_cut_gate=False,
    verify_pin_script=True,
    verify_release_contract=True,
    now_utc=None,
):
    manifest, _ = _read_json_object(manifest_path, max_bytes=STATE_LIMIT_BYTES, label='manifest.json')
    validate_manifest(manifest)
    if require_signed and manifest['mode'] != 'signed':
        raise ManifestError('unsigned_candidate: signed manifest required')
    if require_cut_gate:
        if manifest['mode'] != 'signed':
            raise ManifestError('unsigned_candidate: cut gate requires signed manifest')
        if manifest['upstream_receipts']['status'] != 'complete':
            raise ManifestError('missing_upstream_receipt: cut gate requires complete upstream receipts')
        if manifest['authority']['status'] != 'granted' or manifest['authority']['signing_authorized'] is not True:
            raise ManifestError('missing_grant: cut gate requires explicit spend and signing authority')
    if now_utc is not None and manifest['authority']['status'] == 'granted':
        expires = _parse_utc(manifest['authority']['expires_utc'], label='authority.expires_utc')
        now = _parse_utc(now_utc, label='now_utc')
        if expires <= now:
            raise ManifestError(
                f'expired_grant: manifest grant {manifest["authority"]["grant_id"]} expired at '
                f'{manifest["authority"]["expires_utc"]}'
            )

    if assets_dir is not None or dist_dir is not None:
        pub_path = (
            Path(release_pub) if release_pub is not None
            else (Path(repo_root) / 'crates/af/keys/release.pub' if repo_root is not None else None)
        )
        if pub_path is None:
            raise ManifestError(
                'missing_input: --assets-dir/--dist-dir verification requires --repo-root or --release-pub'
            )
        pub_sha, _ = sha256_file(pub_path, max_bytes=CHECKSUM_LIMIT_BYTES, label='release.pub')
        if pub_sha != manifest['signature']['public_key_sha256']:
            raise ManifestError('invalid_signature: release.pub digest differs from manifest')
        if manifest['mode'] == 'signed':
            if assets_dir is None:
                raise ManifestError(
                    'missing_signature: signed bundle verification requires --assets-dir with SHA256SUMS.minisig'
                )
            artifacts, signature = verify_signed_bundle(
                assets_dir,
                dist_dir if dist_dir is not None else assets_dir,
                repo=manifest['repository'],
                version=manifest['version'],
                release_commit_sha=manifest['release_commit_sha'],
                targets=manifest['targets'],
                release_pub_path=pub_path,
                expected_executables={t: manifest['artifacts'][t]['executable_sha256'] for t in manifest['targets']},
            )
            if artifacts != manifest['artifacts']:
                raise ManifestError('archive_hash_mismatch: on-disk artifacts differ from manifest')
            if signature != manifest['signature']:
                raise ManifestError('invalid_signature: on-disk signature/provenance differs from manifest')
            if repo_root is None:
                published_installer = Path(assets_dir) / 'install.sh'
                if os.path.lexists(published_installer):
                    pub_inst_sha, _ = sha256_file(
                        published_installer, max_bytes=STATE_LIMIT_BYTES, label='assets/install.sh'
                    )
                    if pub_inst_sha != manifest['installer']['sha256']:
                        raise ManifestError(
                            'installer_key_mismatch: published install.sh differs from manifest'
                        )
        elif dist_dir is not None:
            artifacts, _ = verify_provisional_bundle(
                dist_dir,
                version=manifest['version'],
                targets=manifest['targets'],
                release_pub_path=pub_path,
                reason=manifest['signature']['provisional_reason'],
                expected_executables={
                    t: manifest['artifacts'][t]['executable_sha256']
                    for t in manifest['targets']
                    if manifest['artifacts'][t]['executable_sha256'] is not None
                },
            )
            if artifacts != manifest['artifacts']:
                raise ManifestError('archive_hash_mismatch: on-disk provisional artifacts differ from manifest')

    if repo_root is not None:
        release_pub_path = Path(release_pub) if release_pub is not None else (Path(repo_root) / 'crates/af/keys/release.pub')
        matrix_targets = sorted(row['target'] for row in release_policy.build_matrix(repo_root)['include'])
        if matrix_targets != manifest['targets']:
            raise ManifestError(
                f'archive_inventory_mismatch: repo targets {matrix_targets} differ from manifest {manifest["targets"]}'
            )
        published_installer = Path(assets_dir) / 'install.sh' if assets_dir is not None else None
        installer = verify_installer(repo_root, release_pub_path, published_installer=published_installer)
        if installer != manifest['installer']:
            raise ManifestError('installer_key_mismatch: on-disk install.sh differs from manifest')
        lock = verify_lock_and_pin(
            repo_root,
            version=manifest['version'],
            targets=manifest['targets'],
            artifacts=manifest['artifacts'],
            pin_mode=manifest['lock']['pin_mode'],
            verify_pin_script=verify_pin_script,
        )
        if lock['sha256'] != manifest['lock']['sha256'] or lock['digests'] != manifest['lock']['digests']:
            raise ManifestError('invalid_pin: on-disk .af/af.lock differs from manifest')
        on_disk_components = collect_components(
            repo_root,
            version=manifest['version'],
            source_sha=manifest['source_sha'],
            release_commit_sha=manifest['release_commit_sha'],
            verify_release_contract=verify_release_contract,
            native_reference_report=None,
        )
        for comp_key in ('schemas', 'examples', 'policy', 'fixtures', 'tests', 'release_contract'):
            if on_disk_components[comp_key] != manifest['components'][comp_key]:
                raise ManifestError(
                    f'component_drift: on-disk components.{comp_key} differs from manifest'
                )

    verified_inputs = None
    if inputs_dir is not None:
        verified_inputs = verify_emitted_inputs(manifest, inputs_dir)

    return {'valid': True, 'manifest_sha256': manifest['manifest_sha256'], 'inputs_index': verified_inputs}


def build_from_controller_state(
    state_dir,
    run_state,
    *,
    provisional=False,
    pin_mode='prospective',
    receipts_dir=None,
    baseline_source_sha=None,
    grant_path=None,
    require_cut_gate=False,
    now_utc=None,
    native_reference_report=None,
    emit_inputs_dir=None,
    resume_only=False,
    output_path=None,
    verify_pin_script=True,
    verify_release_contract=True,
    hold_lease=False,
):
    """Build and reconcile a release manifest from a scripts/dev-release.py run.json."""
    state_dir = Path(state_dir)
    plan = run_state['plan']
    candidate_tree = state_dir / 'candidate'
    if not candidate_tree.is_dir() or candidate_tree.is_symlink():
        raise ManifestError('missing_candidate: controller has not prepared a candidate worktree yet')

    published = run_state.get('published') is True and run_state.get('status') == 'ready'
    if not published and not provisional:
        raise ManifestError(
            'unsigned_candidate: release publication is not ready; pass --provisional for unsigned source rehearsal'
        )
    assets_dir = state_dir / 'assets' if published and not provisional else None
    release_commit = run_state.get('merged') or run_state.get('candidate')
    if not release_commit:
        raise ManifestError('missing_candidate: controller state has no sealed candidate commit')

    promote_from = None
    if '-rc.' not in plan['version']:
        # Stable promotions record the prior RC version in CHANGELOG/lock; detect from source Cargo.toml.
        try:
            parent_toml = subprocess.check_output(
                ['git', '--git-dir', str(state_dir / 'repository.git'), 'show', plan['source'] + ':Cargo.toml'],
                text=True, timeout=30,
            )
            match = re.search(r'^version = "([^"]+)"', parent_toml, re.M)
            if match and '-rc.' in match.group(1):
                promote_from = match.group(1)
        except subprocess.SubprocessError:
            promote_from = None

    run_urls = {
        'release_workflow': None,
        'pull_request': run_state['receipts'].get('pr', {}).get('url'),
        'release_page': run_state['receipts'].get('publication', {}).get('url'),
        'qualification_workflow': None,
    }
    manifest = build_manifest(
        repo_root=candidate_tree,
        repository=plan['repo'],
        version=plan['version'],
        source_sha=plan['source'],
        release_commit_sha=release_commit,
        assets_dir=assets_dir,
        dist_dir=assets_dir,
        provisional=provisional,
        provisional_reason='controller source rehearsal prior to signed publication' if provisional else None,
        profile=plan['profile'],
        controller_run_identity=run_state['identity'],
        pin_mode=pin_mode,
        promote_from=promote_from,
        verify_pin_script=verify_pin_script,
        verify_release_contract=verify_release_contract,
        receipts_dir=receipts_dir,
        baseline_source_sha=baseline_source_sha,
        grant_path=grant_path,
        require_cut_gate=require_cut_gate,
        now_utc=now_utc,
        native_reference_report=native_reference_report,
        run_urls=run_urls,
    )
    result = reconcile_qualification_state(
        state_dir,
        manifest,
        emit_inputs_dir=emit_inputs_dir,
        repo_root=candidate_tree,
        resume_only=resume_only,
        allow_provisional=provisional,
        hold_lease=hold_lease,
    )
    if output_path is not None:
        atomic_write_json(Path(output_path), result['manifest'], mode=0o644)
    return result


def status_summary(state_dir):
    state_dir = Path(state_dir)
    mdir = state_dir / 'manifest'
    manifest_path = mdir / 'manifest.json'
    qual_path = mdir / 'qualification.json'
    if not os.path.lexists(manifest_path) and not os.path.lexists(qual_path):
        return {'status': 'missing_manifest', 'next': 'build or freeze a release manifest first'}
    manifest, _ = _read_json_object(manifest_path, max_bytes=STATE_LIMIT_BYTES, label='manifest.json')
    qual, _ = _read_json_object(qual_path, max_bytes=STATE_LIMIT_BYTES, label='qualification.json')
    validate_manifest(manifest)
    validate_qualification(qual)
    if manifest['manifest_sha256'] != qual['manifest_sha256']:
        raise ManifestError('foreign_state: manifest.json and qualification.json disagree')
    return {'status': qual['status'], 'manifest': manifest, 'qualification': qual}


def render_markdown(payload):
    if 'manifest' not in payload:
        return f"Release manifest: **{payload.get('status')}**; {payload.get('next', '')}"
    manifest = payload['manifest']
    qual = payload.get('qualification')
    lines = [
        f"## Release manifest `{manifest['tag']}` (`{manifest['mode']}`)",
        '',
        f"- **Manifest SHA-256:** `{manifest['manifest_sha256']}`",
        f"- **Repository:** `{manifest['repository']}`",
        f"- **Source SHA:** `{manifest['source_sha']}`",
        f"- **Release commit SHA:** `{manifest['release_commit_sha']}`",
        f"- **Targets:** {', '.join(f'`{t}`' for t in manifest['targets'])}",
        f"- **Signature:** `{manifest['signature']['status']}`",
        f"- **Pin:** `{manifest['lock']['pinned_version']}` (`{manifest['lock']['pin_status']}`)",
        f"- **Native reference lock:** `{manifest['components']['native_reference_lock']['status']}` "
        f"(cross_os_claim_eligible=`{manifest['components']['native_reference_lock']['cross_os_claim_eligible']}`)",
        f"- **Upstream receipts:** `{manifest['upstream_receipts']['status']}` "
        f"({', '.join(manifest['upstream_receipts']['required_ids'])})",
        f"- **Authority:** `{manifest['authority']['status']}`",
    ]
    if qual:
        lines += [
            '',
            f"Qualification status: **{qual['status']}** "
            f"(invocations={qual['invocation_count']}, reuses={qual['reuse_count']}, charges={qual['charge_count']})",
            '',
            '| Gate | Status | Bound Manifest |',
            '| --- | --- | --- |',
        ]
        for gate_id in QUALIFICATION_GATES:
            row = qual['gates'][gate_id]
            lines.append(f"| GA {gate_id} | {row['status']} | `{row['manifest_sha256']}` |")
    return '\n'.join(lines)


def _build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)

    def add_common_build_args(p):
        p.add_argument('--repo-root', type=Path, default=ROOT)
        p.add_argument('--repo', required=True, help='GitHub OWNER/REPO')
        p.add_argument('--version', required=True, help='X.Y.Z or X.Y.Z-rc.N')
        p.add_argument('--source-sha', required=True, help='40-hex approved source SHA')
        p.add_argument('--release-commit-sha', help='40-hex tagged/merged commit SHA (defaults to --source-sha)')
        p.add_argument('--assets-dir', type=Path, help='Directory holding SHA256SUMS and SHA256SUMS.minisig')
        p.add_argument('--dist-dir', type=Path, help='Directory holding af-vVERSION-TARGET.tar.gz and release-provenance.json')
        p.add_argument('--provisional', action='store_true', help='Build provisional unsigned rehearsal manifest')
        p.add_argument('--provisional-reason', help='Reason for provisional unsigned manifest')
        p.add_argument('--profile', choices=('fast', 'full', 'custom'), default='fast')
        p.add_argument('--controller-run-identity', help='Optional 64-hex dev-release.py plan identity')
        p.add_argument('--pin-mode', choices=('prospective', 'exact'), default='prospective')
        p.add_argument('--promote-from', help='Prior RC version when promoting to stable')
        p.add_argument('--skip-pin-script', action='store_true', help='Skip invoking scripts/af-pin.py (unit fixtures only)')
        p.add_argument('--skip-release-contract', action='store_true', help='Skip release-contract.py --verify-bound')
        p.add_argument('--receipts-dir', type=Path, help='Directory containing GA 01/06/11/18/20/21 receipts')
        p.add_argument('--baseline-source-sha', help='Optional baseline source SHA for GA 01 receipt')
        p.add_argument('--grant', type=Path, help='Explicit spend & signing authority grant JSON')
        p.add_argument('--require-cut-gate', action='store_true', help='Require signed bundle, all 6 upstream receipts, and grant')
        p.add_argument('--now-utc', help='Explicit UTC clock YYYY-MM-DDTHH:MM:SSZ for grant expiry check')
        p.add_argument('--test-plan-json', help='Inline resolved af.test-plan/3 JSON')
        p.add_argument('--test-plan-file', type=Path, help='Path to resolved af.test-plan/3 JSON')
        p.add_argument('--native-reference-report', type=Path, help='Verified afl/ext-test-report@1 proving refreshed lock')
        p.add_argument('--run-url', help='Release workflow run URL')
        p.add_argument('--pr-url', help='Release pull request URL')
        p.add_argument('--release-url', help='Published GitHub release URL')
        p.add_argument('--qualification-url', help='Qualification workflow URL')
        p.add_argument('--state', '--state-dir', dest='state', type=Path,
                       help='Owned private 0700 state directory outside source checkout')
        p.add_argument('--emit-inputs-dir', type=Path, help='Output directory for GA 11/12/25/28/32 inputs')
        p.add_argument('--output', type=Path, help='Write immutable manifest JSON to this path')
        p.add_argument('--format', choices=('json', 'markdown'), default='json')

    p_build = sub.add_parser('build', help='Build, verify, and optionally freeze one immutable release manifest')
    add_common_build_args(p_build)

    p_resume = sub.add_parser('resume', help='Resume an existing manifest reservation fail-closed against drift')
    add_common_build_args(p_resume)

    p_verify = sub.add_parser('verify', help='Verify an existing manifest and optional artifacts/inputs on disk')
    p_verify.add_argument('--manifest', type=Path, required=True)
    p_verify.add_argument('--repo-root', type=Path)
    p_verify.add_argument('--assets-dir', type=Path)
    p_verify.add_argument('--dist-dir', type=Path)
    p_verify.add_argument('--inputs-dir', type=Path)
    p_verify.add_argument('--release-pub', type=Path)
    p_verify.add_argument('--now-utc', help='Optional UTC clock YYYY-MM-DDTHH:MM:SSZ to check grant expiry')
    p_verify.add_argument('--require-signed', action='store_true')
    p_verify.add_argument('--require-cut-gate', action='store_true')
    p_verify.add_argument('--skip-pin-script', action='store_true')
    p_verify.add_argument('--skip-release-contract', action='store_true')

    p_emit = sub.add_parser('emit-inputs', help='Emit GA 11/12/25/28/32 inputs from a verified manifest')
    p_emit.add_argument('--manifest', type=Path, required=True)
    p_emit.add_argument('--output-dir', type=Path, required=True)
    p_emit.add_argument('--allow-provisional', action='store_true')

    p_gate = sub.add_parser('record-gate', help='Record a verified GA 25/28/32 qualification receipt')
    p_gate.add_argument('--state', '--state-dir', dest='state', type=Path, required=True)
    p_gate.add_argument('--gate', required=True)
    p_gate.add_argument('--receipt', type=Path, required=True)
    p_gate.add_argument('--repo-root', type=Path, default=ROOT)

    p_status = sub.add_parser('status', help='Read-only status inspection of a manifest state directory')
    p_status.add_argument('--state', '--state-dir', dest='state', type=Path, required=True)
    p_status.add_argument('--format', choices=('json', 'markdown'), default='json')

    p_schema = sub.add_parser('schema', help='Print programmatic JSON Schema')
    p_schema.add_argument('kind', choices=('manifest', 'qualification'), default='manifest', nargs='?')

    return parser


def main(argv=None):
    parser = _build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == 'schema':
            doc = manifest_schema() if args.kind == 'manifest' else qualification_schema()
            print(pretty_json_bytes(doc).decode('utf-8'), end='')
            return 0
        if args.command == 'status':
            payload = status_summary(args.state)
            print(pretty_json_bytes(payload).decode('utf-8') if args.format == 'json' else render_markdown(payload), end='' if args.format == 'json' else '\n')
            return 0
        if args.command == 'verify':
            result = verify_manifest_on_disk(
                args.manifest,
                repo_root=args.repo_root,
                assets_dir=args.assets_dir,
                dist_dir=args.dist_dir,
                inputs_dir=args.inputs_dir,
                release_pub=args.release_pub,
                require_signed=args.require_signed,
                require_cut_gate=args.require_cut_gate,
                verify_pin_script=not args.skip_pin_script,
                verify_release_contract=not args.skip_release_contract,
                now_utc=args.now_utc,
            )
            print(pretty_json_bytes(result).decode('utf-8'), end='')
            return 0
        if args.command == 'emit-inputs':
            manifest, _ = _read_json_object(args.manifest, max_bytes=STATE_LIMIT_BYTES, label='manifest.json')
            index = emit_downstream_inputs(manifest, args.output_dir, allow_provisional=args.allow_provisional)
            print(pretty_json_bytes(index).decode('utf-8'), end='')
            return 0
        if args.command == 'record-gate':
            result = record_gate_result(
                args.state, gate_id=args.gate, receipt_path=args.receipt, repo_root=args.repo_root
            )
            print(pretty_json_bytes(result).decode('utf-8'), end='')
            return 0
        if args.command in ('build', 'resume'):
            if args.command == 'resume' and args.state is None:
                raise ManifestError('missing_run: resume requires --state')
            run_urls = {
                'release_workflow': args.run_url,
                'pull_request': args.pr_url,
                'release_page': args.release_url,
                'qualification_workflow': args.qualification_url,
            }
            manifest = build_manifest(
                repo_root=args.repo_root,
                repository=args.repo,
                version=args.version,
                source_sha=args.source_sha,
                release_commit_sha=args.release_commit_sha,
                assets_dir=args.assets_dir,
                dist_dir=args.dist_dir,
                provisional=args.provisional,
                provisional_reason=args.provisional_reason,
                profile=args.profile,
                controller_run_identity=args.controller_run_identity,
                pin_mode=args.pin_mode,
                promote_from=args.promote_from,
                verify_pin_script=not args.skip_pin_script,
                verify_release_contract=not args.skip_release_contract,
                receipts_dir=args.receipts_dir,
                baseline_source_sha=args.baseline_source_sha,
                grant_path=args.grant,
                require_cut_gate=args.require_cut_gate,
                now_utc=args.now_utc,
                test_plan_json=args.test_plan_json,
                test_plan_file=args.test_plan_file,
                native_reference_report=args.native_reference_report,
                run_urls=run_urls,
            )
            if args.state is not None:
                payload = reconcile_qualification_state(
                    args.state,
                    manifest,
                    emit_inputs_dir=args.emit_inputs_dir,
                    repo_root=args.repo_root,
                    resume_only=(args.command == 'resume'),
                    allow_provisional=args.provisional,
                )
            else:
                inputs_index = None
                if args.emit_inputs_dir is not None:
                    inputs_index = emit_downstream_inputs(
                        manifest, args.emit_inputs_dir, allow_provisional=args.provisional
                    )
                payload = {'manifest': manifest, 'inputs_index': inputs_index}
            if args.output is not None:
                atomic_write_json(args.output, payload['manifest'], mode=0o644)
            print(
                pretty_json_bytes(payload).decode('utf-8') if args.format == 'json' else render_markdown(payload),
                end='' if args.format == 'json' else '\n',
            )
            return 0
        raise ManifestError(f'invalid_command: {args.command}')
    except (ManifestError, OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print('release-manifest: ' + str(error), file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
