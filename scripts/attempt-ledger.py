#!/usr/bin/env python3
"""Independent attempt ledger, first-class producer provenance & check reconciliation (B4).

Stdlib-only. Enforces:
- af.test-class-receipt/4 validation (fail-closed on v3 and earlier per ADR-0145)
- First-class producer artifact lookup across attempts for
  validation-plan-<run_id>-<attempt> and validation-archive-<platform>-<run_id>-<attempt>
- Authoritative attempt-scoped Jobs API verification (A_latest(C) invalidates < A_latest(C))
- Unified monotonic candidate_generation fencing across CI + PR report and orphan check recovery
"""
import argparse
import datetime as dt
import hashlib
import hmac
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import unicodedata
import urllib.parse
import zipfile

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parent.parent

CLASSES = ('functional', 'e2e', 'uix', 'perf')
RECEIPT_KINDS = (
    'functional',
    'e2e',
    'uix',
    'perf',
    'base',
    'base-lint-policy',
    'base-smoke',
    'container-probes',
    'telemetry-build-smoke',
    'telemetry-runtime-smoke',
    'afl-native-reference',
)
PRODUCER_KINDS = ('plan', 'archive')

RECEIPT_SCHEMA = 'af.test-class-receipt/4'
LEDGER_VERDICT_SCHEMA = 'af.attempt-ledger-verdict/1'
PRODUCER_PROVENANCE_SCHEMA = 'af.producer-provenance/1'
CANDIDATE_GENERATION_SCHEMA = 'af.candidate-generation/1'
RECONCILE_RESULT_SCHEMA = 'af.check-reconcile-result/1'
ARCHIVE_MANIFEST_SCHEMA = 'af.test-archive-manifest/1'

CANONICAL_CHECK_NAME = 'ci / gate-verdict'
DEFAULT_REQUIRED_WORKFLOWS = ('CI', 'PR report')
PR_REPORT_CHECK_NAMES = frozenset({'af task report', 'AFL run report'})
GITHUB_ACTIONS_APP_SLUG = 'github-actions'
GITHUB_ACTIONS_APP_ID = 15368

PROTECTED_VALIDATION_PREFIXES = (
    '.github/workflows/',
    '.github/actions/',
    'scripts/performance/',
    'fixtures/performance/',
    '.config/devrec/',
    'scripts/vendor/devrec/',
    'crates/af-runtime/examples/perf-probe/',
    'crates/af-process/examples/perf-supervisor/',
)
PROTECTED_VALIDATION_FILES = frozenset({
    'scripts/attempt-ledger.py',
    'scripts/test-classes.py',
    'scripts/nextest-gate.py',
    'scripts/devrec_records.py',
    'scripts/worker-admission.py',
    'scripts/verify.sh',
    'scripts/verify-body.sh',
    'scripts/ci-step.py',
    'scripts/ci-disk.py',
    'scripts/ci-rustc-wrapper.sh',
    'scripts/ci-linker-wrapper.py',
    'scripts/ci-linker-wrapper.sh',
    'scripts/offline-isolation.py',
    'scripts/run-sandbox-release-contract.py',
    'scripts/release-smoke.sh',
    'scripts/release_policy.py',
    'scripts/resolve-release.sh',
    'scripts/install-nextest.sh',
    'makefile',
    '.config/test-quarantine.json',
    '.config/nextest.toml',
    '.config/task-gate.json',
    'schemas/test-class-plan-v3.json',
    'schemas/release-test-binding-v3.json',
    'schemas/test-class-receipt-v4.json',
    'crates/af-runtime/examples/perf-probe.rs',
    'crates/af-process/examples/perf-supervisor.rs',
    'crates/af-contracts/src/perf_calibration.rs',
    'crates/af-contracts/src/perf_trace.rs',
})
PROTECTED_VALIDATION_BASENAMES = frozenset({
    'build.rs',
    'rust-toolchain',
    'rust-toolchain.toml',
})
# Class jobs run with timeout-minutes: 180 (10,800s); allow 30m buffer above max job timeout
# so long quiet jobs are never falsely marked expired while still running.
DEFAULT_HEARTBEAT_TTL_SECONDS = 12600
MAX_PLAN_ZIP_BYTES = 1024 * 1024
MAX_PLAN_JSON_BYTES = 256 * 1024
MAX_RECEIPT_ZIP_BYTES = 64 * 1024 * 1024
MAX_ARCHIVE_ZIP_BYTES = 2 * 1024 * 1024 * 1024
MAX_COMMIT_TARBALL_BYTES = 256 * 1024 * 1024

RUN_URL_RE = re.compile(r'/actions/runs/([0-9]+)(?:/|$)')

GENERATION_MARKER_PREFIX = '<!-- af-candidate-generation:v1 '
GENERATION_HMAC_INFIX = ' hmac=sha256:'
GENERATION_MARKER_SUFFIX = ' -->'
PR_LINES_BLOCK_RE = re.compile(r'<!-- af-pr-lines:v1 -->.*?<!-- /af-pr-lines -->', re.DOTALL)

HEX64_RE = re.compile(r'^[a-f0-9]{64}$')
SHA_RE = re.compile(r'^[a-f0-9]{40,64}$')
DIGEST_RE = re.compile(r'^sha256:[a-f0-9]{64}$')
PLATFORM_RE = re.compile(r'^[A-Za-z0-9._-]+$')
SHARD_RE = re.compile(r'^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$')

RECEIPT_FIELDS = frozenset({
    'schema',
    'plan',
    'plan_sha256',
    'platform',
    'kind',
    'class',
    'shard_id',
    'run_id',
    'run_attempt',
    'job_id',
    'job_name',
    'candidate_sha',
    'workflow_ref_sha',
    'harness_digest',
    'artifact_digest',
    'status',
})


class LedgerError(ValueError):
    """Fail-closed ledger, producer provenance, receipt, or reconciliation refusal."""


class TransientApiError(RuntimeError):
    """Transient GitHub API / network / timeout error (must defer, never emit false failure)."""


def canonical_json_bytes(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode('utf-8')


def plan_digest(plan):
    if not isinstance(plan, dict):
        raise LedgerError('plan must be a JSON object')
    return hashlib.sha256(canonical_json_bytes(plan)).hexdigest()


def bytes_sha256(data):
    return 'sha256:' + hashlib.sha256(data).hexdigest()


def file_sha256(path):
    hasher = hashlib.sha256()
    with Path(path).open('rb') as stream:
        while True:
            chunk = stream.read(1024 * 1024)
            if not chunk:
                break
            hasher.update(chunk)
    return 'sha256:' + hasher.hexdigest()


def directory_evidence_digest(directory, *, exclude_names=('receipt.json',), require_non_empty=True):
    """Compute a deterministic SHA-256 over all regular files in a directory."""
    root = Path(directory)
    if not root.is_dir():
        raise LedgerError(f'evidence directory missing: {root}')
    hasher = hashlib.sha256()
    entries = []
    for path in sorted(root.rglob('*')):
        if path.is_symlink():
            raise LedgerError(f'refusing symlink in evidence directory: {path}')
        if not path.is_file():
            continue
        rel = path.relative_to(root).as_posix()
        if path.name in exclude_names and rel == path.name:
            continue
        entries.append((rel, path))
    if require_non_empty and not entries:
        raise LedgerError(f'evidence directory contains no evidence files besides receipt.json: {root}')
    entries.sort(key=lambda item: item[0])
    for rel, path in entries:
        data = path.read_bytes()
        hasher.update(f'{rel}\0{len(data)}\0'.encode('utf-8'))
        hasher.update(data)
    return 'sha256:' + hasher.hexdigest()


def zip_evidence_digest(bundle, receipt_member, *, exclude_names=('receipt.json',), require_non_empty=True):
    """Compute the exact same evidence digest over ZIP members sharing receipt_member's directory."""
    if receipt_member == 'receipt.json':
        prefix = ''
    elif receipt_member.endswith('/receipt.json'):
        prefix = receipt_member[:-len('receipt.json')]
    else:
        raise LedgerError(f'unexpected receipt member path: {receipt_member!r}')
    entries = []
    for info in bundle.infolist():
        if info.is_dir():
            continue
        name = info.filename
        if not name.startswith(prefix):
            continue
        rel = name[len(prefix):]
        if rel in exclude_names:
            continue
        entries.append((rel, info))
    entries.sort(key=lambda item: item[0])
    if require_non_empty and not entries:
        raise LedgerError(f'receipt archive contains no sibling evidence files beside {receipt_member!r}')
    hasher = hashlib.sha256()
    for rel, info in entries:
        data = bundle.read(info.filename)
        hasher.update(f'{rel}\0{len(data)}\0'.encode('utf-8'))
        hasher.update(data)
    return 'sha256:' + hasher.hexdigest()


def compute_harness_digest(root=ROOT):
    """Compute the protected-harness digest using trusted scripts/performance/cli.py."""
    result = subprocess.run(
        [sys.executable, '-I', str(ROOT / 'scripts/performance/cli.py'), 'harness-digest', '--root', str(root)],
        capture_output=True,
        text=True,
        timeout=60,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip()
        raise LedgerError(f'failed computing protected harness digest for {root}: {detail}')
    first = (result.stdout.strip().split() or [''])[0]
    if not DIGEST_RE.fullmatch(first):
        raise LedgerError(f'unexpected harness-digest output: {result.stdout!r}')
    return first


def os_to_platform(label):
    if not isinstance(label, str) or not label.strip():
        raise LedgerError(f'empty runner OS label: {label!r}')
    lower = label.strip().lower()
    if lower in ('linux',) or lower.startswith(('ubuntu', 'linux')):
        return 'Linux'
    if lower in ('macos', 'darwin') or lower.startswith(('macos', 'darwin')):
        return 'macOS'
    if lower in ('windows',) or lower.startswith('windows'):
        return 'Windows'
    raise LedgerError(f'unrecognized runner OS/platform label: {label!r}')


def plan_artifact_name(run_id, run_attempt):
    _require_pos_int(run_id, 'run_id')
    _require_pos_int(run_attempt, 'run_attempt')
    return f'validation-plan-{run_id}-{run_attempt}'


def archive_artifact_name(platform, run_id, run_attempt):
    if not isinstance(platform, str) or not PLATFORM_RE.fullmatch(platform):
        raise LedgerError(f'invalid platform: {platform!r}')
    _require_pos_int(run_id, 'run_id')
    _require_pos_int(run_attempt, 'run_attempt')
    return f'validation-archive-{platform}-{run_id}-{run_attempt}'


def receipt_artifact_name(platform, kind, shard_id, run_id, run_attempt):
    if not isinstance(platform, str) or not PLATFORM_RE.fullmatch(platform):
        raise LedgerError(f'invalid platform: {platform!r}')
    if kind not in RECEIPT_KINDS:
        raise LedgerError(f'invalid receipt kind: {kind!r}')
    if not isinstance(shard_id, str) or not SHARD_RE.fullmatch(shard_id):
        raise LedgerError(f'invalid shard_id: {shard_id!r}')
    _require_pos_int(run_id, 'run_id')
    _require_pos_int(run_attempt, 'run_attempt')
    return f'validation-receipt-{platform}-{kind}-{shard_id}-{run_id}-{run_attempt}'


def _require_pos_int(value, name):
    if type(value) is not int or value < 1:
        raise LedgerError(f'{name} must be a positive integer, got {value!r}')
    return value


def _check_nullable_pos_int(value, name):
    if value is not None:
        _require_pos_int(value, name)


def _check_nullable_regex(value, pattern, name):
    if value is not None and (not isinstance(value, str) or not pattern.fullmatch(value)):
        raise LedgerError(f'invalid {name}: {value!r}')


def make_receipt(
    plan,
    *,
    platform,
    kind,
    shard_id='0',
    run_id=None,
    run_attempt=None,
    job_id=None,
    job_name=None,
    candidate_sha=None,
    workflow_ref_sha=None,
    harness_digest=None,
    artifact_digest=None,
    status='success',
):
    """Construct and validate an af.test-class-receipt/4 object."""
    receipt = {
        'schema': RECEIPT_SCHEMA,
        'plan': plan,
        'plan_sha256': plan_digest(plan),
        'platform': platform,
        'kind': kind,
        'class': kind if kind in CLASSES else None,
        'shard_id': str(shard_id),
        'run_id': run_id,
        'run_attempt': run_attempt,
        'job_id': job_id,
        'job_name': job_name,
        'candidate_sha': candidate_sha,
        'workflow_ref_sha': workflow_ref_sha,
        'harness_digest': harness_digest,
        'artifact_digest': artifact_digest,
        'status': status,
    }
    return validate_receipt(receipt)


def validate_receipt(
    value,
    *,
    expected_plan=None,
    hosted=False,
    expected_run_id=None,
    expected_run_attempt=None,
    expected_candidate_sha=None,
    expected_workflow_ref_sha=None,
    expected_harness_digest=None,
    expected_artifact_digest=None,
):
    """Strictly validate an af.test-class-receipt/4 document (fails closed on v3 and earlier)."""
    if not isinstance(value, dict):
        raise LedgerError('receipt must be a JSON object')
    if value.get('schema') != RECEIPT_SCHEMA:
        raise LedgerError(f'unsupported receipt schema {value.get("schema")!r}; expected {RECEIPT_SCHEMA!r}')
    if set(value) != RECEIPT_FIELDS:
        missing = sorted(RECEIPT_FIELDS - set(value))
        extra = sorted(set(value) - RECEIPT_FIELDS)
        raise LedgerError(f'invalid receipt shape: missing={missing}, extra={extra}')
    if value['status'] != 'success':
        raise LedgerError(f'receipt status is not success: {value["status"]!r}')
    if not isinstance(value['platform'], str) or not PLATFORM_RE.fullmatch(value['platform']):
        raise LedgerError(f'invalid receipt platform: {value["platform"]!r}')
    if value['kind'] not in RECEIPT_KINDS:
        raise LedgerError(f'unknown receipt kind: {value["kind"]!r}')
    expected_class = value['kind'] if value['kind'] in CLASSES else None
    if value['class'] != expected_class:
        raise LedgerError(f'receipt class {value["class"]!r} disagrees with kind {value["kind"]!r}')
    if not isinstance(value['shard_id'], str) or not SHARD_RE.fullmatch(value['shard_id']):
        raise LedgerError(f'invalid receipt shard_id: {value["shard_id"]!r}')
    if not isinstance(value['plan'], dict):
        raise LedgerError('receipt plan must be an object')
    if not isinstance(value['plan_sha256'], str) or not HEX64_RE.fullmatch(value['plan_sha256']):
        raise LedgerError(f'invalid receipt plan_sha256: {value["plan_sha256"]!r}')
    computed_plan_sha = plan_digest(value['plan'])
    if value['plan_sha256'] != computed_plan_sha:
        raise LedgerError('receipt plan_sha256 disagrees with embedded plan')

    _check_nullable_pos_int(value['run_id'], 'run_id')
    _check_nullable_pos_int(value['run_attempt'], 'run_attempt')
    _check_nullable_pos_int(value['job_id'], 'job_id')
    if value['job_name'] is not None and (not isinstance(value['job_name'], str) or not value['job_name'].strip()):
        raise LedgerError(f'invalid job_name: {value["job_name"]!r}')
    _check_nullable_regex(value['candidate_sha'], SHA_RE, 'candidate_sha')
    _check_nullable_regex(value['workflow_ref_sha'], SHA_RE, 'workflow_ref_sha')
    _check_nullable_regex(value['harness_digest'], DIGEST_RE, 'harness_digest')
    _check_nullable_regex(value['artifact_digest'], DIGEST_RE, 'artifact_digest')

    if hosted:
        for field in (
            'run_id',
            'run_attempt',
            'job_id',
            'job_name',
            'candidate_sha',
            'workflow_ref_sha',
            'harness_digest',
            'artifact_digest',
        ):
            if value[field] is None:
                raise LedgerError(f'hosted receipt missing required provenance field: {field}')

    if expected_plan is not None:
        if value['plan'] != expected_plan or value['plan_sha256'] != plan_digest(expected_plan):
            raise LedgerError('receipt plan or plan_sha256 does not match expected plan')
    if expected_run_id is not None and value['run_id'] != expected_run_id:
        raise LedgerError(f'receipt run_id {value["run_id"]!r} != expected {expected_run_id!r}')
    if expected_run_attempt is not None and value['run_attempt'] != expected_run_attempt:
        raise LedgerError(f'receipt run_attempt {value["run_attempt"]!r} != expected {expected_run_attempt!r}')
    if expected_candidate_sha is not None and value['candidate_sha'] != expected_candidate_sha:
        raise LedgerError(
            f'receipt candidate_sha {value["candidate_sha"]!r} != expected {expected_candidate_sha!r}'
        )
    if expected_workflow_ref_sha is not None and value['workflow_ref_sha'] != expected_workflow_ref_sha:
        raise LedgerError(
            f'receipt workflow_ref_sha {value["workflow_ref_sha"]!r} != expected {expected_workflow_ref_sha!r}'
        )
    if expected_harness_digest is not None and value['harness_digest'] != expected_harness_digest:
        raise LedgerError(
            f'receipt harness_digest {value["harness_digest"]!r} != expected {expected_harness_digest!r}'
        )
    if expected_artifact_digest is not None and value['artifact_digest'] != expected_artifact_digest:
        raise LedgerError(
            f'receipt artifact_digest {value["artifact_digest"]!r} != expected {expected_artifact_digest!r}'
        )
    return value


def _strip_reusable_prefix(job_name):
    text = job_name.strip()
    if ' / ' in text:
        return text.rsplit(' / ', 1)[1].strip()
    return text


def parse_job_cell(job_name):
    """Map a GitHub Actions job name to (platform, kind, shard_id) or None if not a receipt cell."""
    if not isinstance(job_name, str) or not job_name.strip() or "${{" in job_name:
        return None
    leaf = _strip_reusable_prefix(job_name)
    if leaf == 'base-lint-policy':
        return ('Linux', 'base-lint-policy', '0')
    if leaf in ('container-probes', 'telemetry-build-smoke', 'telemetry-runtime-smoke'):
        return ('Linux', leaf, '0')
    if leaf == 'Qualify AFL native targets':
        return ('Linux', 'afl-native-reference', '0')

    match = re.fullmatch(r'base \(([^()]+)\)', leaf)
    if match:
        return (os_to_platform(match.group(1)), 'base', '0')

    match = re.fullmatch(r'base-smoke \(([^()]+)\)', leaf)
    if match:
        return (os_to_platform(match.group(1)), 'base-smoke', '0')

    # class functional shard 1/2 (ubuntu-latest)
    match = re.fullmatch(
        r"class (functional|e2e|uix|perf) shard ([A-Za-z0-9._-]+)/[0-9]+ \(([^()]+)\)",
        leaf,
    )
    if match:
        kind, shard, runner_os = match.groups()
        return (os_to_platform(runner_os), kind, shard)

    # class functional (ubuntu-latest)
    # class functional (ubuntu-latest, shard 1)
    # class functional (ubuntu-latest) [shard 1]
    match = re.fullmatch(
        r'class (functional|e2e|uix|perf) \(([^(),]+?)(?:,\s*shard\s+([A-Za-z0-9._-]+))?\)(?:\s*\[shard\s+([A-Za-z0-9._-]+)\])?',
        leaf,
    )
    if match:
        kind, runner_os, shard_a, shard_b = match.groups()
        shard = shard_a or shard_b or '0'
        return (os_to_platform(runner_os), kind, shard)

    return None


def job_is_producer(job_name, producer_kind, platform=None):
    """Return True if job_name is the producer job for `plan` or `archive`."""
    if not isinstance(job_name, str) or not job_name.strip() or "${{" in job_name:
        return False
    leaf = _strip_reusable_prefix(job_name)
    if producer_kind == 'plan':
        return leaf == 'resolve'
    if producer_kind == 'archive':
        if leaf == 'build-test-archive':
            return platform in (None, 'Linux')
        match = re.fullmatch(r'build-test-archive \(([^()]+)\)', leaf)
        if not match:
            return False
        job_platform = os_to_platform(match.group(1))
        return platform is None or job_platform == platform
    raise LedgerError(f'unknown producer kind: {producer_kind!r}')


def _require_complete_attempts(jobs_by_attempt, current_attempt):
    _require_pos_int(current_attempt, 'current_attempt')
    if not isinstance(jobs_by_attempt, dict):
        raise LedgerError('jobs_by_attempt must be a mapping of attempt -> jobs list')
    normalized = {}
    for key, value in jobs_by_attempt.items():
        try:
            attempt = int(key)
        except (TypeError, ValueError) as error:
            raise LedgerError(f'invalid attempt key in jobs_by_attempt: {key!r}') from error
        if not isinstance(value, list):
            raise LedgerError(f'jobs for attempt {attempt} must be a list')
        normalized[attempt] = value
    missing = [a for a in range(1, current_attempt + 1) if a not in normalized]
    if missing:
        raise LedgerError(f'incomplete attempt ledger; missing Jobs API snapshots for attempts {missing}')
    return normalized


def _collect_normalized_jobs(jobs_by_attempt, current_attempt):
    """Normalize Jobs API listings across attempts 1..=current_attempt.

    Uses each job's own `run_attempt` (falling back to the listing key only when omitted)
    and deduplicates jobs carried over into later attempt listings by `job['id']`, keeping
    the highest `run_attempt` (and freshest listing snapshot for equal `run_attempt`).
    """
    attempts = _require_complete_attempts(jobs_by_attempt, current_attempt)
    by_id = {}
    without_id = []
    for listing_attempt in range(1, current_attempt + 1):
        for job in attempts[listing_attempt]:
            if not isinstance(job, dict):
                raise LedgerError(f'job entry in attempt {listing_attempt} must be an object')
            raw_attempt = job.get('run_attempt')
            if raw_attempt is not None:
                job_attempt = _require_pos_int(raw_attempt, 'job.run_attempt')
                if job_attempt > listing_attempt or job_attempt > current_attempt:
                    raise LedgerError(
                        f'job {job.get("id")!r} ({job.get("name")!r}) has run_attempt={job_attempt} '
                        f'exceeding listing attempt {listing_attempt} / current_attempt {current_attempt}'
                    )
            else:
                job_attempt = listing_attempt

            raw_id = job.get('id')
            if raw_id is not None:
                jid = _require_pos_int(raw_id, 'job.id')
                existing = by_id.get(jid)
                if existing is None:
                    by_id[jid] = (job_attempt, listing_attempt, job)
                else:
                    prev_attempt, prev_listing, prev_job = existing
                    if prev_job.get('name') != job.get('name'):
                        raise LedgerError(
                            f'conflicting job names for duplicate job id {jid}: '
                            f'{prev_job.get("name")!r} vs {job.get("name")!r}'
                        )
                    if (job_attempt, listing_attempt) >= (prev_attempt, prev_listing):
                        by_id[jid] = (job_attempt, listing_attempt, job)
            else:
                without_id.append((job_attempt, job))

    normalized = [(job_attempt, job) for job_attempt, _, job in by_id.values()]
    normalized.extend(without_id)
    return normalized


def resolve_effective_jobs(
    jobs_by_attempt,
    *,
    current_attempt,
    required_jobs,
    run_id=None,
    expected_head_sha=None,
    producer_attempts=None,
    causal_dependencies=None,
    placeholder_expansions=None,
):
    """Resolve authoritative cross-attempt jobs for a workflow run.

    Enforces:
    - Complete attempt listings 1..=current_attempt with validated job run_id/head_sha/run_attempt.
    - Latest-attempt selection per job name (including skipped/failed jobs so an attempt-N skip or
      failure can never inherit an earlier attempt's success), failing closed on same-attempt duplicates.
    - Superseded unexpanded matrix placeholders (e.g. `validation / classes`) are ignored ONLY when
      explicitly declared in `placeholder_expansions`, strictly prior to `current_attempt`, completed
      with conclusion `'skipped'`, unambiguous, and strictly older than every expanded target job.
    - Producer causality: every job in `producer_attempts` must resolve at its exact expected attempt,
      and every downstream job in `causal_dependencies` must resolve at an attempt >= every upstream
      job's effective attempt.

    Returns a dict mapping each required job name to `(job_attempt, job)`.
    """
    _require_pos_int(current_attempt, 'current_attempt')
    if run_id is not None:
        _require_pos_int(run_id, 'run_id')
    if expected_head_sha is not None and (
        not isinstance(expected_head_sha, str) or not SHA_RE.fullmatch(expected_head_sha)
    ):
        raise LedgerError(f'invalid expected_head_sha: {expected_head_sha!r}')

    required_set = set(required_jobs)
    if not required_set:
        raise LedgerError('required_jobs must not be empty')

    attempts = _require_complete_attempts(jobs_by_attempt, current_attempt)
    for listing_attempt in range(1, current_attempt + 1):
        for job in attempts[listing_attempt]:
            if not isinstance(job, dict):
                raise LedgerError(f'job entry in attempt {listing_attempt} must be an object')
            raw_att = job.get('run_attempt', listing_attempt)
            if type(raw_att) is not int or raw_att < 1 or raw_att > listing_attempt:
                raise LedgerError('foreign CI job identity/attempt')
            if run_id is not None and job.get('run_id') != run_id:
                raise LedgerError('foreign CI job identity/attempt')
            if expected_head_sha is not None and job.get('head_sha') != expected_head_sha:
                raise LedgerError('foreign CI job identity/attempt')

    normalized = _collect_normalized_jobs(attempts, current_attempt)
    by_name = {}
    for job_att, job in normalized:
        name = job.get('name')
        if not isinstance(name, str) or not name.strip():
            raise LedgerError('incomplete or ambiguous release CI jobs: invalid job name')
        prev = by_name.get(name)
        if prev is None or job_att > prev[0]:
            by_name[name] = (job_att, [job])
        elif job_att == prev[0]:
            prev[1].append(job)

    for name, (job_att, items) in sorted(by_name.items()):
        if len(items) != 1:
            raise LedgerError(
                f'incomplete or ambiguous release CI jobs: duplicate job {name!r} at attempt {job_att}'
            )

    missing = sorted(required_set - set(by_name))
    if missing:
        raise LedgerError(f'incomplete or ambiguous release CI jobs: missing {missing}')

    placeholders = placeholder_expansions or {}
    extra = sorted(set(by_name) - required_set)
    for name in extra:
        job_att, [job] = by_name[name]
        targets = set(placeholders.get(name) or ())
        superseded = (
            bool(targets)
            and targets <= required_set
            and job_att < current_attempt
            and job.get('status') == 'completed'
            and job.get('conclusion') == 'skipped'
            and all(by_name[target][0] > job_att for target in targets)
        )
        if not superseded:
            raise LedgerError(
                f'incomplete or ambiguous release CI jobs: unexpected job {name!r} at attempt {job_att}'
            )

    effective = {name: (by_name[name][0], by_name[name][1][0]) for name in required_set}

    for producer_name, expected_att in sorted((producer_attempts or {}).items()):
        _require_pos_int(expected_att, f'producer_attempts[{producer_name!r}]')
        if producer_name not in effective:
            raise LedgerError(f'missing producer job {producer_name!r} in effective jobs')
        actual_att = effective[producer_name][0]
        if actual_att != expected_att:
            raise LedgerError(
                f'producer job {producer_name!r} attempt {actual_att} != expected producer attempt {expected_att}'
            )

    for downstream_name, upstreams in sorted((causal_dependencies or {}).items()):
        if downstream_name not in effective:
            raise LedgerError(f'unknown downstream job {downstream_name!r} in causal_dependencies')
        downstream_att = effective[downstream_name][0]
        for upstream_name in upstreams:
            if upstream_name not in effective:
                raise LedgerError(
                    f'unknown upstream job {upstream_name!r} for {downstream_name!r} in causal_dependencies'
                )
            upstream_att = effective[upstream_name][0]
            if downstream_att < upstream_att:
                raise LedgerError(
                    f'stale downstream job {downstream_name!r} at attempt {downstream_att} '
                    f'predates upstream {upstream_name!r} at attempt {upstream_att}'
                )

    return effective


def resolve_current_job(jobs, *, run_attempt, platform, kind, shard_id='0', runner_name=None):
    """Identify the currently executing job's numeric id and full name within run_attempt."""
    _require_pos_int(run_attempt, 'run_attempt')
    target_cell = (os_to_platform(platform), kind, str(shard_id))
    candidates = []
    for job in jobs or ():
        if not isinstance(job, dict):
            continue
        raw_attempt = job.get('run_attempt')
        job_attempt = _require_pos_int(raw_attempt, 'job.run_attempt') if raw_attempt is not None else run_attempt
        if job_attempt != run_attempt:
            continue
        if parse_job_cell(job.get('name', '')) == target_cell:
            candidates.append(job)
    if runner_name and len(candidates) > 1:
        narrowed = [j for j in candidates if j.get('runner_name') == runner_name]
        if narrowed:
            candidates = narrowed
    if len(candidates) != 1:
        raise LedgerError(
            f'expected exactly 1 job for cell {target_cell} in attempt {run_attempt}, found {len(candidates)}'
        )
    selected = candidates[0]
    job_id = _require_pos_int(selected.get('id'), 'job.id')
    job_name = selected.get('name')
    if not isinstance(job_name, str) or not job_name.strip():
        raise LedgerError(f'resolved job {job_id} has invalid name: {job_name!r}')
    return {'job_id': job_id, 'job_name': job_name}


def resolve_producer_attempt(
    jobs_by_attempt,
    artifacts,
    *,
    run_id,
    current_attempt,
    producer_kind,
    platform=None,
    expected_candidate_sha=None,
):
    """Resolve the latest applicable successful producer attempt and its immutable artifact.

    Fail-closed rules:
    - Enumerates every attempt 1..=current_attempt, using each job's own `run_attempt` and
      deduplicating carried-over jobs by `job['id']`.
    - Finds A_latest = max attempt in which the producer job was created/scheduled (any status).
    - Requires A_latest to have exactly one producer job with status='completed' and conclusion='success'.
      If A_latest failed/cancelled/timed_out/is_running, earlier attempts are permanently invalidated.
    - Requires exactly one unexpired artifact with the exact expected name, run_id, head_sha and sha256 digest.
    """
    _require_pos_int(run_id, 'run_id')
    if producer_kind not in PRODUCER_KINDS:
        raise LedgerError(f'unsupported producer kind: {producer_kind!r}')
    if producer_kind == 'archive' and not platform:
        raise LedgerError('archive producer resolution requires --platform')
    if platform is not None:
        platform = os_to_platform(platform)
    if expected_candidate_sha is not None and not SHA_RE.fullmatch(expected_candidate_sha):
        raise LedgerError(f'invalid expected_candidate_sha: {expected_candidate_sha!r}')

    normalized_jobs = _collect_normalized_jobs(jobs_by_attempt, current_attempt)
    matches = [
        (attempt, job)
        for attempt, job in normalized_jobs
        if job_is_producer(job.get('name', ''), producer_kind, platform=platform)
    ]

    if not matches:
        label = f'{producer_kind} ({platform})' if platform else producer_kind
        raise LedgerError(f'missing producer job for {label} across attempts 1..={current_attempt}')

    latest_attempt = max(attempt for attempt, _ in matches)
    latest_jobs = [job for attempt, job in matches if attempt == latest_attempt]
    if len(latest_jobs) != 1:
        raise LedgerError(
            f'ambiguous producer jobs for {producer_kind} in attempt {latest_attempt}: {len(latest_jobs)}'
        )
    latest_job = latest_jobs[0]
    if latest_job.get('status') != 'completed' or latest_job.get('conclusion') != 'success':
        raise LedgerError(
            f'latest producer attempt {latest_attempt} for {producer_kind} did not succeed '
            f'(status={latest_job.get("status")!r}, conclusion={latest_job.get("conclusion")!r}); '
            'earlier attempts are invalidated'
        )

    expected_name = (
        plan_artifact_name(run_id, latest_attempt)
        if producer_kind == 'plan'
        else archive_artifact_name(platform, run_id, latest_attempt)
    )
    matching_artifacts = [a for a in artifacts if a.get('name') == expected_name]
    if not matching_artifacts:
        raise LedgerError(
            f'missing producer artifact {expected_name!r} for latest producer attempt {latest_attempt}'
        )
    if len(matching_artifacts) != 1:
        raise LedgerError(f'ambiguous duplicate producer artifacts for {expected_name!r}')

    artifact = matching_artifacts[0]
    if artifact.get('expired'):
        raise LedgerError(f'producer artifact {expected_name!r} is expired')
    origin = artifact.get('workflow_run') or {}
    if origin.get('id') != run_id:
        raise LedgerError(
            f'foreign producer artifact origin run_id {origin.get("id")!r} != {run_id!r}'
        )
    if expected_candidate_sha is not None and origin.get('head_sha') != expected_candidate_sha:
        raise LedgerError(
            f'producer artifact head_sha {origin.get("head_sha")!r} != expected {expected_candidate_sha!r}'
        )
    digest = artifact.get('digest')
    if not isinstance(digest, str) or not DIGEST_RE.fullmatch(digest):
        raise LedgerError(f'producer artifact {expected_name!r} missing valid sha256 digest: {digest!r}')
    artifact_id = _require_pos_int(artifact.get('id'), 'artifact.id')

    return {
        'schema': PRODUCER_PROVENANCE_SCHEMA,
        'producer_kind': producer_kind,
        'platform': platform,
        'run_id': run_id,
        'current_attempt': current_attempt,
        'producer_attempt': latest_attempt,
        'job_id': latest_job.get('id'),
        'job_name': latest_job.get('name'),
        'artifact_id': artifact_id,
        'artifact_name': expected_name,
        'artifact_digest': digest,
        'head_sha': origin.get('head_sha'),
    }


def _safe_zip_members(bundle, max_total_bytes):
    total = 0
    names = []
    seen = set()
    for info in bundle.infolist():
        name = info.filename
        raw_parts = name.rstrip('/').split('/') if name else []
        if not name or name.startswith('/') or '\\' in name or '//' in name or any(seg in ('', '.', '..') for seg in raw_parts):
            raise LedgerError(f'unsafe ZIP member path: {name!r}')
        canon = '/'.join(raw_parts)
        if canon in seen:
            raise LedgerError(f'duplicate ZIP member path: {name!r}')
        seen.add(canon)
        # Reject Unix symlinks inside ZIP archives (mode 0o120000).
        if (info.external_attr >> 16) & 0o170000 == 0o120000:
            raise LedgerError(f'refusing symlink in ZIP archive: {name!r}')
        total += info.file_size
        if total > max_total_bytes:
            raise LedgerError(f'ZIP extracted size exceeds budget ({max_total_bytes} bytes)')
        names.append(info)
    return names


def extract_verified_producer_zip(
    zip_bytes,
    provenance,
    output_dir,
    *,
    expected_source_sha=None,
    expected_plan_sha256=None,
    expected_archive_sha256=None,
    validate_plan_fn=None,
):
    """Verify downloaded producer ZIP digest, unpack safely, and verify source/plan/archive digests."""
    if not isinstance(zip_bytes, (bytes, bytearray)):
        raise LedgerError('zip_bytes must be bytes')
    kind = provenance.get('producer_kind')
    max_zip = MAX_PLAN_ZIP_BYTES if kind == 'plan' else MAX_ARCHIVE_ZIP_BYTES
    if len(zip_bytes) > max_zip:
        raise LedgerError(f'producer artifact ZIP exceeds {max_zip} bytes')
    actual_zip_digest = bytes_sha256(zip_bytes)
    if actual_zip_digest != provenance.get('artifact_digest'):
        raise LedgerError(
            f'producer artifact ZIP digest mismatch: got {actual_zip_digest}, '
            f'expected {provenance.get("artifact_digest")}'
        )

    out = Path(output_dir)
    out.mkdir(parents=True, exist_ok=True)

    try:
        bundle = zipfile.ZipFile(io.BytesIO(zip_bytes))
    except zipfile.BadZipFile as error:
        raise LedgerError(f'corrupt producer artifact ZIP: {error}') from error

    with bundle:
        if kind == 'plan':
            infos = _safe_zip_members(bundle, MAX_PLAN_JSON_BYTES)
            names = [info.filename for info in infos if not info.is_dir()]
            if names != ['plan.json']:
                raise LedgerError(f'unexpected plan artifact contents: {names!r}')
            raw = bundle.read('plan.json')
            try:
                plan = json.loads(raw.decode('utf-8'))
            except (UnicodeDecodeError, json.JSONDecodeError) as error:
                raise LedgerError(f'malformed plan.json: {error}') from error
            if validate_plan_fn is not None:
                validate_plan_fn(plan)
            actual_plan_sha = plan_digest(plan)
            if expected_source_sha is not None and plan.get('sha') != expected_source_sha:
                raise LedgerError(
                    f'plan source_sha {plan.get("sha")!r} != expected {expected_source_sha!r}'
                )
            if expected_plan_sha256 is not None and actual_plan_sha != expected_plan_sha256:
                raise LedgerError(
                    f'plan_sha256 {actual_plan_sha} != expected {expected_plan_sha256}'
                )
            target = out / 'plan.json'
            target.write_text(json.dumps(plan, indent=2, sort_keys=True) + '\n', encoding='utf-8')
            return {
                **provenance,
                'source_sha': plan.get('sha'),
                'plan_sha256': actual_plan_sha,
                'plan_path': str(target),
            }

        if kind == 'archive':
            infos = _safe_zip_members(bundle, MAX_ARCHIVE_ZIP_BYTES)
            file_names = {info.filename for info in infos if not info.is_dir()}
            if 'archive-manifest.json' not in file_names or 'af-tests.tar.zst' not in file_names:
                raise LedgerError(
                    f'archive artifact missing required files; found {sorted(file_names)}'
                )
            try:
                manifest = json.loads(bundle.read('archive-manifest.json').decode('utf-8'))
            except (UnicodeDecodeError, json.JSONDecodeError) as error:
                raise LedgerError(f'malformed archive-manifest.json: {error}') from error
            if not isinstance(manifest, dict) or manifest.get('schema') != ARCHIVE_MANIFEST_SCHEMA:
                raise LedgerError(
                    f'unsupported archive manifest schema: {manifest.get("schema") if isinstance(manifest, dict) else None!r}'
                )
            archive_bytes = bundle.read('af-tests.tar.zst')
            actual_archive_digest = bytes_sha256(archive_bytes)
            manifest_digest = manifest.get('archive_sha256')
            if isinstance(manifest_digest, str) and HEX64_RE.fullmatch(manifest_digest):
                manifest_digest = 'sha256:' + manifest_digest
            if manifest_digest != actual_archive_digest:
                raise LedgerError(
                    f'archive-manifest.json digest {manifest_digest!r} != actual {actual_archive_digest!r}'
                )
            if expected_archive_sha256 is not None:
                norm_expected = (
                    'sha256:' + expected_archive_sha256
                    if HEX64_RE.fullmatch(expected_archive_sha256)
                    else expected_archive_sha256
                )
                if actual_archive_digest != norm_expected:
                    raise LedgerError(
                        f'archive_sha256 {actual_archive_digest} != expected {norm_expected}'
                    )
            if expected_source_sha is not None and manifest.get('source_sha') != expected_source_sha:
                raise LedgerError(
                    f'archive source_sha {manifest.get("source_sha")!r} != expected {expected_source_sha!r}'
                )
            if expected_plan_sha256 is not None and manifest.get('plan_sha256') != expected_plan_sha256:
                raise LedgerError(
                    f'archive plan_sha256 {manifest.get("plan_sha256")!r} != expected {expected_plan_sha256!r}'
                )
            for info in infos:
                if info.is_dir():
                    continue
                dest = out / info.filename
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(bundle.read(info.filename))
            return {
                **provenance,
                'source_sha': manifest.get('source_sha'),
                'plan_sha256': manifest.get('plan_sha256'),
                'archive_sha256': actual_archive_digest,
                'manifest_path': str(out / 'archive-manifest.json'),
                'archive_path': str(out / 'af-tests.tar.zst'),
            }

        raise LedgerError(f'unsupported producer kind: {kind!r}')


def expected_cells_for_plan(
    plan,
    platforms,
    *,
    hosted_checks=None,
    include_base=True,
    include_hosted=True,
    shards_by_cell=None,
):
    """Compute the required set of (platform, kind, shard_id) cells from a validated plan."""
    shards_by_cell = shards_by_cell or {}
    cells = []
    for platform in platforms:
        if include_base:
            cells.append((platform, 'base', '0'))
        for kind in plan['selected']:
            shards = shards_by_cell.get((platform, kind)) or ('0',)
            for shard in shards:
                cells.append((platform, kind, str(shard)))
    if include_hosted and hosted_checks and 'Linux' in platforms:
        for job_kind, cls in sorted(hosted_checks.items()):
            if cls in plan['selected']:
                cells.append(('Linux', job_kind, '0'))
    return cells


def discover_receipts(directory):
    """Discover all receipt.json files beneath directory, recomputing each sibling evidence digest."""
    root = Path(directory)
    if not root.exists():
        return []
    found = []
    for path in sorted(root.rglob('receipt.json')):
        if path.is_symlink():
            raise LedgerError(f'refusing symlink receipt: {path}')
        try:
            payload = json.loads(path.read_text(encoding='utf-8'))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
            raise LedgerError(f'unreadable receipt {path}: {error}') from error
        try:
            computed_digest = directory_evidence_digest(path.parent, require_non_empty=True)
        except LedgerError:
            computed_digest = None
        found.append({
            'path': str(path),
            'receipt': payload,
            'computed_evidence_digest': computed_digest,
        })
    return found


def verify_attempt_ledger(
    *,
    run_id,
    current_attempt,
    plan,
    expected_cells,
    jobs_by_attempt,
    receipt_records,
    candidate_sha,
    workflow_ref_sha=None,
    harness_digest=None,
    artifacts=None,
):
    """Independently verify every required cell C at its authoritative latest attempt A_latest(C).

    - Enumerates every attempt 1..=current_attempt from the Jobs API, using each job's own
      `run_attempt` and deduplicating carried-over jobs by `job['id']`.
    - For each required cell C = (platform, kind, shard_id), computes A_latest(C), the highest
      attempt where a job for C was created/scheduled (in ANY status).
    - Requires A_latest(C) to have completed with conclusion == 'success', AND requires exactly
      one verified af.test-class-receipt/4 for (C, run_id, A_latest(C)) matching (candidate_sha,
      plan_sha256, workflow_ref_sha, harness_digest, job_id, job_name), with recomputed
      evidence digest matching receipt['artifact_digest'] and downloaded ZIP digest matching API.
    - Any newer-attempt failure, cancellation, timeout, in-progress run, crash-before-upload,
      stale receipt, duplicate receipt, or v3 receipt fails closed.
    """
    _require_pos_int(run_id, 'run_id')
    normalized_jobs = _collect_normalized_jobs(jobs_by_attempt, current_attempt)
    if not isinstance(candidate_sha, str) or not SHA_RE.fullmatch(candidate_sha):
        raise LedgerError(f'invalid candidate_sha: {candidate_sha!r}')
    if workflow_ref_sha is not None and not SHA_RE.fullmatch(workflow_ref_sha):
        raise LedgerError(f'invalid workflow_ref_sha: {workflow_ref_sha!r}')
    if harness_digest is not None and not DIGEST_RE.fullmatch(harness_digest):
        raise LedgerError(f'invalid harness_digest: {harness_digest!r}')

    expected_set = {tuple(cell) for cell in expected_cells}
    if not expected_set:
        raise LedgerError('expected_cells must not be empty')
    expected_plan_sha = plan_digest(plan)

    # Index and strictly validate all discovered receipts first (fail closed on ANY bad/v3/foreign receipt).
    by_cell_attempt = {}
    for record in receipt_records:
        if isinstance(record, tuple) and len(record) == 2:
            path, payload = record
            meta = {}
            computed_ev = None
            if path is not None and Path(path).is_file():
                try:
                    computed_ev = directory_evidence_digest(Path(path).parent, require_non_empty=True)
                except LedgerError:
                    computed_ev = None
        elif isinstance(record, dict) and 'receipt' in record:
            path = record.get('path')
            payload = record['receipt']
            meta = record
            computed_ev = record.get('computed_evidence_digest')
            if computed_ev is None and path is not None and Path(path).is_file():
                try:
                    computed_ev = directory_evidence_digest(Path(path).parent, require_non_empty=True)
                except LedgerError:
                    computed_ev = None
        else:
            raise LedgerError('invalid receipt_records entry')

        validated = validate_receipt(
            payload,
            expected_plan=plan,
            hosted=True,
            expected_run_id=run_id,
            expected_candidate_sha=candidate_sha,
            expected_workflow_ref_sha=workflow_ref_sha,
            expected_harness_digest=harness_digest,
        )
        cell = (validated['platform'], validated['kind'], validated['shard_id'])
        if cell not in expected_set:
            raise LedgerError(f'unexpected receipt cell {cell} not in required plan cells')
        attempt = validated['run_attempt']
        if attempt > current_attempt:
            raise LedgerError(f'receipt attempt {attempt} exceeds current_attempt {current_attempt}')
        by_cell_attempt.setdefault((cell, attempt), []).append({
            'path': str(path) if path is not None else None,
            'receipt': validated,
            'artifact_id': meta.get('artifact_id'),
            'artifact_name': meta.get('artifact_name'),
            'downloaded_zip_digest': meta.get('downloaded_zip_digest'),
            'computed_evidence_digest': computed_ev,
        })

    # Index artifacts by name if supplied from GitHub Actions API.
    artifacts_by_name = None
    if artifacts is not None:
        artifacts_by_name = {}
        for item in artifacts:
            artifacts_by_name.setdefault(item.get('name'), []).append(item)

    verified_cells = {}
    for cell in sorted(expected_set):
        platform, kind, shard_id = cell
        cell_jobs = [
            (attempt, job)
            for attempt, job in normalized_jobs
            if parse_job_cell(job.get('name', '')) == cell
        ]

        if not cell_jobs:
            raise LedgerError(
                f'missing job for required cell {cell} across attempts 1..={current_attempt}'
            )

        latest_attempt = max(attempt for attempt, _ in cell_jobs)
        latest_jobs = [job for attempt, job in cell_jobs if attempt == latest_attempt]
        if len(latest_jobs) != 1:
            raise LedgerError(
                f'ambiguous duplicate jobs for cell {cell} in attempt {latest_attempt}: {len(latest_jobs)}'
            )
        latest_job = latest_jobs[0]
        if latest_job.get('status') != 'completed' or latest_job.get('conclusion') != 'success':
            raise LedgerError(
                f'cell {cell} failed/incomplete at latest attempt {latest_attempt} '
                f'(status={latest_job.get("status")!r}, conclusion={latest_job.get("conclusion")!r}); '
                'prior attempt receipts are invalidated'
            )

        matches = by_cell_attempt.get((cell, latest_attempt), [])
        if not matches:
            prior_attempts = sorted(
                att for (c, att) in by_cell_attempt if c == cell and att < latest_attempt
            )
            detail = (
                f' (stale prior attempt receipts {prior_attempts} are invalidated)'
                if prior_attempts
                else ''
            )
            raise LedgerError(
                f'missing receipt for cell {cell} at latest attempt {latest_attempt}{detail}'
            )
        if len(matches) != 1:
            raise LedgerError(
                f'duplicate receipts for cell {cell} at latest attempt {latest_attempt}: {len(matches)}'
            )

        selected = matches[0]
        receipt = selected['receipt']
        if latest_job.get('id') is None:
            raise LedgerError(
                f'Jobs API job missing numeric id for cell {cell} attempt {latest_attempt}'
            )
        if receipt['job_id'] != latest_job['id']:
            raise LedgerError(
                f'receipt job_id {receipt["job_id"]!r} != Jobs API job id {latest_job["id"]!r} '
                f'for cell {cell} attempt {latest_attempt}'
            )
        if latest_job.get('name') and receipt['job_name'] != latest_job['name']:
            raise LedgerError(
                f'receipt job_name {receipt["job_name"]!r} != Jobs API job name {latest_job["name"]!r} '
                f'for cell {cell} attempt {latest_attempt}'
            )

        computed_ev = selected.get('computed_evidence_digest')
        if computed_ev is None:
            raise LedgerError(
                f'cannot recompute evidence digest for cell {cell} attempt {latest_attempt} '
                '(missing sibling evidence files)'
            )
        if computed_ev != receipt['artifact_digest']:
            raise LedgerError(
                f'recomputed evidence digest {computed_ev} != receipt artifact_digest '
                f'{receipt["artifact_digest"]} for cell {cell} attempt {latest_attempt}'
            )

        art_name = receipt_artifact_name(platform, kind, shard_id, run_id, latest_attempt)
        observed_art_name = selected.get('artifact_name')
        if observed_art_name is None and selected.get('path'):
            for part in Path(selected['path']).parts:
                if part.startswith('validation-receipt-'):
                    observed_art_name = part
                    break
        if observed_art_name is not None and observed_art_name != art_name:
            raise LedgerError(
                f'receipt artifact directory {observed_art_name!r} disagrees with expected {art_name!r} '
                f'for cell {cell} attempt {latest_attempt}'
            )
        artifact_id = selected.get('artifact_id')
        api_digest = None

        if artifacts_by_name is not None:
            art_matches = artifacts_by_name.get(art_name, [])
            if len(art_matches) != 1:
                raise LedgerError(
                    f'expected exactly 1 immutable receipt artifact {art_name!r}, found {len(art_matches)}'
                )
            art = art_matches[0]
            if art.get('expired'):
                raise LedgerError(f'receipt artifact {art_name!r} is expired')
            origin = art.get('workflow_run') or {}
            if origin.get('id') != run_id or origin.get('head_sha') != candidate_sha:
                raise LedgerError(f'foreign receipt artifact origin for {art_name!r}')
            api_digest = art.get('digest')
            if not isinstance(api_digest, str) or not DIGEST_RE.fullmatch(api_digest):
                raise LedgerError(f'receipt artifact {art_name!r} missing valid sha256 digest')
            artifact_id = art.get('id')

        # Compare independently hashed downloaded ZIP bytes against the API's advertised digest.
        downloaded_zip_digest = selected.get('downloaded_zip_digest')
        if downloaded_zip_digest is not None and api_digest is not None:
            if downloaded_zip_digest != api_digest:
                raise LedgerError(
                    f'downloaded ZIP digest {downloaded_zip_digest} != API digest {api_digest} for {art_name!r}'
                )

        verified_cells[f'{platform}:{kind}:{shard_id}'] = {
            'platform': platform,
            'kind': kind,
            'shard_id': shard_id,
            'latest_attempt': latest_attempt,
            'job_id': latest_job['id'],
            'job_name': latest_job.get('name'),
            'conclusion': latest_job.get('conclusion'),
            'receipt_path': selected['path'],
            'receipt_artifact_name': art_name,
            'artifact_id': artifact_id,
            'artifact_digest': api_digest or downloaded_zip_digest or receipt['artifact_digest'],
            'evidence_digest': computed_ev,
            'status': 'verified',
        }

    return {
        'schema': LEDGER_VERDICT_SCHEMA,
        'status': 'verified',
        'run_id': run_id,
        'current_attempt': current_attempt,
        'candidate_sha': candidate_sha,
        'plan_sha256': expected_plan_sha,
        'workflow_ref_sha': workflow_ref_sha,
        'harness_digest': harness_digest,
        'cells': verified_cells,
    }


def verify_nobuild_ledger(*, run_id, current_attempt, jobs_by_attempt, candidate_sha, pr):
    """Fail-closed verification for a CI run that exercised the nobuild PR exemption.

    Permitted ONLY when:
    - Live PR metadata explicitly carries the `nobuild` label.
    - Across attempts 1..=current_attempt (normalized by job `run_attempt` and deduped by
      `job['id']`), `resolve` is skipped at its latest attempt, every `lint` and `check` job
      succeeded at its latest attempt, and zero jobs failed, were cancelled, timed out, or
      remain active at their latest attempt.
    """
    _require_pos_int(run_id, 'run_id')
    normalized_jobs = _collect_normalized_jobs(jobs_by_attempt, current_attempt)
    if not isinstance(candidate_sha, str) or not SHA_RE.fullmatch(candidate_sha):
        raise LedgerError(f'invalid candidate_sha: {candidate_sha!r}')
    if not isinstance(pr, dict):
        raise LedgerError('nobuild exemption requires live PR metadata')
    labels = {
        (item['name'] if isinstance(item, dict) else str(item))
        for item in pr.get('labels', [])
    }
    if 'nobuild' not in labels:
        raise LedgerError('nobuild exemption refused: PR does not carry nobuild label')

    latest_by_leaf = {}
    for attempt, job in normalized_jobs:
        name = job.get('name', '')
        if not isinstance(name, str) or not name.strip():
            continue
        leaf = _strip_reusable_prefix(name)
        prev = latest_by_leaf.get(leaf)
        if prev is None or attempt > prev[0]:
            latest_by_leaf[leaf] = (attempt, [job])
        elif attempt == prev[0]:
            prev[1].append(job)

    if 'resolve' not in latest_by_leaf:
        raise LedgerError('nobuild exemption refused: missing resolve job in attempt ledger')
    resolve_attempt, resolve_jobs = latest_by_leaf['resolve']
    if len(resolve_jobs) != 1 or resolve_jobs[0].get('status') != 'completed' or resolve_jobs[0].get('conclusion') != 'skipped':
        raise LedgerError(
            f'nobuild exemption refused: resolve job at attempt {resolve_attempt} must be completed/skipped'
        )

    saw_lint = False
    saw_check = False
    verified_cells = {}
    for leaf, (attempt, jobs) in sorted(latest_by_leaf.items()):
        if len(jobs) != 1:
            raise LedgerError(f'nobuild exemption refused: ambiguous duplicate job {leaf!r} in attempt {attempt}')
        job = jobs[0]
        status = job.get('status')
        concl = job.get('conclusion')
        if status != 'completed' or concl not in ('success', 'skipped'):
            raise LedgerError(
                f'nobuild exemption refused: job {leaf!r} at attempt {attempt} ended {status}/{concl}'
            )
        if leaf == 'lint':
            if concl != 'success':
                raise LedgerError('nobuild exemption refused: lint job did not succeed')
            saw_lint = True
            verified_cells['Linux:lint:0'] = {
                'platform': 'Linux', 'kind': 'lint', 'shard_id': '0',
                'latest_attempt': attempt, 'job_id': job.get('id'),
                'job_name': job.get('name'), 'conclusion': concl, 'status': 'verified',
            }
        elif leaf == 'check' or re.fullmatch(r'check \([^()]+\)', leaf):
            if concl != 'success':
                raise LedgerError(f'nobuild exemption refused: {leaf!r} did not succeed')
            saw_check = True
            verified_cells[f'Linux:{leaf}:0'] = {
                'platform': 'Linux', 'kind': leaf, 'shard_id': '0',
                'latest_attempt': attempt, 'job_id': job.get('id'),
                'job_name': job.get('name'), 'conclusion': concl, 'status': 'verified',
            }

    if not saw_lint or not saw_check:
        raise LedgerError('nobuild exemption refused: both lint and check jobs must succeed')

    return {
        'schema': LEDGER_VERDICT_SCHEMA,
        'status': 'verified',
        'mode': 'nobuild_exemption',
        'run_id': run_id,
        'current_attempt': current_attempt,
        'candidate_sha': candidate_sha,
        'plan_sha256': None,
        'cells': verified_cells,
    }


def discover_run_ids_from_check_runs(check_runs, check_names=PR_REPORT_CHECK_NAMES):
    """Extract workflow run IDs attached to head_sha via check-runs (for pull_request_target)."""
    run_ids = set()
    for check in check_runs or ():
        if not isinstance(check, dict) or check.get('name') not in check_names:
            continue
        for field in ('details_url', 'html_url'):
            url = check.get(field)
            if isinstance(url, str):
                match = RUN_URL_RE.search(url)
                if match:
                    run_ids.add(int(match.group(1)))
                    break
    return sorted(run_ids)


# ---------------------------------------------------------------------------
# Unified Candidate-Generation Fencing & Check Reconciliation (Blocker B4/#11)
# ---------------------------------------------------------------------------

def _parse_iso(ts):
    if not isinstance(ts, str) or not ts:
        return None
    normalized = ts[:-1] + '+00:00' if ts.endswith('Z') else ts
    parsed = dt.datetime.fromisoformat(normalized)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed


def _now_utc(now=None):
    if now is None:
        return dt.datetime.now(dt.timezone.utc)
    if isinstance(now, str):
        return _parse_iso(now)
    if now.tzinfo is None:
        return now.replace(tzinfo=dt.timezone.utc)
    return now


def pr_state_fingerprint(pr):
    """Canonical same-SHA PR metadata fingerprint (detects same-SHA description/label/base-ref edits).

    Tracks base_ref (target branch) rather than volatile base_sha (which advances on every
    unrelated merge to main without triggering CI or PR report). Tracks both the full body and
    the body with the ADR-0270 af-pr-lines block stripped so PR report's own lines refresh does
    not deadlock while post-completion or non-lines edits still invalidate prior runs.
    """
    if pr is None:
        return None
    body = pr.get('body') or ''
    body_core = PR_LINES_BLOCK_RE.sub('', body)
    labels = sorted({
        (item['name'] if isinstance(item, dict) else str(item))
        for item in pr.get('labels', [])
    })
    base_ref = (pr.get('base') or {}).get('ref') if isinstance(pr.get('base'), dict) else pr.get('base_ref')
    return {
        'number': pr.get('number'),
        'base_ref': base_ref,
        'draft': bool(pr.get('draft', False)),
        'body_sha256': hashlib.sha256(body.encode('utf-8')).hexdigest(),
        'body_core_sha256': hashlib.sha256(body_core.encode('utf-8')).hexdigest(),
        'labels_sha256': hashlib.sha256(canonical_json_bytes(labels)).hexdigest(),
    }


def compute_generation_digest(head_sha, workflows_map, pr_state=None):
    payload = {
        'head_sha': head_sha,
        'workflows': {
            name: (
                None
                if info is None
                else {
                    'run_id': info.get('run_id'),
                    'run_attempt': info.get('run_attempt'),
                }
            )
            for name, info in sorted(workflows_map.items())
        },
        'pr_state': pr_state,
    }
    return hashlib.sha256(canonical_json_bytes(payload)).hexdigest()


def build_candidate_snapshot(
    head_sha,
    workflow_runs_by_name,
    *,
    jobs_by_run=None,
    pr=None,
    pr_state=None,
    required_workflows=DEFAULT_REQUIRED_WORKFLOWS,
):
    """Build an authoritative live snapshot across ALL required workflows for head_sha."""
    if not isinstance(head_sha, str) or not SHA_RE.fullmatch(head_sha):
        raise LedgerError(f'invalid head_sha: {head_sha!r}')
    jobs_by_run = jobs_by_run or {}
    effective_pr_state = pr_state if pr_state is not None else pr_state_fingerprint(pr)

    workflows = {}
    activity_times = []
    for name in required_workflows:
        runs = [
            r for r in (workflow_runs_by_name.get(name) or [])
            if r.get('head_sha') == head_sha
        ]
        if not runs:
            workflows[name] = None
            continue

        # Latest run is highest id (GitHub Actions run IDs are strictly monotonic).
        runs_sorted = sorted(runs, key=lambda r: (int(r.get('id', 0)), int(r.get('run_attempt', 1))))
        latest = runs_sorted[-1]
        run_id = int(latest['id'])
        run_attempt = int(latest.get('run_attempt', 1))

        # Check jobs for this run: if a workflow_job exists with a higher attempt than the
        # workflow_run summary reports (rerun lag / missed start event), advance effective_attempt.
        run_jobs = jobs_by_run.get(run_id) or jobs_by_run.get(str(run_id)) or []
        max_job_attempt = max((int(j.get('run_attempt', 0) or 0) for j in run_jobs), default=0)
        effective_attempt = max(run_attempt, max_job_attempt)

        # If a job in effective_attempt is queued or in_progress, effective status is in_progress
        # even if the cached workflow_run object briefly lagged.
        latest_attempt_jobs = [
            j for j in run_jobs if int(j.get('run_attempt', effective_attempt) or effective_attempt) == effective_attempt
        ]
        any_job_active = any(j.get('status') in ('queued', 'in_progress', 'waiting') for j in latest_attempt_jobs)

        status = latest.get('status', 'queued')
        conclusion = latest.get('conclusion')
        if effective_attempt > run_attempt or any_job_active:
            status = 'in_progress'
            conclusion = None

        active_run_ids = [
            int(r['id']) for r in runs_sorted
            if r.get('status') in ('queued', 'in_progress', 'waiting', 'requested')
            or (int(r['id']) == run_id and status != 'completed')
        ]
        overlapping_active = len(active_run_ids) > 1 or any(rid != run_id for rid in active_run_ids)

        ts_candidates = [
            latest.get('updated_at'),
            latest.get('run_started_at'),
            latest.get('created_at'),
            *(j.get('completed_at') or j.get('started_at') or j.get('created_at') for j in latest_attempt_jobs),
        ]
        parsed_ts = [t for t in (_parse_iso(x) for x in ts_candidates) if t is not None]
        last_activity = max(parsed_ts) if parsed_ts else None
        if last_activity is not None:
            activity_times.append(last_activity)

        workflows[name] = {
            'run_id': run_id,
            'run_attempt': effective_attempt,
            'status': status,
            'conclusion': conclusion,
            'html_url': latest.get('html_url'),
            'overlapping_active_runs': overlapping_active,
            'active_run_ids': active_run_ids,
            'last_activity_at': last_activity.isoformat() if last_activity else None,
        }

    gen_digest = compute_generation_digest(head_sha, workflows, effective_pr_state)
    return {
        'head_sha': head_sha,
        'required_workflows': list(required_workflows),
        'workflows': workflows,
        'pr_state': effective_pr_state,
        'generation_digest': gen_digest,
        'last_activity_at': max(activity_times).isoformat() if activity_times else None,
    }


def _hmac_hex(key, payload_bytes):
    key_bytes = key.encode('utf-8') if isinstance(key, str) else bytes(key)
    return hmac.new(key_bytes, payload_bytes, hashlib.sha256).hexdigest()


def encode_generation_marker(state, *, hmac_key=None):
    compact = json.dumps(state, sort_keys=True, separators=(',', ':'))
    if hmac_key:
        mac = _hmac_hex(hmac_key, compact.encode('utf-8'))
        return f'{GENERATION_MARKER_PREFIX}{compact}{GENERATION_HMAC_INFIX}{mac}{GENERATION_MARKER_SUFFIX}'
    return f'{GENERATION_MARKER_PREFIX}{compact}{GENERATION_MARKER_SUFFIX}'


def decode_generation_marker(text, *, hmac_key=None):
    if not isinstance(text, str):
        return None
    start = text.find(GENERATION_MARKER_PREFIX)
    if start < 0:
        return None
    body_start = start + len(GENERATION_MARKER_PREFIX)
    end = text.find(GENERATION_MARKER_SUFFIX, body_start)
    if end < 0:
        return None
    raw_body = text[body_start:end]
    mac_value = None
    if GENERATION_HMAC_INFIX in raw_body:
        json_part, mac_value = raw_body.rsplit(GENERATION_HMAC_INFIX, 1)
    else:
        json_part = raw_body
    if hmac_key:
        if not mac_value or not HEX64_RE.fullmatch(mac_value):
            raise LedgerError('candidate generation marker missing valid HMAC signature')
        expected_mac = _hmac_hex(hmac_key, json_part.encode('utf-8'))
        if not hmac.compare_digest(mac_value, expected_mac):
            raise LedgerError('candidate generation marker failed HMAC authentication')
    try:
        parsed = json.loads(json_part)
    except json.JSONDecodeError as error:
        raise LedgerError(f'corrupt candidate generation marker: {error}') from error
    if not isinstance(parsed, dict) or parsed.get('schema') != CANDIDATE_GENERATION_SCHEMA:
        raise LedgerError('unsupported candidate generation state schema')
    return parsed


def _is_regressive_snapshot(current_state, live_snapshot):
    """Return True if live_snapshot moves backward in (run_id, run_attempt) for any workflow."""
    cur_wf = current_state.get('workflows') or {}
    live_wf = live_snapshot.get('workflows') or {}
    any_lower = False
    any_higher = False
    for name in set(cur_wf) | set(live_wf):
        cur = cur_wf.get(name)
        live = live_wf.get(name)
        if cur is None and live is not None:
            any_higher = True
            continue
        if cur is not None and live is None:
            any_lower = True
            continue
        if cur is None and live is None:
            continue
        cur_pair = (int(cur['run_id']), int(cur['run_attempt']))
        live_pair = (int(live['run_id']), int(live['run_attempt']))
        if live_pair < cur_pair:
            any_lower = True
        elif live_pair > cur_pair:
            any_higher = True
    return any_lower


def reconcile_candidate(
    current_state,
    live_snapshot,
    *,
    trigger_event=None,
    ledger_verdict=None,
    ledger_error=None,
    ledger_transient_error=None,
    now=None,
    heartbeat_ttl_seconds=DEFAULT_HEARTBEAT_TTL_SECONDS,
):
    """Compute the authoritative fenced verdict transition for a candidate head_sha.

    Enforces:
    - Single monotonic candidate_generation covering all required workflows + same-SHA PR metadata
    - Immediate invalidation to in_progress on any new run, rerun, overlapping run, or same-SHA PR edit
    - Strict rejection of stale older-generation completions
    - Immediate terminal closure on cancelled/failed/timed_out runs or expired heartbeat leases
    - Verification of the independent attempt ledger before emitting success
    """
    now_dt = _now_utc(now)
    head_sha = live_snapshot['head_sha']
    if current_state is not None and current_state.get('head_sha') != head_sha:
        raise LedgerError(
            f'candidate state head_sha {current_state.get("head_sha")!r} != snapshot {head_sha!r}'
        )

    # 1. Fence stale trigger events before mutating state.
    if trigger_event:
        trig_gen = trigger_event.get('candidate_generation')
        if (
            trig_gen is not None
            and current_state is not None
            and int(trig_gen) < int(current_state['candidate_generation'])
        ):
            return {
                'schema': RECONCILE_RESULT_SCHEMA,
                'action': 'reject_stale',
                'reason': 'stale_candidate_generation',
                'head_sha': head_sha,
                'state': current_state,
                'diagnostics': [
                    f'rejected trigger generation {trig_gen} < current {current_state["candidate_generation"]}'
                ],
            }

        trig_wf = trigger_event.get('workflow')
        trig_run_id = trigger_event.get('run_id')
        trig_attempt = trigger_event.get('run_attempt')
        if trig_wf and trig_run_id is not None:
            live_wf = (live_snapshot.get('workflows') or {}).get(trig_wf)
            cur_wf = ((current_state or {}).get('workflows') or {}).get(trig_wf)
            trig_pair = (int(trig_run_id), int(trig_attempt or 1))
            if live_wf is not None:
                live_pair = (int(live_wf['run_id']), int(live_wf['run_attempt']))
                if trig_pair < live_pair:
                    return {
                        'schema': RECONCILE_RESULT_SCHEMA,
                        'action': 'reject_stale',
                        'reason': 'stale_workflow_run_or_attempt',
                        'head_sha': head_sha,
                        'state': current_state,
                        'diagnostics': [
                            f'rejected late event for {trig_wf} {trig_pair} < live {live_pair}'
                        ],
                    }
            if cur_wf is not None:
                cur_pair = (int(cur_wf['run_id']), int(cur_wf['run_attempt']))
                if trig_pair < cur_pair:
                    return {
                        'schema': RECONCILE_RESULT_SCHEMA,
                        'action': 'reject_stale',
                        'reason': 'stale_workflow_run_or_attempt',
                        'head_sha': head_sha,
                        'state': current_state,
                        'diagnostics': [
                            f'rejected late event for {trig_wf} {trig_pair} < state {cur_pair}'
                        ],
                    }

    if current_state is not None and _is_regressive_snapshot(current_state, live_snapshot):
        return {
            'schema': RECONCILE_RESULT_SCHEMA,
            'action': 'reject_stale',
            'reason': 'regressive_snapshot',
            'head_sha': head_sha,
            'state': current_state,
            'diagnostics': ['live snapshot regressed behind recorded workflow run/attempt'],
        }

    # 2. Compute monotonic candidate_generation.
    if current_state is None:
        generation = 1
        generation_advanced = True
    elif live_snapshot['generation_digest'] != current_state['generation_digest']:
        generation = int(current_state['candidate_generation']) + 1
        generation_advanced = True
    else:
        generation = int(current_state['candidate_generation'])
        generation_advanced = False

    # If a trigger explicitly carried a stale PR state while live PR state already changed,
    # OR if live PR metadata changed relative to current_state without the affected required
    # workflows advancing to a newer (run_id, run_attempt), never publish success on stale runs.
    trigger_pr_stale = (
        trigger_event is not None
        and trigger_event.get('pr_state') is not None
        and trigger_event.get('pr_state') != live_snapshot.get('pr_state')
    )
    # Track workflows that must advance strictly past a prior (run_id, run_attempt)
    # after a same-SHA PR edit so subsequent sweeps never prematurely accept pre-edit runs.
    awaiting_workflows = {}
    if current_state is not None and isinstance(current_state.get('awaiting_workflows'), dict):
        for wf_name, floor in current_state['awaiting_workflows'].items():
            if wf_name not in live_snapshot['required_workflows']:
                continue
            live_w = (live_snapshot.get('workflows') or {}).get(wf_name)
            floor_pair = (int(floor['run_id']), int(floor['run_attempt'])) if floor is not None else None
            if live_w is None:
                awaiting_workflows[wf_name] = floor
            elif floor_pair is not None and (int(live_w['run_id']), int(live_w['run_attempt'])) <= floor_pair:
                awaiting_workflows[wf_name] = floor

    if (
        current_state is not None
        and current_state.get('pr_state') is not None
        and live_snapshot.get('pr_state') is not None
        and current_state.get('pr_state') != live_snapshot.get('pr_state')
    ):
        old_pr = current_state['pr_state']
        new_pr = live_snapshot['pr_state']
        cur_wfs = current_state.get('workflows') or {}
        live_wfs = live_snapshot.get('workflows') or {}

        def _require_advance(wf_name):
            if wf_name not in live_snapshot['required_workflows']:
                return
            old_w = cur_wfs.get(wf_name)
            new_w = live_wfs.get(wf_name)
            if old_w is None:
                if new_w is None:
                    awaiting_workflows[wf_name] = None
                return
            old_pair = (int(old_w['run_id']), int(old_w['run_attempt']))
            if new_w is None or (int(new_w['run_id']), int(new_w['run_attempt'])) <= old_pair:
                awaiting_workflows[wf_name] = {'run_id': old_pair[0], 'run_attempt': old_pair[1]}

        body_core_changed = old_pr.get('body_core_sha256') != new_pr.get('body_core_sha256')
        body_changed = old_pr.get('body_sha256') != new_pr.get('body_sha256')
        if body_core_changed:
            _require_advance('PR report')
        elif body_changed:
            # Only the ADR-0270 af-pr-lines block changed. PR report itself refreshes this block
            # with GITHUB_TOKEN while in_progress (which does not trigger a new PR report run).
            # Require a newer PR report run if the previous run had already completed or if the
            # same run did not just finish cleanly.
            old_pr_wf = cur_wfs.get('PR report')
            new_pr_wf = live_wfs.get('PR report')
            self_refreshed = (
                old_pr_wf is not None
                and new_pr_wf is not None
                and old_pr_wf.get('status') != 'completed'
                and (int(old_pr_wf['run_id']), int(old_pr_wf['run_attempt']))
                == (int(new_pr_wf['run_id']), int(new_pr_wf['run_attempt']))
                and (
                    new_pr_wf.get('status') != 'completed'
                    or new_pr_wf.get('conclusion') == 'success'
                )
            )
            if not self_refreshed:
                _require_advance('PR report')
        if old_pr.get('labels_sha256') != new_pr.get('labels_sha256'):
            # pr-report.yml does not trigger on labeled/unlabeled; only CI depends on labels.
            _require_advance('CI')
        if (
            old_pr.get('base_ref') != new_pr.get('base_ref')
            or old_pr.get('draft') != new_pr.get('draft')
        ):
            _require_advance('CI')
            _require_advance('PR report')

    same_sha_pr_edited_unverified = bool(awaiting_workflows)

    diagnostics = []
    workflows = live_snapshot['workflows']
    required = live_snapshot['required_workflows']

    missing_wf = [name for name in required if workflows.get(name) is None]
    failed_wf = []
    cancelled_wf = []
    timed_out_wf = []
    active_wf = []
    overlapping_wf = []

    for name in required:
        info = workflows.get(name)
        if info is None:
            continue
        url = f' ({info["html_url"]})' if info.get('html_url') else ''
        if info.get('overlapping_active_runs'):
            overlapping_wf.append(name)
            diagnostics.append(f'{name}: overlapping active runs {info.get("active_run_ids")}{url}')
        if info['status'] != 'completed':
            active_wf.append(name)
            diagnostics.append(
                f'{name}: run {info["run_id"]} attempt {info["run_attempt"]} is {info["status"]}{url}'
            )
            continue
        concl = info.get('conclusion')
        if concl == 'success':
            continue
        if concl == 'cancelled':
            cancelled_wf.append(name)
        elif concl == 'timed_out':
            timed_out_wf.append(name)
        else:
            failed_wf.append(name)
        diagnostics.append(
            f'{name}: run {info["run_id"]} attempt {info["run_attempt"]} ended {concl}{url}'
        )

    # Check heartbeat lease expiry for in-flight/missing runs (orphan recovery).
    heartbeat_expired = False
    ref_time = _parse_iso(live_snapshot.get('last_activity_at'))
    if ref_time is None and current_state is not None:
        ref_time = _parse_iso(current_state.get('heartbeat_at'))
    if (active_wf or missing_wf) and ref_time is not None:
        age = (now_dt - ref_time).total_seconds()
        if age > heartbeat_ttl_seconds:
            heartbeat_expired = True
            diagnostics.append(
                f'heartbeat lease expired ({int(age)}s > {heartbeat_ttl_seconds}s) for orphaned run'
            )

    # 3. Determine verdict status & conclusion.
    if failed_wf or timed_out_wf or cancelled_wf:
        verdict_status = 'completed'
        if failed_wf:
            verdict_conclusion = 'failure'
            reason = 'required_workflow_failed'
        elif timed_out_wf:
            verdict_conclusion = 'timed_out'
            reason = 'required_workflow_timed_out'
        else:
            verdict_conclusion = 'cancelled'
            reason = 'required_workflow_cancelled'
    elif heartbeat_expired:
        verdict_status = 'completed'
        verdict_conclusion = 'failure'
        reason = 'heartbeat_lease_expired'
    elif trigger_pr_stale or same_sha_pr_edited_unverified:
        verdict_status = 'in_progress'
        verdict_conclusion = None
        reason = 'same_sha_pr_edited'
        diagnostics.append('same-SHA PR metadata changed without newer required workflow run; prior verdict invalidated')
    elif active_wf or missing_wf or overlapping_wf:
        verdict_status = 'in_progress'
        verdict_conclusion = None
        if overlapping_wf:
            reason = 'overlapping_runs_active'
        elif missing_wf:
            reason = 'awaiting_required_workflows'
            diagnostics.append(f'awaiting required workflows: {missing_wf}')
        else:
            reason = 'generation_in_progress'
    else:
        # All required workflows completed with conclusion == 'success' and no overlaps.
        # Defer on transient API errors so valid runs never get false terminal failures;
        # otherwise require a verified independent attempt ledger for CI.
        ci_info = workflows.get('CI')
        if ledger_transient_error:
            verdict_status = 'in_progress'
            verdict_conclusion = None
            reason = 'transient_verification_error'
            diagnostics.append(
                f'deferred ledger verification after transient API error: {ledger_transient_error}'
            )
        else:
            ledger_ok = (
                isinstance(ledger_verdict, dict)
                and ledger_verdict.get('schema') == LEDGER_VERDICT_SCHEMA
                and ledger_verdict.get('status') == 'verified'
                and ledger_verdict.get('candidate_sha') == head_sha
                and (
                    ci_info is None
                    or (
                        ledger_verdict.get('run_id') == ci_info['run_id']
                        and ledger_verdict.get('current_attempt') == ci_info['run_attempt']
                    )
                )
            )
            if not ledger_ok:
                verdict_status = 'completed'
                verdict_conclusion = 'failure'
                reason = 'attempt_ledger_unverified'
                detail = f': {ledger_error}' if ledger_error else ''
                diagnostics.append(
                    f'attempt ledger verification missing or failed for latest CI attempt{detail}'
                )
            else:
                verdict_status = 'completed'
                verdict_conclusion = 'success'
                reason = 'verified'

    # If the prior state was completed/success and generation advanced to in_progress, note invalidation.
    invalidated_prior_success = bool(
        current_state is not None
        and current_state.get('verdict_conclusion') == 'success'
        and verdict_conclusion != 'success'
    )

    ci_verified = (
        verdict_status == 'completed'
        and verdict_conclusion == 'success'
        and isinstance(ledger_verdict, dict)
    )
    new_state = {
        'schema': CANDIDATE_GENERATION_SCHEMA,
        'head_sha': head_sha,
        'candidate_generation': generation,
        'generation_digest': live_snapshot['generation_digest'],
        'workflows': {
            name: (
                None
                if workflows.get(name) is None
                else {
                    'run_id': workflows[name]['run_id'],
                    'run_attempt': workflows[name]['run_attempt'],
                    'status': workflows[name]['status'],
                    'conclusion': workflows[name]['conclusion'],
                }
            )
            for name in required
        },
        'pr_state': live_snapshot['pr_state'],
        'awaiting_workflows': awaiting_workflows,
        'verdict_status': verdict_status,
        'verdict_conclusion': verdict_conclusion,
        'reason': reason,
        'verified_ledger_run_id': ledger_verdict.get('run_id') if ci_verified else None,
        'verified_ledger_attempt': ledger_verdict.get('current_attempt') if ci_verified else None,
        'heartbeat_at': live_snapshot.get('last_activity_at') or now_dt.isoformat(),
    }

    return {
        'schema': RECONCILE_RESULT_SCHEMA,
        'action': 'publish',
        'reason': reason,
        'head_sha': head_sha,
        'generation_advanced': generation_advanced,
        'invalidated_prior_success': invalidated_prior_success,
        'state': new_state,
        'diagnostics': diagnostics,
    }


def publish_verdict_with_recheck(
    proposed_result,
    *,
    fetch_current_state,
    fetch_live_snapshot,
    publish_fn,
    ledger_verdict=None,
    now=None,
    heartbeat_ttl_seconds=DEFAULT_HEARTBEAT_TTL_SECONDS,
):
    """Recheck live candidate generation and merge admission immediately before publishing success.

    Prevents a late completion of an older generation from overwriting a newer generation
    that started between ledger verification and check-run publication.
    """
    if proposed_result['action'] != 'publish':
        return proposed_result

    proposed_state = proposed_result['state']
    if proposed_state['verdict_conclusion'] == 'success':
        latest_state = fetch_current_state()
        latest_snapshot = fetch_live_snapshot()
        if (
            latest_state is not None
            and int(latest_state['candidate_generation']) > int(proposed_state['candidate_generation'])
        ) or latest_snapshot['generation_digest'] != proposed_state['generation_digest']:
            # Generation moved while we were preparing to publish success: abort success and
            # publish an invalidated in_progress update for the newer generation!
            refreshed = reconcile_candidate(
                latest_state or proposed_state,
                latest_snapshot,
                now=now,
                heartbeat_ttl_seconds=heartbeat_ttl_seconds,
            )
            if refreshed['action'] != 'publish':
                return {**refreshed, 'action': 'aborted_stale_success_publish', 'reason': 'generation_changed_before_publish'}
            rs = dict(refreshed['state'])
            if rs['verdict_conclusion'] == 'success' or rs.get('reason') == 'attempt_ledger_unverified':
                rs['verdict_status'] = 'in_progress'
                rs['verdict_conclusion'] = None
                rs['reason'] = 'generation_changed_before_publish'
                refreshed = {**refreshed, 'state': rs, 'reason': 'generation_changed_before_publish'}
            publish_fn(refreshed['state'], refreshed['diagnostics'])
            return {
                **refreshed,
                'action': 'aborted_stale_success_publish',
                'reason': 'generation_changed_before_publish',
            }
        if ledger_verdict is not None:
            check_merge_admission(proposed_state, latest_snapshot, ledger_verdict)

    publish_fn(proposed_state, proposed_result['diagnostics'])
    return proposed_result


def check_merge_admission(current_state, live_snapshot, ledger_verdict):
    """Fail-closed merge-admission gate verifying current generation and ledger evidence."""
    if not isinstance(current_state, dict) or current_state.get('schema') != CANDIDATE_GENERATION_SCHEMA:
        raise LedgerError('merge admission refused: missing canonical candidate generation state')
    if current_state.get('head_sha') != live_snapshot.get('head_sha'):
        raise LedgerError('merge admission refused: candidate state head_sha differs from live SHA')
    if (
        current_state.get('verdict_status') != 'completed'
        or current_state.get('verdict_conclusion') != 'success'
    ):
        raise LedgerError(
            f'merge admission refused: verdict is {current_state.get("verdict_status")}/'
            f'{current_state.get("verdict_conclusion")}'
        )
    if current_state.get('awaiting_workflows'):
        raise LedgerError(
            f'merge admission refused: awaiting newer workflow runs after same-SHA PR edit: '
            f'{sorted(current_state["awaiting_workflows"])}'
        )
    if current_state.get('generation_digest') != live_snapshot.get('generation_digest'):
        raise LedgerError(
            'merge admission refused: live candidate generation differs from verified verdict '
            '(rerun, new run, or same-SHA PR edit detected)'
        )
    for name in live_snapshot.get('required_workflows', ()):
        info = (live_snapshot.get('workflows') or {}).get(name)
        if (
            info is None
            or info.get('status') != 'completed'
            or info.get('conclusion') != 'success'
            or info.get('overlapping_active_runs')
        ):
            raise LedgerError(f'merge admission refused: required workflow {name!r} is not cleanly green')
    ci_info = (live_snapshot.get('workflows') or {}).get('CI')
    if (
        not isinstance(ledger_verdict, dict)
        or ledger_verdict.get('schema') != LEDGER_VERDICT_SCHEMA
        or ledger_verdict.get('status') != 'verified'
        or ledger_verdict.get('candidate_sha') != live_snapshot['head_sha']
        or (
            ci_info is not None
            and (
                ledger_verdict.get('run_id') != ci_info['run_id']
                or ledger_verdict.get('current_attempt') != ci_info['run_attempt']
            )
        )
    ):
        raise LedgerError('merge admission refused: attempt ledger verdict missing or stale')
    return {
        'admitted': True,
        'head_sha': live_snapshot['head_sha'],
        'candidate_generation': current_state['candidate_generation'],
        'generation_digest': current_state['generation_digest'],
    }


# ---------------------------------------------------------------------------
# GitHub API & Offline Fixture Adapters
# ---------------------------------------------------------------------------

def _fold_repo_path(path):
    if not isinstance(path, str) or not path.strip():
        raise LedgerError(f'invalid repository path: {path!r}')
    norm = path.replace('\\', '/').lstrip('/')
    while norm.startswith('./'):
        norm = norm[2:]
    return unicodedata.normalize('NFD', unicodedata.normalize('NFD', norm).casefold())


def is_protected_validation_path(path):
    """Return True if path controls CI workflows, test selection, ledger/gate logic, or the protected harness."""
    folded = _fold_repo_path(path)
    parts = [part for part in folded.split('/') if part]
    if not parts or '..' in parts:
        return True
    if any(folded.startswith(prefix) for prefix in PROTECTED_VALIDATION_PREFIXES):
        return True
    if folded in PROTECTED_VALIDATION_FILES:
        return True
    if parts[-1] in PROTECTED_VALIDATION_BASENAMES:
        return True
    if '.cargo' in parts[:-1]:
        return True
    return False


def require_reconciler_trust_config(*, hmac_key=None, trusted_app_slug=None, trusted_app_id=None):
    """Fail closed unless a dedicated publisher identity and HMAC state key are configured."""
    if not isinstance(hmac_key, str) or not hmac_key.strip():
        raise LedgerError(
            'reconciler requires secrets.AF_RECONCILER_STATE_KEY (--state-hmac-key locally) '
            'to authenticate ci / gate-verdict state markers'
        )
    has_slug = isinstance(trusted_app_slug, str) and bool(trusted_app_slug.strip())
    has_id = trusted_app_id is not None
    if not has_slug and not has_id:
        raise LedgerError(
            'reconciler requires a dedicated publisher identity '
            '(vars.AF_RECONCILER_APP_SLUG or vars.AF_RECONCILER_APP_ID; '
            '--trusted-app-slug or --trusted-app-id locally)'
        )
    if has_slug and trusted_app_slug.strip().lower() == GITHUB_ACTIONS_APP_SLUG:
        raise LedgerError(
            'reconciler publisher identity must be a dedicated GitHub App, never github-actions'
        )
    if has_id:
        _require_pos_int(trusted_app_id, 'trusted_app_id')
        if trusted_app_id == GITHUB_ACTIONS_APP_ID:
            raise LedgerError(
                'reconciler publisher identity must be a dedicated GitHub App, never github-actions'
            )


def _is_trusted_check_run(check, *, trusted_app_slug=None, trusted_app_id=None):
    if not isinstance(check, dict) or check.get('name') != CANONICAL_CHECK_NAME:
        return False
    if trusted_app_slug is None and trusted_app_id is None:
        return False
    app = check.get('app') if isinstance(check.get('app'), dict) else {}
    if trusted_app_id is not None and app.get('id') != trusted_app_id:
        return False
    if trusted_app_slug is not None and app.get('slug') != trusted_app_slug:
        return False
    return True


def _safe_extract_tar_gz(tar_bytes, dest_dir, *, max_total_bytes=MAX_COMMIT_TARBALL_BYTES):
    """Safely extract a GitHub commit tarball without symlinks, hardlinks, or traversal."""
    if len(tar_bytes) > max_total_bytes:
        raise LedgerError(f'commit tarball exceeds {max_total_bytes} bytes')
    out = Path(dest_dir)
    out.mkdir(parents=True, exist_ok=True)
    total = 0
    top_dirs = set()
    try:
        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode='r:gz') as tf:
            for member in tf.getmembers():
                name = member.name
                if name.startswith('/') or '\\' in name or '..' in Path(name).parts:
                    raise LedgerError(f'unsafe tarball member path: {name!r}')
                if member.issym() or member.islnk():
                    raise LedgerError(f'refusing link in commit tarball: {name!r}')
                if member.isdir():
                    parts = Path(name).parts
                    if parts:
                        top_dirs.add(parts[0])
                    (out / name).mkdir(parents=True, exist_ok=True)
                    continue
                if not member.isfile():
                    raise LedgerError(f'refusing special file in commit tarball: {name!r}')
                total += member.size
                if total > max_total_bytes:
                    raise LedgerError(f'commit tarball extracted size exceeds {max_total_bytes} bytes')
                parts = Path(name).parts
                if parts:
                    top_dirs.add(parts[0])
                target = out / name
                target.parent.mkdir(parents=True, exist_ok=True)
                src = tf.extractfile(member)
                if src is None:
                    raise LedgerError(f'unreadable tarball member: {name!r}')
                target.write_bytes(src.read())
    except tarfile.TarError as error:
        raise LedgerError(f'corrupt commit tarball: {error}') from error
    if len(top_dirs) != 1:
        raise LedgerError(f'unexpected commit tarball top-level directories: {sorted(top_dirs)}')
    return out / next(iter(top_dirs))


class GhApiClient:
    """Thin wrapper over `gh api` for hosted GitHub Actions execution."""

    def __init__(self, repo, *, timeout=60):
        self.repo = repo
        self.timeout = timeout

    def _gh_json(self, endpoint, *, method='GET', payload=None):
        cmd = ['gh', 'api', '--method', method, f'repos/{self.repo}/{endpoint}']
        stdin_data = None
        if payload is not None:
            cmd.extend(['--input', '-'])
            stdin_data = json.dumps(payload).encode('utf-8')
        try:
            result = subprocess.run(cmd, input=stdin_data, capture_output=True, timeout=self.timeout)
        except (subprocess.SubprocessError, OSError) as error:
            raise TransientApiError(f'gh api {method} {endpoint} transport failure: {error}') from error
        if result.returncode != 0:
            raise TransientApiError(
                f'gh api {method} {endpoint} failed: {result.stderr.decode("utf-8", "replace").strip()}'
            )
        try:
            return json.loads(result.stdout.decode('utf-8'))
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise TransientApiError(f'malformed JSON from gh api {endpoint}: {error}') from error

    def _pages(self, endpoint, key, *, max_pages=20):
        sep = '&' if '?' in endpoint else '?'
        items = []
        total = None
        for page in range(1, max_pages + 1):
            data = self._gh_json(f'{endpoint}{sep}per_page=100&page={page}')
            batch = data.get(key)
            if not isinstance(batch, list):
                raise TransientApiError(f'unexpected GitHub API response shape for {endpoint}')
            if total is None and isinstance(data.get('total_count'), int):
                total = data['total_count']
            items.extend(batch)
            if len(batch) < 100 or (total is not None and len(items) >= total):
                break
        if total is not None and len(items) != total:
            raise TransientApiError(
                f'incomplete pagination for {endpoint}: got {len(items)}, total_count={total}'
            )
        return items

    def _pages_list(self, endpoint, *, max_pages=20):
        sep = '&' if '?' in endpoint else '?'
        items = []
        for page in range(1, max_pages + 1):
            batch = self._gh_json(f'{endpoint}{sep}per_page=100&page={page}')
            if not isinstance(batch, list):
                raise TransientApiError(f'unexpected list response shape for {endpoint}')
            items.extend(batch)
            if len(batch) < 100:
                return items
        raise TransientApiError(f'pagination exceeded {max_pages} pages for {endpoint}')

    def list_attempt_jobs(self, run_id, attempt):
        return self._pages(f'actions/runs/{run_id}/attempts/{attempt}/jobs', 'jobs')

    def list_all_attempt_jobs(self, run_id, current_attempt):
        return {
            attempt: self.list_attempt_jobs(run_id, attempt)
            for attempt in range(1, current_attempt + 1)
        }

    def list_run_artifacts(self, run_id):
        return self._pages(f'actions/runs/{run_id}/artifacts', 'artifacts')

    def download_artifact_zip(self, artifact_id):
        try:
            result = subprocess.run(
                ['gh', 'api', f'repos/{self.repo}/actions/artifacts/{artifact_id}/zip'],
                capture_output=True,
                timeout=self.timeout,
            )
        except (subprocess.SubprocessError, OSError) as error:
            raise TransientApiError(f'artifact {artifact_id} download transport failure: {error}') from error
        if result.returncode != 0:
            raise TransientApiError(
                f'failed downloading artifact {artifact_id}: {result.stderr.decode("utf-8", "replace").strip()}'
            )
        return result.stdout

    def download_commit_tarball(self, commit_sha):
        try:
            result = subprocess.run(
                ['gh', 'api', f'repos/{self.repo}/tarball/{commit_sha}'],
                capture_output=True,
                timeout=max(self.timeout, 120),
            )
        except (subprocess.SubprocessError, OSError) as error:
            raise TransientApiError(f'commit tarball {commit_sha} download failed: {error}') from error
        if result.returncode != 0:
            raise TransientApiError(
                f'failed downloading tarball for {commit_sha}: '
                f'{result.stderr.decode("utf-8", "replace").strip()}'
            )
        return result.stdout

    def get_commit(self, sha):
        return self._gh_json(f'commits/{sha}')

    def compare_commits(self, base_sha, head_sha):
        return self._gh_json(f'compare/{base_sha}...{head_sha}')

    def get_commit_harness_digest(self, commit_sha):
        try:
            head_proc = subprocess.run(
                ['git', '-C', str(ROOT), 'rev-parse', 'HEAD'],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if head_proc.returncode == 0 and head_proc.stdout.strip() == commit_sha:
                return compute_harness_digest(ROOT)
        except (subprocess.SubprocessError, OSError):
            pass
        tar_bytes = self.download_commit_tarball(commit_sha)
        with tempfile.TemporaryDirectory(prefix='af-harness-commit-') as tmp:
            extracted = _safe_extract_tar_gz(tar_bytes, tmp)
            return compute_harness_digest(extracted)

    def list_workflows(self):
        return self._pages('actions/workflows', 'workflows')

    def list_workflow_runs(self, workflow_id_or_file, head_sha):
        return self._pages(f'actions/workflows/{workflow_id_or_file}/runs?head_sha={head_sha}', 'workflow_runs')

    def get_workflow_run(self, run_id):
        return self._gh_json(f'actions/runs/{run_id}')

    def list_run_jobs(self, run_id):
        return self._pages(f'actions/runs/{run_id}/jobs', 'jobs')

    def list_check_runs(self, head_sha, check_name=None):
        query = f'?check_name={urllib.parse.quote(check_name, safe="")}' if check_name else ''
        return self._pages(f'commits/{head_sha}/check-runs{query}', 'check_runs')

    def list_pull_requests_for_commit(self, head_sha):
        return self._pages_list(f'commits/{head_sha}/pulls')

    def list_open_pull_requests(self):
        return self._pages_list('pulls?state=open')

    def list_pull_request_files(self, pr_number):
        _require_pos_int(pr_number, 'pr_number')
        return self._pages_list(f'pulls/{pr_number}/files', max_pages=30)

    def publish_check_run(
        self,
        head_sha,
        state,
        diagnostics,
        *,
        hmac_key=None,
        trusted_app_slug=None,
        trusted_app_id=None,
    ):
        require_reconciler_trust_config(
            hmac_key=hmac_key,
            trusted_app_slug=trusted_app_slug,
            trusted_app_id=trusted_app_id,
        )
        marker = encode_generation_marker(state, hmac_key=hmac_key)
        summary_lines = [
            f'Candidate generation: `{state["candidate_generation"]}`',
            f'Generation digest: `{state["generation_digest"]}`',
            f'Reason: `{state["reason"]}`',
        ]
        if diagnostics:
            summary_lines.append('')
            summary_lines.extend(f'- {line}' for line in diagnostics)
        text = '\n'.join(summary_lines) + '\n\n' + marker
        payload = {
            'name': CANONICAL_CHECK_NAME,
            'head_sha': head_sha,
            'status': state['verdict_status'],
            'external_id': f'{head_sha}:{state["candidate_generation"]}:{state["generation_digest"][:16]}',
            'output': {
                'title': f'ci / gate-verdict (gen {state["candidate_generation"]}): {state["reason"]}',
                'summary': text,
            },
        }
        if state['verdict_status'] == 'completed':
            payload['conclusion'] = state['verdict_conclusion']
            payload['completed_at'] = dt.datetime.now(dt.timezone.utc).isoformat()
        existing = [
            c for c in self.list_check_runs(head_sha)
            if _is_trusted_check_run(
                c, trusted_app_slug=trusted_app_slug, trusted_app_id=trusted_app_id,
            )
        ]
        if existing:
            latest = max(existing, key=lambda c: int(c.get('id', 0)))
            latest_summary = (latest.get('output') or {}).get('summary') or ''
            try:
                recorded = decode_generation_marker(latest_summary, hmac_key=hmac_key)
            except LedgerError:
                recorded = None
            if latest.get('status') != 'completed':
                if not hmac_key or not latest_summary.strip() or recorded is not None:
                    return self._gh_json(f'check-runs/{latest["id"]}', method='PATCH', payload=payload)
            else:
                # GitHub Checks API rejects PATCHing a completed check run back to in_progress.
                # Skip redundant writes if the completed check already records this exact state;
                # otherwise POST a fresh check run so GitHub evaluates the newer generation.
                if (
                    recorded is not None
                    and recorded.get('candidate_generation') == state['candidate_generation']
                    and recorded.get('generation_digest') == state['generation_digest']
                    and recorded.get('verdict_status') == state['verdict_status']
                    and recorded.get('verdict_conclusion') == state['verdict_conclusion']
                    and recorded.get('reason') == state['reason']
                ):
                    return latest
        return self._gh_json('check-runs', method='POST', payload=payload)


class FixtureApiClient:
    """Offline fixture adapter implementing the same read interface as GhApiClient."""

    def __init__(self, data):
        self.data = data

    def list_attempt_jobs(self, run_id, attempt):
        all_jobs = self.list_all_attempt_jobs(run_id, attempt)
        if attempt not in all_jobs:
            raise LedgerError(f'fixture missing jobs for attempt {attempt}')
        return all_jobs[attempt]

    def list_all_attempt_jobs(self, run_id, current_attempt):
        runs = self.data.get('jobs_by_attempt') or {}
        if str(run_id) in runs:
            return {int(k): v for k, v in runs[str(run_id)].items()}
        return {int(k): v for k, v in runs.items()}

    def list_run_artifacts(self, run_id):
        artifacts = self.data.get('artifacts') or []
        if isinstance(artifacts, dict):
            return artifacts.get(str(run_id), [])
        return artifacts

    def download_artifact_zip(self, artifact_id):
        zips = self.data.get('artifact_zips') or {}
        raw = zips.get(str(artifact_id))
        if raw is None:
            raise LedgerError(f'fixture missing ZIP for artifact_id={artifact_id}')
        if isinstance(raw, (bytes, bytearray)):
            return bytes(raw)
        return Path(raw).read_bytes()

    def get_commit(self, sha):
        commits = self.data.get('commits') or {}
        if sha in commits:
            return commits[sha]
        raise LedgerError(f'fixture missing commit {sha}')

    def compare_commits(self, base_sha, head_sha):
        comparisons = self.data.get('comparisons') or {}
        key = f'{base_sha}...{head_sha}'
        if key in comparisons:
            return comparisons[key]
        raise LedgerError(f'fixture missing comparison {key}')

    def get_commit_harness_digest(self, commit_sha):
        digests = self.data.get('harness_digests') or {}
        if isinstance(digests, dict) and commit_sha in digests:
            return digests[commit_sha]
        if self.data.get('harness_digest'):
            return self.data['harness_digest']
        raise LedgerError(f'fixture missing harness_digest for {commit_sha}')

    def list_workflows(self):
        return self.data.get('workflows') or []

    def list_workflow_runs(self, workflow_id_or_file, head_sha):
        by_wf = self.data.get('workflow_runs') or {}
        return list(by_wf.get(str(workflow_id_or_file), []))

    def get_workflow_run(self, run_id):
        runs = self.data.get('runs') or {}
        if str(run_id) in runs:
            return runs[str(run_id)]
        raise LedgerError(f'fixture missing workflow run {run_id}')

    def list_run_jobs(self, run_id):
        jobs = self.data.get('run_jobs') or {}
        return list(jobs.get(str(run_id), []))

    def list_check_runs(self, head_sha, check_name=None):
        checks = list((self.data.get('check_runs') or {}).get(head_sha, self.data.get('check_runs_list', [])))
        if check_name:
            checks = [c for c in checks if c.get('name') == check_name]
        return checks

    def list_pull_requests_for_commit(self, head_sha):
        by_sha = self.data.get('pull_requests_by_sha') or {}
        return list(by_sha.get(head_sha, self.data.get('pull_requests', [])))

    def list_pull_request_files(self, pr_number):
        by_pr = self.data.get('pull_request_files') or {}
        if str(pr_number) in by_pr:
            return list(by_pr[str(pr_number)])
        if 'pr_files' in self.data:
            return list(self.data['pr_files'])
        raise LedgerError(f'fixture missing pull_request_files for PR #{pr_number}')


def _load_test_classes_module():
    import importlib.util
    spec = importlib.util.spec_from_file_location('af_test_classes_ledger', ROOT / 'scripts/test-classes.py')
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _load_validate_plan_fn():
    mod = _load_test_classes_module()
    return mod.validate_plan, mod.catalog


def _strip_yaml_comment(value):
    in_single = False
    in_double = False
    for idx, ch in enumerate(value):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == '#' and not in_single and not in_double and (idx == 0 or value[idx - 1].isspace()):
            return value[:idx].strip()
    return value.strip()


def _parse_yaml_scalar_paths(text):
    """Extract dotted key paths to scalar values from simple GitHub Actions YAML mappings."""
    stack = []
    scalars = {}
    block_indent = None
    for raw_line in text.splitlines():
        stripped = raw_line.strip()
        if not stripped or stripped.startswith('#'):
            continue
        indent = len(raw_line) - len(raw_line.lstrip(' '))
        if block_indent is not None:
            if indent > block_indent:
                continue
            block_indent = None
        if stripped.startswith('- '):
            while stack and stack[-1][0] >= indent:
                stack.pop()
            continue
        if ':' not in stripped:
            continue
        key, rest = stripped.split(':', 1)
        key = key.strip()
        if not key or ' ' in key:
            continue
        while stack and stack[-1][0] >= indent:
            stack.pop()
        path = '.'.join([*(k for _, k in stack), key])
        val = _strip_yaml_comment(rest)
        if val in ('|', '>', '|-', '>-', '|+', '>+'):
            block_indent = indent
            continue
        if val:
            if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
                val = val[1:-1]
            scalars[path] = val
        else:
            stack.append((indent, key))
    return scalars


def _parse_yaml_bool(raw, *, source):
    if isinstance(raw, bool):
        return raw
    if not isinstance(raw, str):
        raise LedgerError(f'expected boolean value in {source}, got {raw!r}')
    lowered = raw.strip().lower()
    if lowered == 'true':
        return True
    if lowered == 'false':
        return False
    raise LedgerError(f'unsupported non-boolean value in {source}: {raw!r}')


def expected_platforms_from_trusted_workflow(*, root=ROOT, event='pull_request', context='pr'):
    """Derive expected validation platforms strictly from trusted workflow definitions.

    For pull_request CI runs, reads trusted `.github/workflows/ci.yml` and
    `.github/workflows/validate.yml` so expected platforms match the actual `validate.yml`
    `inputs.release` matrix 100% (failing closed on missing or dynamic release expressions).
    """
    if event == 'pull_request':
        wf_root = Path(root)
        ci_path = wf_root / '.github/workflows/ci.yml'
        validate_path = wf_root / '.github/workflows/validate.yml'
        if not ci_path.is_file() or not validate_path.is_file():
            raise LedgerError(
                f'trusted workflow definitions missing under {wf_root}: '
                f'{ci_path.name}, {validate_path.name}'
            )
        validate_scalars = _parse_yaml_scalar_paths(validate_path.read_text(encoding='utf-8'))
        default_release_raw = validate_scalars.get('on.workflow_call.inputs.release.default')
        if default_release_raw is None:
            raise LedgerError('validate.yml missing on.workflow_call.inputs.release.default')
        default_release = _parse_yaml_bool(
            default_release_raw,
            source='validate.yml on.workflow_call.inputs.release.default',
        )

        ci_scalars = _parse_yaml_scalar_paths(ci_path.read_text(encoding='utf-8'))
        uses = ci_scalars.get('jobs.validation.uses')
        if uses != './.github/workflows/validate.yml':
            raise LedgerError(
                f'ci.yml jobs.validation must invoke ./.github/workflows/validate.yml, got {uses!r}'
            )
        override_raw = ci_scalars.get('jobs.validation.with.release')
        if override_raw is None:
            is_release_matrix = default_release
        else:
            is_release_matrix = _parse_yaml_bool(
                override_raw,
                source='ci.yml jobs.validation.with.release',
            )
        return ['Linux', 'macOS'] if is_release_matrix else ['Linux']

    if context in ('tagged_release', 'tagged_release_pr'):
        return ['Linux', 'macOS']
    return ['Linux']


def _resolve_pr_trusted_base_sha(
    pr,
    *,
    head_sha,
    tested_sha=None,
    commit_lookup_fn=None,
    compare_commits_fn=None,
):
    """Resolve and verify the trusted base commit SHA for a PR run.

    When tested_sha is a 2-parent GitHub synthetic merge commit descending from head_sha,
    returns the verified base-branch parent (which must equal or be an ancestor of live PR base).
    """
    if not isinstance(pr, dict):
        raise LedgerError('cannot resolve trusted base commit without live PR metadata')
    pr_base_sha = (pr.get('base') or {}).get('sha')
    if not isinstance(pr_base_sha, str) or not SHA_RE.fullmatch(pr_base_sha):
        raise LedgerError(f'live PR metadata missing valid base.sha: {pr_base_sha!r}')
    if tested_sha is None or tested_sha == head_sha:
        return pr_base_sha
    if not isinstance(tested_sha, str) or not SHA_RE.fullmatch(tested_sha):
        raise LedgerError(f'candidate plan has invalid sha: {tested_sha!r}')
    if commit_lookup_fn is None:
        raise LedgerError(
            f'cannot verify candidate plan sha {tested_sha} against head_sha {head_sha}'
        )
    commit = commit_lookup_fn(tested_sha)
    parents = [
        p.get('sha') for p in (commit.get('parents') or ())
        if isinstance(p, dict) and p.get('sha')
    ]
    if len(parents) != 2 or head_sha not in parents:
        raise LedgerError(
            f'candidate plan sha {tested_sha} is not a 2-parent merge descending from candidate head {head_sha}'
        )
    other_parent = parents[1] if parents[0] == head_sha else parents[0]
    if not isinstance(other_parent, str) or not SHA_RE.fullmatch(other_parent):
        raise LedgerError(f'candidate merge commit has invalid base parent sha: {other_parent!r}')
    if other_parent != pr_base_sha:
        if compare_commits_fn is None:
            raise LedgerError(
                f'candidate plan sha {tested_sha} does not descend from live PR base {pr_base_sha}'
            )
        comparison = compare_commits_fn(other_parent, pr_base_sha)
        if not isinstance(comparison, dict) or comparison.get('status') not in ('identical', 'ahead'):
            raise LedgerError(
                f'candidate plan sha {tested_sha} merge base {other_parent} is not an ancestor '
                f'of live PR base {pr_base_sha} (status={comparison.get("status") if isinstance(comparison, dict) else None!r})'
            )
    return other_parent


def _verify_candidate_validation_boundary(
    client,
    *,
    head_sha,
    trusted_base_sha,
    tested_sha=None,
    pr=None,
):
    """Fail closed if a candidate PR modifies CI workflows, validation scripts, or protected harness files."""
    if not isinstance(trusted_base_sha, str) or not SHA_RE.fullmatch(trusted_base_sha):
        raise LedgerError(f'cannot verify candidate diff without valid trusted_base_sha: {trusted_base_sha!r}')

    files = None
    pr_number = pr.get('number') if isinstance(pr, dict) else None
    if isinstance(pr_number, int) and pr_number >= 1 and hasattr(client, 'list_pull_request_files'):
        files = client.list_pull_request_files(pr_number)
        if not isinstance(files, list):
            raise LedgerError(f'unexpected PR file listing shape for PR #{pr_number}')
        changed_count = pr.get('changed_files')
        if isinstance(changed_count, int) and len(files) < changed_count:
            raise LedgerError(
                f'incomplete PR #{pr_number} file listing ({len(files)} < {changed_count}); '
                'cannot certify candidate did not modify protected validation code'
            )
    elif hasattr(client, 'compare_commits'):
        target_sha = tested_sha or head_sha
        comparison = client.compare_commits(trusted_base_sha, target_sha)
        if not isinstance(comparison, dict) or not isinstance(comparison.get('files'), list):
            raise LedgerError(
                f'cannot verify candidate changed files between trusted base {trusted_base_sha} '
                f'and candidate {target_sha}'
            )
        files = comparison['files']
        if len(files) >= 300:
            raise LedgerError(
                f'compare diff {trusted_base_sha}...{target_sha} reached GitHub 300-file truncation limit; '
                'cannot certify candidate did not modify protected validation code'
            )
    else:
        raise LedgerError(
            'cannot verify candidate changed files against trusted base commit '
            '(missing list_pull_request_files and compare_commits)'
        )

    touched = set()
    for entry in files:
        if not isinstance(entry, dict):
            raise LedgerError('malformed changed-file entry while checking candidate validation boundary')
        filename = entry.get('filename')
        if not isinstance(filename, str) or not filename.strip():
            raise LedgerError(f'malformed changed-file filename: {filename!r}')
        if is_protected_validation_path(filename):
            touched.add(filename)
        prev = entry.get('previous_filename')
        if isinstance(prev, str) and prev.strip() and is_protected_validation_path(prev):
            touched.add(prev)

    if touched:
        raise LedgerError(
            f'candidate modifies protected validation/harness code relative to trusted base '
            f'{trusted_base_sha}: {sorted(touched)}; refusing candidate-produced receipts'
        )


def resolve_expected_plan_from_trusted_policy(
    run_obj,
    *,
    head_sha,
    pr=None,
    candidate_plan=None,
    resolve_fn=None,
    event_context_fn=None,
    commit_lookup_fn=None,
    compare_commits_fn=None,
    trusted_workflow_root=ROOT,
):
    """Independently recompute the required plan and platforms from trusted main policy.

    Never trusts labels, context, version, or selected classes from the candidate's plan.json
    alone; instead derives them from live GitHub PR metadata (or non-PR push context) and
    trusted workflow files, requiring candidate_plan to equal the independently resolved plan.
    """
    if resolve_fn is None or event_context_fn is None:
        mod = _load_test_classes_module()
        resolve_fn = resolve_fn or mod.resolve
        event_context_fn = event_context_fn or mod.event_context

    event = (run_obj or {}).get('event')
    if pr is not None or event == 'pull_request':
        if not isinstance(pr, dict):
            raise LedgerError('cannot independently compute PR policy without live PR metadata')
        live_labels = sorted({
            (item['name'] if isinstance(item, dict) else str(item))
            for item in pr.get('labels', [])
        })
        live_context = event_context_fn({'pull_request': pr})
        pr_head_ref = ((pr.get('head') or {}).get('ref')) or ''
        live_version = pr_head_ref[len('release/v'):] if live_context == 'release_pr' else None

        if candidate_plan is not None:
            tested_sha = candidate_plan.get('sha')
            if not isinstance(tested_sha, str) or not SHA_RE.fullmatch(tested_sha):
                raise LedgerError(f'candidate plan has invalid sha: {tested_sha!r}')
            _resolve_pr_trusted_base_sha(
                pr,
                head_sha=head_sha,
                tested_sha=tested_sha,
                commit_lookup_fn=commit_lookup_fn,
                compare_commits_fn=compare_commits_fn,
            )
        else:
            tested_sha = head_sha

        trusted_plan = resolve_fn(live_labels, live_context, tested_sha, live_version)
        platforms = expected_platforms_from_trusted_workflow(
            root=trusted_workflow_root,
            event='pull_request',
            context=live_context,
        )
    else:
        trusted_plan = resolve_fn([], 'local', head_sha, None)
        platforms = expected_platforms_from_trusted_workflow(
            root=trusted_workflow_root,
            event=event or 'push',
            context=trusted_plan['context'],
        )

    if candidate_plan is not None and candidate_plan != trusted_plan:
        raise LedgerError(
            'candidate plan.json disagrees with independently recomputed trusted main policy '
            f'(candidate={candidate_plan.get("context")}/{candidate_plan.get("selected")}, '
            f'trusted={trusted_plan.get("context")}/{trusted_plan.get("selected")})'
        )

    return trusted_plan, platforms


def _resolve_workflow_map(client, required_workflows):
    by_name = {w.get('name'): w.get('id') for w in client.list_workflows()}
    resolved = {}
    for name in required_workflows:
        if name in by_name:
            resolved[name] = by_name[name]
    return resolved


def _select_live_pr(prs):
    if not isinstance(prs, list) or not prs:
        return None
    open_prs = [p for p in prs if isinstance(p, dict) and p.get('state') == 'open']
    if len(open_prs) == 1:
        return open_prs[0]
    if len(open_prs) > 1:
        return None
    if len(prs) == 1 and isinstance(prs[0], dict):
        return prs[0]
    return None


def _can_skip_verified_sweep(current_state, live_snapshot, *, state_is_authenticated):
    """Return True only when an authenticated prior state already proved this exact generation."""
    if not state_is_authenticated or not isinstance(current_state, dict):
        return False
    if (
        current_state.get('verdict_status') != 'completed'
        or current_state.get('verdict_conclusion') != 'success'
        or current_state.get('awaiting_workflows')
        or current_state.get('generation_digest') != live_snapshot.get('generation_digest')
    ):
        return False
    ci_info = (live_snapshot.get('workflows') or {}).get('CI')
    if ci_info is None:
        return False
    return (
        ci_info.get('status') == 'completed'
        and ci_info.get('conclusion') == 'success'
        and not ci_info.get('overlapping_active_runs')
        and current_state.get('verified_ledger_run_id') == ci_info.get('run_id')
        and current_state.get('verified_ledger_attempt') == ci_info.get('run_attempt')
    )


def _fetch_live_candidate_context(client, workflow_ids, head_sha):
    check_runs = client.list_check_runs(head_sha)
    runs_by_name = {}
    jobs_by_run = {}
    for wf_name, wf_id in workflow_ids.items():
        runs = list(client.list_workflow_runs(wf_id, head_sha))
        # PR report runs on pull_request_target whose workflow_run.head_sha is the base branch,
        # while its check runs attach directly to the candidate PR head_sha.
        if wf_name == 'PR report':
            seen_ids = {int(r['id']) for r in runs if 'id' in r}
            for rid in discover_run_ids_from_check_runs(check_runs, PR_REPORT_CHECK_NAMES):
                if rid in seen_ids:
                    continue
                run_obj = client.get_workflow_run(rid)
                if run_obj.get('workflow_id') == wf_id or run_obj.get('name') == wf_name:
                    # Bind to head_sha so build_candidate_snapshot tracks this PR's run.
                    runs.append({**run_obj, 'head_sha': head_sha})
                    seen_ids.add(rid)
        runs_by_name[wf_name] = runs
        if runs:
            latest_run = max(runs, key=lambda r: int(r.get('id', 0)))
            jobs_by_run[int(latest_run['id'])] = client.list_run_jobs(int(latest_run['id']))
    prs = client.list_pull_requests_for_commit(head_sha)
    pr = _select_live_pr(prs)
    has_pr = isinstance(prs, list) and len(prs) > 0
    required = DEFAULT_REQUIRED_WORKFLOWS if has_pr else ('CI',)
    snapshot = build_candidate_snapshot(
        head_sha,
        runs_by_name,
        jobs_by_run=jobs_by_run,
        pr=pr,
        required_workflows=required,
    )
    return snapshot, pr


def _fetch_authenticated_state(
    client,
    head_sha,
    *,
    hmac_key=None,
    trusted_app_slug=None,
    trusted_app_id=None,
):
    """Read the newest trusted ci / gate-verdict check-run marker.

    Requires a dedicated publisher identity and HMAC key (fails closed if absent).
    Returns (state_or_none, is_authenticated). Untrusted app check runs and markers that fail
    HMAC authentication are ignored so a candidate workflow cannot spoof state.
    """
    require_reconciler_trust_config(
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    checks = [
        c for c in client.list_check_runs(head_sha)
        if _is_trusted_check_run(
            c, trusted_app_slug=trusted_app_slug, trusted_app_id=trusted_app_id,
        )
    ]
    if not checks:
        return None, False
    for check in sorted(checks, key=lambda c: int(c.get('id', 0)), reverse=True):
        summary = (check.get('output') or {}).get('summary') or ''
        try:
            parsed = decode_generation_marker(summary, hmac_key=hmac_key)
        except LedgerError:
            continue
        if parsed is not None:
            return parsed, True
    return None, False


def _reconcile_live_sha(
    client,
    head_sha,
    *,
    trigger_event=None,
    heartbeat_ttl_seconds=DEFAULT_HEARTBEAT_TTL_SECONDS,
    dry_run=False,
    hmac_key=None,
    trusted_app_slug=None,
    trusted_app_id=None,
    skip_verified_downloads=False,
    check_only=False,
):
    require_reconciler_trust_config(
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    workflow_ids = _resolve_workflow_map(client, DEFAULT_REQUIRED_WORKFLOWS)

    def fetch_current_state():
        return _fetch_authenticated_state(
            client,
            head_sha,
            hmac_key=hmac_key,
            trusted_app_slug=trusted_app_slug,
            trusted_app_id=trusted_app_id,
        )[0]

    current_state, state_is_authenticated = _fetch_authenticated_state(
        client,
        head_sha,
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    live_snapshot, live_pr = _fetch_live_candidate_context(client, workflow_ids, head_sha)

    if skip_verified_downloads and _can_skip_verified_sweep(
        current_state, live_snapshot, state_is_authenticated=state_is_authenticated,
    ):
        if check_only:
            return {'head_sha': head_sha, 'needs_verification': False, 'reason': 'already_verified'}
        return {
            'schema': RECONCILE_RESULT_SCHEMA,
            'action': 'noop_verified',
            'reason': 'already_verified',
            'head_sha': head_sha,
            'state': current_state,
            'diagnostics': [],
        }

    ci_info = (live_snapshot.get('workflows') or {}).get('CI')
    ci_ready_for_ledger = (
        ci_info is not None
        and ci_info.get('status') == 'completed'
        and ci_info.get('conclusion') == 'success'
        and not ci_info.get('overlapping_active_runs')
    )

    if check_only:
        pr_labels = {
            (item['name'] if isinstance(item, dict) else str(item))
            for item in (live_pr or {}).get('labels', [])
        }
        needs_devrec = bool(ci_ready_for_ledger and 'nobuild' not in pr_labels)
        return {
            'head_sha': head_sha,
            'needs_verification': needs_devrec,
            'reason': 'ci_completed_needs_ledger' if needs_devrec else 'no_devrec_needed',
        }

    ledger_verdict = None
    ledger_error = None
    ledger_transient_error = None
    if ci_ready_for_ledger:
        verdict, err, is_transient = _verify_ci_run_remotely(
            client, head_sha, ci_info['run_id'], ci_info['run_attempt'], pr=live_pr,
        )
        ledger_verdict = verdict
        if is_transient:
            ledger_transient_error = err
        else:
            ledger_error = err

    proposed = reconcile_candidate(
        current_state,
        live_snapshot,
        trigger_event=trigger_event,
        ledger_verdict=ledger_verdict,
        ledger_error=ledger_error,
        ledger_transient_error=ledger_transient_error,
        heartbeat_ttl_seconds=heartbeat_ttl_seconds,
    )

    def publish_fn(state, diagnostics):
        if not dry_run:
            try:
                client.publish_check_run(
                    head_sha,
                    state,
                    diagnostics,
                    hmac_key=hmac_key,
                    trusted_app_slug=trusted_app_slug,
                    trusted_app_id=trusted_app_id,
                )
            except TypeError:
                # Minimal test stubs may implement publish_check_run(head_sha, state, diagnostics).
                client.publish_check_run(head_sha, state, diagnostics)

    return publish_verdict_with_recheck(
        proposed,
        fetch_current_state=fetch_current_state,
        fetch_live_snapshot=lambda: _fetch_live_candidate_context(client, workflow_ids, head_sha)[0],
        publish_fn=publish_fn,
        ledger_verdict=ledger_verdict,
        heartbeat_ttl_seconds=heartbeat_ttl_seconds,
    )


def _derive_expected_workflow_ref_sha(run_obj, *, plan=None, head_sha=None):
    for ref in (run_obj or {}).get('referenced_workflows') or ():
        if isinstance(ref, dict):
            path = str(ref.get('path') or '')
            sha = ref.get('sha')
            if 'validate.yml' in path and isinstance(sha, str) and SHA_RE.fullmatch(sha):
                return sha
    if isinstance(plan, dict) and isinstance(plan.get('sha'), str) and SHA_RE.fullmatch(plan['sha']):
        return plan['sha']
    if isinstance(head_sha, str) and SHA_RE.fullmatch(head_sha):
        return head_sha
    return None


def _verify_ci_run_remotely(
    client,
    head_sha,
    run_id,
    current_attempt,
    *,
    pr=None,
    expected_workflow_ref_sha=None,
    expected_harness_digest=None,
    trusted_workflow_root=ROOT,
):
    """Fail-closed remote verification of a completed CI run from the Jobs + Artifacts API.

    Returns (verdict, error, is_transient):
    - (verdict, None, False) on full verification
    - (None, reason, True) on transient GitHub API / transport failures (defer, do not fail PR)
    - (None, reason, False) on deterministic ledger / provenance / policy refusals
    """
    try:
        jobs_by_attempt = client.list_all_attempt_jobs(run_id, current_attempt)
        run_obj = None
        if hasattr(client, 'get_workflow_run'):
            try:
                run_obj = client.get_workflow_run(run_id)
            except LedgerError:
                run_obj = None

        is_pr = pr is not None or (run_obj or {}).get('event') == 'pull_request'
        pr_labels = {
            (item['name'] if isinstance(item, dict) else str(item))
            for item in (pr or {}).get('labels', [])
        }
        if 'nobuild' in pr_labels:
            if is_pr:
                trusted_base_sha = _resolve_pr_trusted_base_sha(pr, head_sha=head_sha)
                _verify_candidate_validation_boundary(
                    client,
                    head_sha=head_sha,
                    trusted_base_sha=trusted_base_sha,
                    pr=pr,
                )
            return (
                verify_nobuild_ledger(
                    run_id=run_id,
                    current_attempt=current_attempt,
                    jobs_by_attempt=jobs_by_attempt,
                    candidate_sha=head_sha,
                    pr=pr,
                ),
                None,
                False,
            )

        mod = _load_test_classes_module()
        artifacts = client.list_run_artifacts(run_id)
        plan_prov = resolve_producer_attempt(
            jobs_by_attempt,
            artifacts,
            run_id=run_id,
            current_attempt=current_attempt,
            producer_kind='plan',
            expected_candidate_sha=head_sha,
        )
        plan_zip = client.download_artifact_zip(plan_prov['artifact_id'])
        with tempfile.TemporaryDirectory(prefix='af-ledger-plan-') as tmp:
            extract_verified_producer_zip(
                plan_zip,
                plan_prov,
                tmp,
                validate_plan_fn=mod.validate_plan,
            )
            candidate_plan = json.loads((Path(tmp) / 'plan.json').read_text(encoding='utf-8'))

        commit_lookup = client.get_commit if hasattr(client, 'get_commit') else None
        compare_commits = client.compare_commits if hasattr(client, 'compare_commits') else None
        plan, platforms = resolve_expected_plan_from_trusted_policy(
            run_obj,
            head_sha=head_sha,
            pr=pr,
            candidate_plan=candidate_plan,
            resolve_fn=mod.resolve,
            event_context_fn=mod.event_context,
            commit_lookup_fn=commit_lookup,
            compare_commits_fn=compare_commits,
            trusted_workflow_root=trusted_workflow_root,
        )

        trusted_base_sha = None
        if is_pr:
            trusted_base_sha = _resolve_pr_trusted_base_sha(
                pr,
                head_sha=head_sha,
                tested_sha=plan.get('sha'),
                commit_lookup_fn=commit_lookup,
                compare_commits_fn=compare_commits,
            )
            _verify_candidate_validation_boundary(
                client,
                head_sha=head_sha,
                trusted_base_sha=trusted_base_sha,
                tested_sha=plan.get('sha'),
                pr=pr,
            )

        wf_ref_sha = expected_workflow_ref_sha or _derive_expected_workflow_ref_sha(
            run_obj, plan=plan, head_sha=head_sha,
        )
        if not wf_ref_sha:
            raise LedgerError('unable to determine expected workflow_ref_sha for remote verification')

        harness_digest = expected_harness_digest
        if harness_digest is None:
            if not hasattr(client, 'get_commit_harness_digest'):
                raise LedgerError('unable to compute expected harness_digest for remote verification')
            # For PRs, always compute the protected harness digest from the trusted base commit
            # (never the candidate commit) so candidate-modified harness files fail closed.
            harness_ref_sha = trusted_base_sha if is_pr else (plan.get('sha') or head_sha)
            harness_digest = client.get_commit_harness_digest(harness_ref_sha)

        expected_cells = expected_cells_for_plan(
            plan,
            platforms,
            hosted_checks=mod.catalog()['hosted_checks'],
            include_base=True,
            include_hosted=True,
        )
        receipt_records = []
        for art in artifacts:
            name = art.get('name', '')
            if not name.startswith('validation-receipt-') or art.get('expired'):
                continue
            origin = art.get('workflow_run') or {}
            if origin.get('id') != run_id or origin.get('head_sha') != head_sha:
                continue
            zip_bytes = client.download_artifact_zip(art['id'])
            if len(zip_bytes) > MAX_RECEIPT_ZIP_BYTES:
                raise LedgerError(f'receipt artifact {name!r} exceeds size budget')
            downloaded_zip_digest = bytes_sha256(zip_bytes)
            if downloaded_zip_digest != art.get('digest'):
                raise LedgerError(f'receipt artifact digest mismatch for {name!r}')
            with zipfile.ZipFile(io.BytesIO(zip_bytes)) as bundle:
                infos = _safe_zip_members(bundle, MAX_RECEIPT_ZIP_BYTES)
                receipt_members = [
                    info.filename for info in infos
                    if not info.is_dir() and (info.filename == 'receipt.json' or info.filename.endswith('/receipt.json'))
                ]
                if len(receipt_members) == 0:
                    continue
                if len(receipt_members) > 1:
                    raise LedgerError(f'ambiguous multiple receipt.json entries in {name!r}: {receipt_members}')
                payload = json.loads(bundle.read(receipt_members[0]).decode('utf-8'))
                computed_ev = zip_evidence_digest(bundle, receipt_members[0], require_non_empty=True)
            receipt_records.append({
                'path': f'{name}/{receipt_members[0]}',
                'receipt': payload,
                'artifact_id': art['id'],
                'artifact_name': name,
                'downloaded_zip_digest': downloaded_zip_digest,
                'computed_evidence_digest': computed_ev,
            })
        return (
            verify_attempt_ledger(
                run_id=run_id,
                current_attempt=current_attempt,
                plan=plan,
                expected_cells=expected_cells,
                jobs_by_attempt=jobs_by_attempt,
                receipt_records=receipt_records,
                candidate_sha=head_sha,
                workflow_ref_sha=wf_ref_sha,
                harness_digest=harness_digest,
                artifacts=artifacts,
            ),
            None,
            False,
        )
    except (TransientApiError, subprocess.SubprocessError, TimeoutError) as error:
        return None, str(error), True
    except (LedgerError, ValueError, KeyError, OSError, zipfile.BadZipFile) as error:
        return None, str(error), False


def _read_optional_int_env(name):
    raw = os.getenv(name)
    if raw is None or raw == '':
        return None
    return _require_pos_int(int(raw), name)


def _client_from_args(args):
    if getattr(args, 'api_fixture', None):
        return FixtureApiClient(json.loads(Path(args.api_fixture).read_text(encoding='utf-8')))
    if not getattr(args, 'repo', None):
        raise LedgerError('--repo is required without --api-fixture')
    return GhApiClient(args.repo)


def cmd_resolve_job(args):
    client = _client_from_args(args)
    jobs = client.list_attempt_jobs(args.run_id, args.run_attempt)
    resolved = resolve_current_job(
        jobs,
        run_attempt=args.run_attempt,
        platform=args.platform,
        kind=args.kind,
        shard_id=args.shard_id,
        runner_name=args.runner_name or os.getenv('RUNNER_NAME') or None,
    )
    if args.compute_harness_digest:
        resolved['harness_digest'] = compute_harness_digest(ROOT)
    if args.github_env:
        with Path(args.github_env).open('a', encoding='utf-8') as stream:
            stream.write(f'AF_JOB_ID={resolved["job_id"]}\n')
            stream.write(f'AF_JOB_NAME={resolved["job_name"]}\n')
            if 'harness_digest' in resolved:
                stream.write(f'AF_HARNESS_DIGEST={resolved["harness_digest"]}\n')
    print(json.dumps(resolved, indent=2, sort_keys=True))
    return 0


def cmd_emit_receipt(args):
    plan = json.loads(Path(args.plan).read_text(encoding='utf-8'))
    run_id = args.run_id if args.run_id is not None else _read_optional_int_env('GITHUB_RUN_ID')
    run_attempt = args.run_attempt if args.run_attempt is not None else _read_optional_int_env('GITHUB_RUN_ATTEMPT')
    job_id = args.job_id if args.job_id is not None else _read_optional_int_env('AF_JOB_ID')
    job_name = args.job_name or os.getenv('AF_JOB_NAME') or None
    if (job_id is None or job_name is None) and (args.repo or args.api_fixture):
        if run_id is None or run_attempt is None:
            raise LedgerError('resolving job metadata requires --run-id and --run-attempt')
        client = _client_from_args(args)
        resolved_job = resolve_current_job(
            client.list_attempt_jobs(run_id, run_attempt),
            run_attempt=run_attempt,
            platform=args.platform,
            kind=args.kind,
            shard_id=args.shard_id,
            runner_name=args.runner_name or os.getenv('RUNNER_NAME') or None,
        )
        if job_id is None:
            job_id = resolved_job['job_id']
        if job_name is None:
            job_name = resolved_job['job_name']
    candidate_sha = args.candidate_sha or os.getenv('AF_CANDIDATE_SHA') or os.getenv('GITHUB_SHA') or plan.get('sha')
    workflow_ref_sha = (
        args.workflow_ref_sha
        or os.getenv('GITHUB_WORKFLOW_SHA')
        or os.getenv('GITHUB_SHA')
        or None
    )
    harness_digest = args.harness_digest or os.getenv('AF_HARNESS_DIGEST') or None
    if harness_digest is None and args.compute_harness_digest:
        harness_digest = compute_harness_digest(ROOT)
    if args.artifact_digest:
        artifact_digest = args.artifact_digest
    elif args.evidence_file:
        artifact_digest = file_sha256(args.evidence_file)
    elif args.evidence_dir:
        artifact_digest = directory_evidence_digest(args.evidence_dir, require_non_empty=True)
    else:
        artifact_digest = bytes_sha256(canonical_json_bytes({'plan_sha256': plan_digest(plan), 'kind': args.kind, 'platform': args.platform, 'shard_id': args.shard_id}))

    receipt = make_receipt(
        plan,
        platform=args.platform,
        kind=args.kind,
        shard_id=args.shard_id,
        run_id=run_id,
        run_attempt=run_attempt,
        job_id=job_id,
        job_name=job_name,
        candidate_sha=candidate_sha,
        workflow_ref_sha=workflow_ref_sha,
        harness_digest=harness_digest,
        artifact_digest=artifact_digest,
        status='success',
    )
    out = Path(args.output)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(receipt, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    return 0


def cmd_resolve_producer(args):
    client = _client_from_args(args)
    jobs_by_attempt = client.list_all_attempt_jobs(args.run_id, args.current_attempt)
    artifacts = client.list_run_artifacts(args.run_id)
    provenance = resolve_producer_attempt(
        jobs_by_attempt,
        artifacts,
        run_id=args.run_id,
        current_attempt=args.current_attempt,
        producer_kind=args.kind,
        platform=args.platform,
        expected_candidate_sha=args.expected_candidate_sha,
    )
    zip_bytes = client.download_artifact_zip(provenance['artifact_id'])
    validate_plan_fn = _load_validate_plan_fn()[0] if args.kind == 'plan' and not args.skip_plan_validation else None
    result = extract_verified_producer_zip(
        zip_bytes,
        provenance,
        args.output,
        expected_source_sha=args.expected_source_sha,
        expected_plan_sha256=args.expected_plan_sha256,
        expected_archive_sha256=args.expected_archive_sha256,
        validate_plan_fn=validate_plan_fn,
    )
    if args.metadata_out:
        meta_path = Path(args.metadata_out)
        meta_path.parent.mkdir(parents=True, exist_ok=True)
        meta_path.write_text(json.dumps(result, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


def cmd_verify_ledger(args):
    validate_plan_fn, catalog_fn = _load_validate_plan_fn()
    plan = json.loads(Path(args.plan).read_text(encoding='utf-8'))
    validate_plan_fn(plan)
    client = _client_from_args(args)
    jobs_by_attempt = client.list_all_attempt_jobs(args.run_id, args.current_attempt)
    artifacts = client.list_run_artifacts(args.run_id) if not args.skip_artifact_api_check else None
    receipt_records = discover_receipts(args.evidence)
    expected_cells = expected_cells_for_plan(
        plan,
        args.platforms,
        hosted_checks=catalog_fn()['hosted_checks'],
        include_base=not args.classes_only,
        include_hosted=not args.classes_only,
    )
    verdict = verify_attempt_ledger(
        run_id=args.run_id,
        current_attempt=args.current_attempt,
        plan=plan,
        expected_cells=expected_cells,
        jobs_by_attempt=jobs_by_attempt,
        receipt_records=receipt_records,
        candidate_sha=args.candidate_sha,
        workflow_ref_sha=args.workflow_ref_sha,
        harness_digest=args.harness_digest,
        artifacts=artifacts,
    )
    if args.output:
        out = Path(args.output)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(verdict, indent=2, sort_keys=True) + '\n', encoding='utf-8')
    print(json.dumps(verdict, indent=2, sort_keys=True))
    return 0


def extract_event_candidate_shas(event_name, payload):
    """Extract candidate head SHAs and structured trigger metadata from a GitHub event payload."""
    shas = []
    trigger_event = None
    if event_name == 'workflow_run' and isinstance(payload.get('workflow_run'), dict):
        wr = payload['workflow_run']
        if wr.get('event') == 'pull_request_target':
            # For pull_request_target, workflow_run.head_sha is the base branch, not the PR head.
            for item in wr.get('pull_requests') or ():
                pr_sha = (item.get('head') or {}).get('sha') if isinstance(item, dict) else None
                if pr_sha and pr_sha not in shas:
                    shas.append(pr_sha)
        elif wr.get('head_sha'):
            shas.append(wr['head_sha'])
        trigger_event = {
            'source': 'workflow_run',
            'action': payload.get('action'),
            'workflow': wr.get('name'),
            'run_id': wr.get('id'),
            'run_attempt': wr.get('run_attempt'),
        }
    elif event_name == 'check_run' and isinstance(payload.get('check_run'), dict):
        cr = payload['check_run']
        if cr.get('name') == CANONICAL_CHECK_NAME:
            return [], {'source': 'check_run', 'ignored_self': True}
        if cr.get('head_sha'):
            shas.append(cr['head_sha'])
        trigger_event = {
            'source': 'check_run',
            'action': payload.get('action'),
            'check_name': cr.get('name'),
        }
    elif event_name == 'repository_dispatch':
        cp = payload.get('client_payload') or {}
        if cp.get('head_sha'):
            shas.append(cp['head_sha'])
        trigger_event = {
            'source': 'workflow_job',
            'action': payload.get('action'),
            'workflow': cp.get('workflow'),
            'run_id': cp.get('run_id'),
            'run_attempt': cp.get('run_attempt'),
            'job_id': cp.get('job_id'),
            'candidate_generation': cp.get('candidate_generation'),
        }
    return shas, trigger_event


def _trust_args(args):
    hmac_key = getattr(args, 'state_hmac_key', None) or os.getenv('AF_RECONCILER_STATE_KEY') or None
    app_slug = getattr(args, 'trusted_app_slug', None) or os.getenv('AF_RECONCILER_APP_SLUG') or None
    app_id = getattr(args, 'trusted_app_id', None)
    if app_id is None:
        try:
            app_id = _read_optional_int_env('AF_RECONCILER_APP_ID')
        except (ValueError, LedgerError):
            raise LedgerError('vars.AF_RECONCILER_APP_ID must be a positive integer') from None
    return hmac_key, app_slug, app_id


def cmd_reconcile(args):
    hmac_key, trusted_app_slug, trusted_app_id = _trust_args(args)
    require_reconciler_trust_config(
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    if not getattr(args, 'api_fixture', None) and not (os.getenv('GH_TOKEN') or '').strip():
        raise LedgerError(
            'reconciler requires GH_TOKEN from secrets.AF_RECONCILER_TOKEN (no GITHUB_TOKEN fallback)'
        )
    client = _client_from_args(args)
    trigger_event = None
    shas = []
    if args.event_path:
        payload = json.loads(Path(args.event_path).read_text(encoding='utf-8'))
        shas, trigger_event = extract_event_candidate_shas(args.event_name or '', payload)
        if trigger_event and trigger_event.get('ignored_self'):
            out_obj = {'action': 'noop', 'reason': 'ignored_self_check_run', 'needs_verification': False}
            if args.github_output:
                with Path(args.github_output).open('a', encoding='utf-8') as stream:
                    stream.write('needs_verification=false\n')
            print(json.dumps(out_obj))
            return 0
    if args.head_sha:
        shas = [args.head_sha]
    if not shas and args.sweep:
        prs = client.list_open_pull_requests()
        shas = sorted({
            pr['head']['sha'] for pr in prs
            if isinstance(pr, dict) and isinstance(pr.get('head'), dict) and pr['head'].get('sha')
        })

    if args.check_needs_verification:
        checks = []
        for sha in shas:
            checks.append(
                _reconcile_live_sha(
                    client,
                    sha,
                    trigger_event=trigger_event,
                    heartbeat_ttl_seconds=args.heartbeat_ttl_seconds,
                    dry_run=True,
                    hmac_key=hmac_key,
                    trusted_app_slug=trusted_app_slug,
                    trusted_app_id=trusted_app_id,
                    skip_verified_downloads=bool(args.sweep),
                    check_only=True,
                )
            )
        needs = any(item.get('needs_verification') for item in checks)
        if args.github_output:
            with Path(args.github_output).open('a', encoding='utf-8') as stream:
                stream.write(f'needs_verification={"true" if needs else "false"}\n')
        print(json.dumps({'needs_verification': needs, 'candidates': checks}, indent=2, sort_keys=True))
        return 0

    results = []
    for sha in shas:
        results.append(
            _reconcile_live_sha(
                client,
                sha,
                trigger_event=trigger_event,
                heartbeat_ttl_seconds=args.heartbeat_ttl_seconds,
                dry_run=args.dry_run,
                hmac_key=hmac_key,
                trusted_app_slug=trusted_app_slug,
                trusted_app_id=trusted_app_id,
                skip_verified_downloads=bool(args.sweep),
            )
        )
    print(json.dumps({'reconciled': results}, indent=2, sort_keys=True))
    return 0


def cmd_merge_admission(args):
    hmac_key, trusted_app_slug, trusted_app_id = _trust_args(args)
    require_reconciler_trust_config(
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    client = _client_from_args(args)
    workflow_ids = _resolve_workflow_map(client, DEFAULT_REQUIRED_WORKFLOWS)
    current_state, _ = _fetch_authenticated_state(
        client,
        args.head_sha,
        hmac_key=hmac_key,
        trusted_app_slug=trusted_app_slug,
        trusted_app_id=trusted_app_id,
    )
    live_snapshot, live_pr = _fetch_live_candidate_context(client, workflow_ids, args.head_sha)
    ci_info = (live_snapshot.get('workflows') or {}).get('CI')
    ledger_verdict = None
    if (
        ci_info is not None
        and ci_info.get('status') == 'completed'
        and ci_info.get('conclusion') == 'success'
        and not ci_info.get('overlapping_active_runs')
    ):
        ledger_verdict, err, _ = _verify_ci_run_remotely(
            client, args.head_sha, ci_info['run_id'], ci_info['run_attempt'], pr=live_pr,
        )
        if ledger_verdict is None:
            raise LedgerError(f'merge admission refused: ledger verification failed: {err}')
    admitted = check_merge_admission(current_state, live_snapshot, ledger_verdict)
    print(json.dumps(admitted, indent=2, sort_keys=True))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)

    rj = sub.add_parser('resolve-job', help='resolve current job numeric id, full name and harness digest')
    rj.add_argument('--repo')
    rj.add_argument('--api-fixture')
    rj.add_argument('--run-id', type=int, required=True)
    rj.add_argument('--run-attempt', type=int, required=True)
    rj.add_argument('--platform', required=True)
    rj.add_argument('--kind', choices=RECEIPT_KINDS, required=True)
    rj.add_argument('--shard-id', default='0')
    rj.add_argument('--runner-name')
    rj.add_argument('--compute-harness-digest', action='store_true')
    rj.add_argument('--github-env')

    emit = sub.add_parser('emit-receipt', help='write an af.test-class-receipt/4 file')
    emit.add_argument('--plan', required=True)
    emit.add_argument('--platform', required=True)
    emit.add_argument('--kind', choices=RECEIPT_KINDS, required=True)
    emit.add_argument('--shard-id', default='0')
    emit.add_argument('--run-id', type=int)
    emit.add_argument('--run-attempt', type=int)
    emit.add_argument('--job-id', type=int)
    emit.add_argument('--job-name')
    emit.add_argument('--repo')
    emit.add_argument('--api-fixture')
    emit.add_argument('--runner-name')
    emit.add_argument('--candidate-sha')
    emit.add_argument('--workflow-ref-sha')
    emit.add_argument('--harness-digest')
    emit.add_argument('--compute-harness-digest', action='store_true')
    emit.add_argument('--artifact-digest')
    emit.add_argument('--evidence-file')
    emit.add_argument('--evidence-dir')
    emit.add_argument('--output', required=True)

    rp = sub.add_parser('resolve-producer', help='resolve and verify first-class plan/archive producer artifact')
    rp.add_argument('--repo')
    rp.add_argument('--run-id', type=int, required=True)
    rp.add_argument('--current-attempt', type=int, required=True)
    rp.add_argument('--kind', choices=PRODUCER_KINDS, required=True)
    rp.add_argument('--platform')
    rp.add_argument('--expected-candidate-sha')
    rp.add_argument('--expected-source-sha')
    rp.add_argument('--expected-plan-sha256')
    rp.add_argument('--expected-archive-sha256')
    rp.add_argument('--skip-plan-validation', action='store_true')
    rp.add_argument('--api-fixture')
    rp.add_argument('--output', required=True)
    rp.add_argument('--metadata-out')

    vl = sub.add_parser('verify-ledger', help='verify cross-attempt receipts against authoritative Jobs API')
    vl.add_argument('--repo')
    vl.add_argument('--run-id', type=int, required=True)
    vl.add_argument('--current-attempt', type=int, required=True)
    vl.add_argument('--plan', required=True)
    vl.add_argument('--evidence', required=True)
    vl.add_argument('--platforms', nargs='+', required=True)
    vl.add_argument('--candidate-sha', required=True)
    vl.add_argument('--workflow-ref-sha')
    vl.add_argument('--harness-digest')
    vl.add_argument('--classes-only', action='store_true')
    vl.add_argument('--skip-artifact-api-check', action='store_true')
    vl.add_argument('--api-fixture')
    vl.add_argument('--output')

    rc = sub.add_parser('reconcile', help='reconcile ci / gate-verdict with unified candidate_generation fencing')
    rc.add_argument('--repo')
    rc.add_argument('--api-fixture')
    rc.add_argument('--event-name')
    rc.add_argument('--event-path')
    rc.add_argument('--head-sha')
    rc.add_argument('--sweep', action='store_true')
    rc.add_argument('--heartbeat-ttl-seconds', type=int, default=DEFAULT_HEARTBEAT_TTL_SECONDS)
    rc.add_argument('--trusted-app-slug')
    rc.add_argument('--trusted-app-id', type=int)
    rc.add_argument('--state-hmac-key')
    rc.add_argument('--check-needs-verification', action='store_true')
    rc.add_argument('--github-output')
    rc.add_argument('--dry-run', action='store_true')

    ma = sub.add_parser('merge-admission', help='fail-closed merge admission gate for head_sha')
    ma.add_argument('--repo')
    ma.add_argument('--api-fixture')
    ma.add_argument('--head-sha', required=True)
    ma.add_argument('--trusted-app-slug')
    ma.add_argument('--trusted-app-id', type=int)
    ma.add_argument('--state-hmac-key')

    args = parser.parse_args(argv)
    if args.command == 'resolve-job':
        return cmd_resolve_job(args)
    if args.command == 'emit-receipt':
        return cmd_emit_receipt(args)
    if args.command == 'resolve-producer':
        return cmd_resolve_producer(args)
    if args.command == 'verify-ledger':
        return cmd_verify_ledger(args)
    if args.command == 'reconcile':
        return cmd_reconcile(args)
    if args.command == 'merge-admission':
        return cmd_merge_admission(args)
    raise LedgerError(f'unknown command: {args.command}')


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (LedgerError, TransientApiError, ValueError, KeyError, OSError, subprocess.CalledProcessError) as error:
        print(f'attempt-ledger: {error}', file=sys.stderr)
        sys.exit(1)
