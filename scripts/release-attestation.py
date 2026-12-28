#!/usr/bin/env python3
"""Trusted producer verification, provenance attestation issuance, and fail-closed verification."""
import argparse
from collections import Counter
import datetime as dt
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile

sys.dont_write_bytecode = True
SCRIPTS_DIR = Path(__file__).resolve().parent
ROOT = SCRIPTS_DIR.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import devrec_records  # noqa: E402
import release_policy  # noqa: E402

_tc_spec = importlib.util.spec_from_file_location('test_classes_mod', SCRIPTS_DIR / 'test-classes.py')
tc = importlib.util.module_from_spec(_tc_spec)
_tc_spec.loader.exec_module(tc)

ATTESTATION_SCHEMA = 'af.release-validation-attestation/1'
ATTESTATION_VERIFY_SCHEMA = 'af.release-attestation-verification/1'
ATTESTATION_TRUSTED_COMMENT_PREFIX = 'af-release-attestation/v1 '
DEFAULT_ATTESTATION_TTL_HOURS = 24
DEFAULT_REVOCATION_EPOCH = 1
ALLOWED_PRODUCER_EVENTS = frozenset({'pull_request', 'merge_group'})
CALLER_WORKFLOW_PATH = '.github/workflows/ci.yml'
REUSABLE_WORKFLOW_PATH = '.github/workflows/validate.yml'

# All workflow, local composite action, and policy script paths that define the
# trusted orchestration boundary. Candidate PR mutations to ANY of these refuse reuse.
TRUSTED_ORCHESTRATION_FILES = (
    '.github/workflows/ci.yml',
    '.github/workflows/validate.yml',
    '.github/workflows/release.yml',
    '.github/workflows/attest-release.yml',
    '.github/workflows/reconcile-release.yml',
    'scripts/test-classes.py',
    'scripts/release-test-policy.py',
    'scripts/release_policy.py',
    'scripts/release-attestation.py',
    'scripts/release-queue.py',
    'scripts/devrec_records.py',
    'scripts/performance/cli.py',
    'scripts/performance/perflab/kernel_guard.py',
)
TRUSTED_ORCHESTRATION_PREFIXES = (
    '.github/actions/',
    '.config/devrec/',
)

HOSTED_RUNNER_LABELS = frozenset({
    'ubuntu-latest',
    'ubuntu-24.04',
    'ubuntu-24.04-8core',
    'macos-latest',
    'macos-15',
})
LINUX_HOSTED_LABELS = frozenset({
    'ubuntu-latest',
    'ubuntu-24.04',
    'ubuntu-24.04-8core',
})
MACOS_HOSTED_LABELS = frozenset({
    'macos-latest',
    'macos-15',
})
TRUSTED_SELF_HOSTED_LABELS = frozenset({
    'self-hosted',
    'macOS',
    'ARM64',
    'macos-release',
})
VALIDATION_CALLER_PREFIX = 'validation / '
PLATFORM_TO_OS_MATRIX = {
    'Linux': 'ubuntu-latest',
    'macOS': 'macos-latest',
}


class AttestationError(ValueError):
    """Fail-closed attestation issuance or verification failure."""


def utc_now():
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def format_iso(ts):
    if ts.tzinfo is None:
        ts = ts.replace(tzinfo=dt.timezone.utc)
    return ts.astimezone(dt.timezone.utc).replace(microsecond=0).isoformat().replace('+00:00', 'Z')


def parse_iso(value):
    if not isinstance(value, str) or not value:
        raise AttestationError(f'invalid ISO timestamp: {value!r}')
    normalized = value[:-1] + '+00:00' if value.endswith('Z') else value
    parsed = dt.datetime.fromisoformat(normalized)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed.astimezone(dt.timezone.utc)


def _is_git_sha(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[0-9a-f]{40}', value))


def _is_sha256_digest(value):
    return isinstance(value, str) and bool(re.fullmatch(r'sha256:[0-9a-f]{64}', value))


def _is_hex64(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[0-9a-f]{64}', value))


def _is_repo(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', value))


def canonical_json_bytes(obj):
    return (json.dumps(obj, indent=2, sort_keys=True) + '\n').encode('utf-8')


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open('rb') as stream:
        for chunk in iter(lambda: stream.read(65536), b''):
            digest.update(chunk)
    return digest.hexdigest()


def is_trusted_orchestration_path(rel_path):
    normalized = rel_path.replace('\\', '/')
    while normalized.startswith('./'):
        normalized = normalized[2:]
    if normalized in TRUSTED_ORCHESTRATION_FILES:
        return True
    return any(normalized.startswith(prefix) for prefix in TRUSTED_ORCHESTRATION_PREFIXES)


def compute_orchestration_digest(root=ROOT):
    """Hash all trusted workflow, local composite action, and policy files on disk."""
    root = Path(root).resolve()
    entries = {}
    for rel in TRUSTED_ORCHESTRATION_FILES:
        full = root / rel
        if full.is_symlink():
            raise AttestationError(f'symlink forbidden in trusted orchestration path: {rel}')
        if full.is_file():
            entries[rel] = sha256_file(full)
    for prefix in TRUSTED_ORCHESTRATION_PREFIXES:
        base = root / prefix.rstrip('/')
        if base.is_symlink():
            raise AttestationError(f'symlink forbidden in trusted orchestration directory: {prefix}')
        if base.is_dir():
            for path in sorted(base.rglob('*')):
                if path.is_symlink():
                    raise AttestationError(f'symlink forbidden under {prefix}: {path.relative_to(root)}')
                if path.is_file():
                    rel = path.relative_to(root).as_posix()
                    entries[rel] = sha256_file(path)
    if not entries:
        raise AttestationError('no trusted orchestration files discovered')
    digest = hashlib.sha256()
    for rel, content_sha in sorted(entries.items()):
        digest.update(rel.encode('utf-8') + b'\0' + content_sha.encode('ascii') + b'\0')
    return 'sha256:' + digest.hexdigest(), entries


def _git_orchestration_tree_map(repo_root, commit_sha):
    if not _is_git_sha(commit_sha):
        raise AttestationError(f'invalid commit SHA for orchestration inspection: {commit_sha!r}')
    paths = [*TRUSTED_ORCHESTRATION_FILES, *(p.rstrip('/') for p in TRUSTED_ORCHESTRATION_PREFIXES)]
    try:
        proc = subprocess.run(
            ['git', 'ls-tree', '-rz', '--full-tree', commit_sha + '^{commit}', '--', *paths],
            cwd=repo_root,
            capture_output=True,
            check=True,
            timeout=30,
        )
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or b'').decode('utf-8', errors='replace').strip()
        raise AttestationError(
            f'uninspectable_orchestration_commit: cannot inspect commit {commit_sha}: {detail}'
        ) from None
    tree_map = {}
    for raw in proc.stdout.split(b'\0'):
        if not raw:
            continue
        meta, path_bytes = raw.split(b'\t', 1)
        mode, kind, oid = meta.decode('utf-8').split()
        rel = path_bytes.decode('utf-8')
        if not is_trusted_orchestration_path(rel):
            continue
        if kind != 'blob' or mode not in ('100644', '100755'):
            raise AttestationError(f'untrusted mode/kind {mode} {kind} at {rel} in {commit_sha}')
        tree_map[rel] = (mode, oid)
    return tree_map


def _git_read_blobs_batch(repo_root, blob_oids):
    """Read git blobs in a single `git cat-file --batch` invocation."""
    unique_oids = sorted(set(blob_oids))
    if not unique_oids:
        return {}
    stdin_bytes = ('\n'.join(unique_oids) + '\n').encode('ascii')
    try:
        proc = subprocess.run(
            ['git', 'cat-file', '--batch'],
            cwd=repo_root,
            input=stdin_bytes,
            capture_output=True,
            check=True,
            timeout=60,
        )
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or b'').decode('utf-8', errors='replace').strip()
        raise AttestationError(f'uninspectable_git_blob: git cat-file --batch failed: {detail}') from None
    data = proc.stdout
    pos = 0
    result = {}
    for expected_oid in unique_oids:
        nl = data.find(b'\n', pos)
        if nl == -1:
            raise AttestationError(f'truncated git cat-file --batch output for {expected_oid}')
        header = data[pos:nl].decode('utf-8')
        pos = nl + 1
        parts = header.split()
        if len(parts) != 3 or parts[1] != 'blob':
            raise AttestationError(f'unexpected git cat-file --batch header: {header!r}')
        oid, _kind, size_str = parts
        size = int(size_str)
        blob = data[pos:pos + size]
        if len(blob) != size:
            raise AttestationError(f'truncated blob body for {oid}')
        pos += size
        if data[pos:pos + 1] != b'\n':
            raise AttestationError(f'missing trailing newline after blob {oid}')
        pos += 1
        result[oid] = blob
    return result


def compute_git_orchestration_digest(repo_root, commit_sha):
    """Compute canonical orchestration digest directly from a git commit object."""
    tree_map = _git_orchestration_tree_map(repo_root, commit_sha)
    if not tree_map:
        raise AttestationError(f'no trusted orchestration files found in commit {commit_sha}')
    blobs = _git_read_blobs_batch(repo_root, [blob_oid for _mode, blob_oid in tree_map.values()])
    entries = {}
    for rel, (_mode, blob_oid) in sorted(tree_map.items()):
        entries[rel] = hashlib.sha256(blobs[blob_oid]).hexdigest()
    digest = hashlib.sha256()
    for rel, content_sha in sorted(entries.items()):
        digest.update(rel.encode('utf-8') + b'\0' + content_sha.encode('ascii') + b'\0')
    return 'sha256:' + digest.hexdigest(), entries


def _git_commit_tree(repo_root, commit_sha):
    if not _is_git_sha(commit_sha):
        raise AttestationError(f'invalid commit SHA for tree inspection: {commit_sha!r}')
    try:
        tree_sha = subprocess.check_output(
            ['git', 'rev-parse', '--verify', f'{commit_sha}^{{tree}}'],
            cwd=repo_root,
            stderr=subprocess.PIPE,
            text=True,
            timeout=30,
        ).strip()
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or '').strip()
        raise AttestationError(
            f'uninspectable_commit_tree: cannot resolve tree for {commit_sha}: {detail}'
        ) from None
    if not _is_git_sha(tree_sha):
        raise AttestationError(f'invalid tree SHA resolved for {commit_sha}: {tree_sha!r}')
    return tree_sha


def verify_executed_tree_matches_candidate(repo_root, executed_sha, candidate_sha, *, label='executed_commit'):
    """Fail closed if an executed commit's tree diverges from candidate_sha^{tree}."""
    candidate_tree = _git_commit_tree(repo_root, candidate_sha)
    executed_tree = _git_commit_tree(repo_root, executed_sha)
    if executed_tree != candidate_tree:
        raise AttestationError(
            f'synthetic_merge_tree_mismatch: {label} {executed_sha} tree {executed_tree} '
            f'!= candidate {candidate_sha} tree {candidate_tree}'
        )
    return candidate_tree


def verify_candidate_orchestration_unchanged(repo_root, candidate_sha, trusted_orchestration_sha):
    """Fail closed if candidate_sha altered any workflow, checkout-local composite action, or policy file."""
    trusted_map = _git_orchestration_tree_map(repo_root, trusted_orchestration_sha)
    candidate_map = _git_orchestration_tree_map(repo_root, candidate_sha)
    if trusted_map != candidate_map:
        added = sorted(set(candidate_map) - set(trusted_map))
        removed = sorted(set(trusted_map) - set(candidate_map))
        changed = sorted(
            path for path in set(trusted_map) & set(candidate_map)
            if trusted_map[path] != candidate_map[path]
        )
        raise AttestationError(
            'untrusted_orchestration_mutation: candidate commit modified trusted workflow, '
            f'checkout-local action, or policy files (added={added}, removed={removed}, changed={changed})'
        )
    digest, entries = compute_git_orchestration_digest(repo_root, trusted_orchestration_sha)
    return digest, entries


def is_admitted_runner(labels):
    """Accept only admitted hosted runners or explicitly scoped macos-release trusted runners."""
    if not isinstance(labels, list) or not labels or not all(isinstance(x, str) and x for x in labels):
        return False
    label_set = set(labels)
    if 'self-hosted' in label_set:
        return 'macos-release' in label_set and label_set <= TRUSTED_SELF_HOSTED_LABELS
    return label_set <= HOSTED_RUNNER_LABELS


def is_admitted_platform_runner(labels, platform):
    """Verify runner labels are admitted AND match the expected validation platform."""
    if not is_admitted_runner(labels):
        return False
    label_set = set(labels)
    if platform == 'Linux':
        return label_set <= LINUX_HOSTED_LABELS
    if platform == 'macOS':
        if 'self-hosted' in label_set:
            return 'macOS' in label_set and 'macos-release' in label_set and label_set <= TRUSTED_SELF_HOSTED_LABELS
        return label_set <= MACOS_HOSTED_LABELS
    return False


_HARNESS_SCRUB_EXACT = frozenset({
    'MINISIGN_SECRET_KEY',
    'AF_ATTESTATION_SIGNING_KEY',
    'AF_ATTESTATION_SIGNING_PASSPHRASE',
    'GH_TOKEN',
    'GITHUB_TOKEN',
    'ACTIONS_ID_TOKEN_REQUEST_TOKEN',
    'ACTIONS_ID_TOKEN_REQUEST_URL',
    'ACTIONS_RUNTIME_TOKEN',
    'ACTIONS_RUNTIME_URL',
    'AF_RELEASE_APP_PRIVATE_KEY',
    'AF_RELEASE_APP_TOKEN',
    'RELEASE_PIN_TOKEN',
})
_HARNESS_SCRUB_SUFFIXES = (
    '_SECRET',
    '_SECRET_KEY',
    '_PRIVATE_KEY',
    '_SIGNING_KEY',
    '_TOKEN',
    '_PASSWORD',
    '_PASSPHRASE',
)


def _scrub_harness_env(base_env):
    """Remove signing keys, OIDC request credentials, and API tokens before invoking harness CLI."""
    cleaned = {}
    for key, value in base_env.items():
        upper = key.upper()
        if upper in _HARNESS_SCRUB_EXACT:
            continue
        if any(upper.endswith(suffix) for suffix in _HARNESS_SCRUB_SUFFIXES):
            continue
        if 'ID_TOKEN' in upper or 'OIDC' in upper:
            continue
        cleaned[key] = value
    return cleaned


def verify_exact_harness(root=ROOT, *, pr_base=None, cli_root=None):
    """Run the real supported exact-release harness preflight (AF_HARNESS_EXACT_RELEASE=true --preflight).

    When `cli_root` is provided, execute `scripts/performance/cli.py` strictly from the
    trusted `cli_root` (e.g. immutable `main`) with `cwd=cli_root` and scrubbed credentials
    while inspecting the candidate checkout `root` via `--root`.
    """
    env = _scrub_harness_env(os.environ)
    env['AF_HARNESS_EXACT_RELEASE'] = 'true'
    if pr_base:
        env['AF_HARNESS_PR_BASE'] = pr_base
    else:
        env.pop('AF_HARNESS_PR_BASE', None)
    script_root = Path(cli_root or root).resolve()
    target_root = Path(root).resolve()
    cmd = [sys.executable, '-I', str(script_root / 'scripts/performance/cli.py'),
           'harness-digest', '--preflight']
    if cli_root is not None and target_root != script_root:
        cmd.extend(['--root', str(target_root)])
    proc = subprocess.run(cmd, cwd=script_root, env=env, capture_output=True, text=True, timeout=180)
    if proc.returncode != 0:
        raise AttestationError(
            f'exact harness preflight failed ({proc.returncode}): {proc.stderr.strip() or proc.stdout.strip()}'
        )
    raw = proc.stdout.strip().splitlines()[-1].strip() if proc.stdout.strip() else ''
    normalized = raw if raw.startswith('sha256:') else ('sha256:' + raw)
    if not _is_sha256_digest(normalized):
        raise AttestationError(f'unexpected harness-digest output: {raw!r}')
    return normalized


def verify_candidate_harness_inventory_digest(repo_root, candidate_sha, expected_harness_digest):
    """Cross-check harness_digest purely from candidate's committed inventory.json git blob."""
    if not _is_git_sha(candidate_sha):
        raise AttestationError(f'invalid candidate_sha for harness inventory check: {candidate_sha!r}')
    if not _is_sha256_digest(expected_harness_digest):
        raise AttestationError(f'invalid expected_harness_digest: {expected_harness_digest!r}')
    inv_path = 'fixtures/performance/kernel-measure/inventory.json'
    try:
        raw = subprocess.check_output(
            ['git', 'show', f'{candidate_sha}:{inv_path}'],
            cwd=repo_root,
            stderr=subprocess.PIPE,
            text=True,
            timeout=30,
        )
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or '').strip()
        raise AttestationError(
            f'missing_candidate_harness_inventory: cannot read {inv_path} at {candidate_sha}: {detail}'
        ) from None
    try:
        doc = json.loads(raw)
    except json.JSONDecodeError as error:
        raise AttestationError(f'invalid_candidate_harness_inventory: {error}') from None
    if not isinstance(doc, dict) or doc.get('schema') != 'af.perf-kernel-inventory/1':
        raise AttestationError('invalid_candidate_harness_inventory: unexpected schema')
    actual = doc.get('harness_digest')
    if not _is_sha256_digest(actual) or actual != expected_harness_digest:
        raise AttestationError(
            f'candidate_harness_inventory_mismatch: committed inventory {actual!r} '
            f'!= verified harness_digest {expected_harness_digest!r}'
        )
    return actual


def _unwrap_collection(raw, items_key, label):
    """Accept either a plain list or a {total_count, <items_key>} page envelope; fail closed on mismatch."""
    if isinstance(raw, list):
        return raw
    if isinstance(raw, dict):
        items = raw.get(items_key)
        total = raw.get('total_count')
        if not isinstance(items, list):
            raise AttestationError(f'{label} must contain a list under {items_key!r}')
        if type(total) is not int or total < 0:
            raise AttestationError(f'{label} missing non-negative integer total_count')
        if len(items) != total:
            raise AttestationError(
                f'api_pagination_count_mismatch: {label} has {len(items)} {items_key}, '
                f'expected total_count={total}'
            )
        return items
    raise AttestationError(f'{label} must be a list')


def fetch_paginated_github_collection(endpoint, items_key, *, api_paginate_slurp=None):
    """Fetch all pages of a GitHub Actions collection via `gh api --paginate --slurp` and assert total_count."""
    if not isinstance(endpoint, str) or not endpoint:
        raise AttestationError(f'invalid API endpoint: {endpoint!r}')
    if not isinstance(items_key, str) or not items_key:
        raise AttestationError(f'invalid items_key: {items_key!r}')

    def default_paginate_slurp(ep):
        raw = subprocess.check_output(
            ['gh', 'api', '--paginate', '--slurp', ep],
            text=True,
            timeout=120,
        )
        return json.loads(raw)

    fetch = api_paginate_slurp or default_paginate_slurp
    pages = fetch(endpoint)
    if not isinstance(pages, list) or not pages:
        raise AttestationError(f'api_pagination_empty_response: {endpoint} returned no pages')

    expected_total = None
    items = []
    seen_ids = set()
    for page_index, page in enumerate(pages, start=1):
        if not isinstance(page, dict):
            raise AttestationError(
                f'api_pagination_malformed_page: {endpoint} page {page_index} is not an object'
            )
        total = page.get('total_count')
        if type(total) is not int or total < 0:
            raise AttestationError(
                f'api_pagination_missing_total_count: {endpoint} page {page_index} total_count={total!r}'
            )
        if expected_total is None:
            expected_total = total
        elif total != expected_total:
            raise AttestationError(
                f'api_pagination_total_count_changed: {endpoint} page {page_index} reported '
                f'total_count={total}, previously {expected_total}'
            )
        page_items = page.get(items_key)
        if not isinstance(page_items, list):
            raise AttestationError(
                f'api_pagination_malformed_items: {endpoint} page {page_index} missing list {items_key!r}'
            )
        for item in page_items:
            if not isinstance(item, dict):
                raise AttestationError(
                    f'api_pagination_malformed_item: {endpoint} page {page_index} has non-object entry'
                )
            item_id = item.get('id')
            if item_id is not None:
                if item_id in seen_ids:
                    raise AttestationError(
                        f'api_pagination_duplicate_item_id: {endpoint} returned duplicate {items_key} id={item_id!r}'
                    )
                seen_ids.add(item_id)
            items.append(item)

    if len(items) != expected_total:
        raise AttestationError(
            f'api_pagination_count_mismatch: {endpoint} returned {len(items)} {items_key}, '
            f'expected total_count={expected_total}'
        )
    return items


def fetch_run_attempt_jobs(repository, run_id, attempt, *, api_paginate_slurp=None):
    """Fetch complete paginated jobs for a specific run attempt and assert total_count."""
    if not _is_repo(repository):
        raise AttestationError(f'invalid repository: {repository!r}')
    if type(run_id) is not int or run_id < 1:
        raise AttestationError(f'invalid run_id: {run_id!r}')
    if type(attempt) is not int or attempt < 1:
        raise AttestationError(f'invalid attempt: {attempt!r}')
    endpoint = f'repos/{repository}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100'
    return fetch_paginated_github_collection(
        endpoint, 'jobs', api_paginate_slurp=api_paginate_slurp
    )


def fetch_run_artifacts(repository, run_id, *, api_paginate_slurp=None):
    """Fetch complete paginated artifacts for a workflow run and assert total_count."""
    if not _is_repo(repository):
        raise AttestationError(f'invalid repository: {repository!r}')
    if type(run_id) is not int or run_id < 1:
        raise AttestationError(f'invalid run_id: {run_id!r}')
    endpoint = f'repos/{repository}/actions/runs/{run_id}/artifacts?per_page=100'
    return fetch_paginated_github_collection(
        endpoint, 'artifacts', api_paginate_slurp=api_paginate_slurp
    )


def derive_producer_job_inputs(jobs_by_attempt, current_attempt, required_targets, selected_classes,
                               *, required_platforms=tc.REQUIRED_RELEASE_PLATFORMS):
    """Derive complete required job names, target->job_id map, and verified platform matrix.

    Enforces the explicit required validation job set (base, every selected class,
    container-probes when e2e is selected, telemetry smokes when perf is selected, and check)
    in addition to retaining EVERY observed job across attempts 1..=current_attempt so failed
    jobs are never dropped. Computes verified_matrix strictly per (platform, class) from
    matching successful validation jobs on admitted platform runners—never from unrelated
    build, lint, or nobuild jobs.
    """
    if type(current_attempt) is not int or current_attempt < 1:
        raise AttestationError('current_attempt must be a positive integer')
    selected = sorted(set(selected_classes))
    if not selected or any(cls not in tc.CLASSES for cls in selected):
        raise AttestationError(f'invalid selected_classes: {selected_classes!r}')
    platforms = tuple(required_platforms)
    if not platforms or any(p not in PLATFORM_TO_OS_MATRIX for p in platforms):
        raise AttestationError(f'invalid required_platforms: {required_platforms!r}')

    all_names = set()
    observed_by_name = {}
    latest_by_name = {}
    for attempt in range(1, current_attempt + 1):
        raw_jobs = jobs_by_attempt.get(attempt)
        if raw_jobs is None:
            raw_jobs = jobs_by_attempt.get(str(attempt), [])
        jobs = _unwrap_collection(raw_jobs, 'jobs', f'jobs list for attempt {attempt}')
        for job in jobs:
            if not isinstance(job, dict) or not isinstance(job.get('name'), str) or not job['name']:
                raise AttestationError(f'malformed job entry in attempt {attempt}')
            name = job['name']
            all_names.add(name)
            observed_by_name.setdefault(name, []).append(job)
            latest_by_name[name] = (attempt, job)
    if not all_names:
        raise AttestationError('no producing jobs observed across attempts')

    job_id_by_target = {}
    for target in sorted(set(required_targets)):
        matches = [
            job for name, (_att, job) in latest_by_name.items()
            if target in name and ('build' in name.lower())
        ]
        if len(matches) != 1:
            raise AttestationError(
                f'missing_or_ambiguous_target_build_job: expected 1 build job for {target}, found {len(matches)}'
            )
        job_id_by_target[target] = matches[0]['id']

    caller_prefix = (
        VALIDATION_CALLER_PREFIX
        if any(name.startswith(VALIDATION_CALLER_PREFIX) for name in latest_by_name)
        else ''
    )

    def lookup_validation_job(base_name):
        matches = [
            name for name in latest_by_name
            if name in (base_name, VALIDATION_CALLER_PREFIX + base_name)
        ]
        if len(matches) > 1:
            raise AttestationError(
                f'ambiguous_validation_job: multiple jobs match {base_name!r}: {sorted(matches)}'
            )
        if len(matches) == 1:
            return matches[0], latest_by_name[matches[0]][1]
        return caller_prefix + base_name, None

    def job_passed_on_platform(job, platform):
        return (
            job is not None
            and job.get('status') == 'completed'
            and job.get('conclusion') == 'success'
            and is_admitted_platform_runner(job.get('labels'), platform)
        )

    required_validation_names = set()
    for platform in platforms:
        os_name = PLATFORM_TO_OS_MATRIX[platform]
        base_name, _ = lookup_validation_job(f'base ({os_name})')
        check_name, _ = lookup_validation_job(f'check ({os_name})')
        required_validation_names.add(base_name)
        required_validation_names.add(check_name)
        for cls in selected:
            cls_name, _ = lookup_validation_job(f'class {cls} ({os_name})')
            required_validation_names.add(cls_name)

    container_probes_ok = True
    if 'e2e' in selected:
        cp_name, cp_job = lookup_validation_job('container-probes')
        required_validation_names.add(cp_name)
        container_probes_ok = job_passed_on_platform(cp_job, 'Linux')

    telemetry_smokes_ok = True
    if 'perf' in selected:
        tb_name, tb_job = lookup_validation_job('telemetry-build-smoke')
        tr_name, tr_job = lookup_validation_job('telemetry-runtime-smoke')
        required_validation_names.add(tb_name)
        required_validation_names.add(tr_name)
        telemetry_smokes_ok = (
            job_passed_on_platform(tb_job, 'Linux')
            and job_passed_on_platform(tr_job, 'Linux')
        )

    # Determine verified (platform, class) coverage strictly from matching validation jobs.
    verified_matrix = {}
    for platform in platforms:
        os_name = PLATFORM_TO_OS_MATRIX[platform]
        _, base_job = lookup_validation_job(f'base ({os_name})')
        _, check_job = lookup_validation_job(f'check ({os_name})')
        if not (job_passed_on_platform(base_job, platform)
                and job_passed_on_platform(check_job, platform)):
            continue
        verified_classes = []
        for cls in selected:
            _, cls_job = lookup_validation_job(f'class {cls} ({os_name})')
            if not job_passed_on_platform(cls_job, platform):
                continue
            if cls == 'e2e' and not container_probes_ok:
                continue
            if cls == 'perf' and not telemetry_smokes_ok:
                continue
            verified_classes.append(cls)
        if verified_classes:
            verified_matrix[platform] = sorted(verified_classes)

    if not verified_matrix:
        raise AttestationError(
            'no_verified_platform_classes: no platform completed base, check, and required class validation jobs'
        )

    # GitHub Actions returns unselected conditional validation jobs (telemetry smokes on
    # non-perf runs, container-probes on non-e2e runs) with conclusion='skipped'. Exclude
    # them only when unselected AND skipped in every observed attempt; any failed/executed
    # job or skipped required job is always retained so verification fails closed.
    unselected_conditional_base_names = set()
    if 'e2e' not in selected:
        unselected_conditional_base_names.add('container-probes')
    if 'perf' not in selected:
        unselected_conditional_base_names.update(('telemetry-build-smoke', 'telemetry-runtime-smoke'))

    retained_observed_names = set()
    for name in all_names:
        base_name = (
            name[len(VALIDATION_CALLER_PREFIX):]
            if name.startswith(VALIDATION_CALLER_PREFIX)
            else name
        )
        if (base_name in unselected_conditional_base_names
                and all(j.get('status') == 'completed' and j.get('conclusion') == 'skipped'
                        for j in observed_by_name[name])):
            continue
        retained_observed_names.add(name)

    return sorted(retained_observed_names | required_validation_names), job_id_by_target, verified_matrix


MERGE_GROUP_BRANCH_RE = re.compile(
    r'^gh-readonly-queue/(?P<base>.+)/pr-(?P<number>[1-9][0-9]*)-(?P<base_sha>[0-9a-f]{7,40})$'
)


def _discover_merge_group_git_commits(repo_root, candidate_sha, *, base_hint=None, trusted_base_sha=None):
    """Collect commit SHAs introduced on top of base for an ephemeral merge_group commit."""
    repo_root = Path(repo_root)
    base_commit = None
    for candidate_base in (base_hint, trusted_base_sha):
        if not candidate_base:
            continue
        probe = subprocess.run(
            ['git', 'rev-parse', '--verify', '--quiet', f'{candidate_base}^{{commit}}'],
            cwd=repo_root,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if probe.returncode == 0 and _is_git_sha(probe.stdout.strip()):
            base_commit = probe.stdout.strip()
            break

    rev_range = f'{base_commit}..{candidate_sha}' if base_commit else candidate_sha
    max_args = ['-n', '32'] if not base_commit else []
    proc = subprocess.run(
        ['git', 'rev-list', '--parents', *max_args, rev_range],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        return []
    discovered = []
    seen = {candidate_sha}
    if base_commit:
        seen.add(base_commit)
    for line in proc.stdout.splitlines():
        parts = line.strip().split()
        if not parts:
            continue
        commit_oid = parts[0]
        parents = parts[1:]
        # Non-first parents of merge commits directly identify each merged PR head commit.
        for parent in parents[1:]:
            if _is_git_sha(parent) and parent not in seen:
                seen.add(parent)
                discovered.append(parent)
        if base_commit and _is_git_sha(commit_oid) and commit_oid not in seen:
            seen.add(commit_oid)
            discovered.append(commit_oid)
    return discovered


def verify_and_extract_artifact_zip(zip_path, *, expected_name, api_digest=None, dest_dir=None):
    """Verify GitHub's outer `.zip` artifact digest and extract its single inner file."""
    zip_path = Path(zip_path)
    if not zip_path.is_file():
        raise AttestationError(f'missing_artifact_zip: {zip_path}')
    zip_sha256 = sha256_file(zip_path)
    if isinstance(api_digest, str) and api_digest:
        expected_api_digest = 'sha256:' + zip_sha256
        if api_digest != expected_api_digest and api_digest != zip_sha256:
            raise AttestationError(
                f'artifact_zip_digest_mismatch: {expected_name} outer zip sha256 '
                f'{zip_sha256} != API {api_digest}'
            )
    try:
        with zipfile.ZipFile(zip_path) as zf:
            members = [m for m in zf.namelist() if not m.endswith('/')]
            if members != [expected_name]:
                raise AttestationError(
                    f'unexpected_artifact_layout: {zip_path.name} has members {members!r}, '
                    f'expected [{expected_name!r}]'
                )
            inner_bytes = zf.read(expected_name)
    except zipfile.BadZipFile as error:
        raise AttestationError(f'corrupt_artifact_zip: {zip_path.name}: {error}') from None
    inner_sha256 = hashlib.sha256(inner_bytes).hexdigest()
    inner_size = len(inner_bytes)
    if dest_dir is not None:
        dest_path = Path(dest_dir) / expected_name
        dest_path.parent.mkdir(parents=True, exist_ok=True)
        dest_path.write_bytes(inner_bytes)
    return {
        'zip_sha256': zip_sha256,
        'tarball_sha256': inner_sha256,
        'size_bytes': inner_size,
    }


def extract_executed_validation_plan(artifacts_metadata, jobs_by_attempt, run_id, candidate_sha,
                                     *, current_attempt, artifact_zip_dir=None, artifact_fetcher=None,
                                     repository=None):
    """Load and verify the immutable `validation-plan-{attempt}` artifact executed by CI."""
    resolve_attempt = None
    for attempt in range(1, current_attempt + 1):
        raw_jobs = jobs_by_attempt.get(attempt)
        if raw_jobs is None:
            raw_jobs = jobs_by_attempt.get(str(attempt), [])
        jobs = _unwrap_collection(raw_jobs, 'jobs', f'jobs list for attempt {attempt}')
        for job in jobs:
            if not isinstance(job, dict):
                continue
            name = job.get('name', '')
            if name in ('resolve', VALIDATION_CALLER_PREFIX + 'resolve'):
                if job.get('status') == 'completed' and job.get('conclusion') == 'success':
                    resolve_attempt = attempt
    if resolve_attempt is None:
        raise AttestationError('missing_resolve_job: producing run has no successful validation resolve job')

    expected_artifact_name = f'validation-plan-{resolve_attempt}'
    artifacts_list = _unwrap_collection(artifacts_metadata, 'artifacts', 'artifacts_metadata')
    matches = []
    for artifact in artifacts_list:
        if not isinstance(artifact, dict) or artifact.get('name') != expected_artifact_name:
            continue
        if artifact.get('expired'):
            raise AttestationError(f'expired_artifact: {expected_artifact_name}')
        origin = artifact.get('workflow_run') or {}
        if origin.get('id') != run_id:
            raise AttestationError(
                f"substituted_artifact_producer: {expected_artifact_name} belongs to run {origin.get('id')}, not {run_id}"
            )
        if origin.get('head_sha') != candidate_sha:
            raise AttestationError(
                f"artifact_head_sha_mismatch: {expected_artifact_name} head_sha {origin.get('head_sha')!r} != {candidate_sha!r}"
            )
        matches.append(artifact)
    if len(matches) != 1:
        raise AttestationError(
            f'missing_or_duplicate_validation_plan_artifact: expected 1 {expected_artifact_name}, found {len(matches)}'
        )
    artifact = matches[0]
    artifact_id = artifact.get('id')
    if type(artifact_id) is not int or artifact_id < 1:
        raise AttestationError(f'invalid artifact_id for {expected_artifact_name}')

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        if artifact_zip_dir is not None and (Path(artifact_zip_dir) / f'{artifact_id}.zip').is_file():
            zip_path = Path(artifact_zip_dir) / f'{artifact_id}.zip'
        elif artifact_fetcher is not None:
            zip_path = tmp_dir / f'{artifact_id}.zip'
            artifact_fetcher(repository, artifact_id, zip_path)
        else:
            raise AttestationError(
                f'missing_validation_plan_zip: cannot locate {artifact_id}.zip for {expected_artifact_name}'
            )
        verify_and_extract_artifact_zip(
            zip_path,
            expected_name='plan.json',
            api_digest=artifact.get('digest'),
            dest_dir=tmp_dir,
        )
        plan = json.loads((tmp_dir / 'plan.json').read_text(encoding='utf-8'))
    try:
        return tc.validate_plan(plan)
    except (ValueError, KeyError, TypeError) as error:
        raise AttestationError(f'invalid_executed_validation_plan: {error}') from None


def resolve_candidate_prs(run_metadata, repository, candidate_sha, *,
                          api_get=None, repo_root=None, trusted_base_sha=None,
                          executed_plan=None, expected_catalog_sha256=None):
    """Resolve unambiguous PR provenance, enforce repo/base/head checks, and bind CI-time labels.

    - Resolves ephemeral `merge_group` commits via `head_branch` (`gh-readonly-queue/main/pr-<N>-...`),
      git commit lineage / merge parents, and `/commits/{sha}/pulls` so multi-PR merge groups are
      never obscured and ephemeral merge-queue SHAs still resolve cleanly.
    - Enforces `base.repo == repository`, `head.repo == repository` (no forks), `base.ref == 'main'`,
      and (for `pull_request`) exact `head.sha == candidate_sha` and `head.ref` matching `release/v*`.
    - When `executed_plan` (from the producing run's immutable `validation-plan-{attempt}` artifact)
      is provided, binds attested labels strictly to the immutable CI-time plan and fails closed if
      live PR labels mutated post-CI or disagree with what CI actually executed.
    """
    if not _is_repo(repository):
        raise AttestationError(f'invalid repository: {repository!r}')
    if not _is_git_sha(candidate_sha):
        raise AttestationError(f'invalid candidate_sha: {candidate_sha!r}')

    def default_api_get(endpoint):
        raw = subprocess.check_output(['gh', 'api', endpoint], text=True, timeout=60)
        return json.loads(raw)

    fetch = api_get or default_api_get
    event = run_metadata.get('event')
    pr_number_set = set()

    raw_prs = run_metadata.get('pull_requests') or []
    if not isinstance(raw_prs, list):
        raise AttestationError('malformed pull request list in run_metadata')
    for p in raw_prs:
        if isinstance(p, dict) and p.get('number'):
            pr_number_set.add(int(p['number']))

    if not pr_number_set:
        commit_prs = fetch(f'repos/{repository}/commits/{candidate_sha}/pulls?per_page=100')
        if not isinstance(commit_prs, list):
            raise AttestationError('malformed pull request list for candidate_sha')
        if len(commit_prs) >= 100:
            raise AttestationError('pr_list_truncated: commit pull request response hit page limit')
        for p in commit_prs:
            if isinstance(p, dict) and p.get('number'):
                pr_number_set.add(int(p['number']))

    if event == 'merge_group':
        head_branch = str(run_metadata.get('head_branch') or '')
        base_hint = None
        if head_branch:
            m = MERGE_GROUP_BRANCH_RE.fullmatch(head_branch)
            if m:
                if m.group('base') != 'main':
                    raise AttestationError(
                        f"untrusted_merge_group_base: head_branch base {m.group('base')!r} != 'main'"
                    )
                pr_number_set.add(int(m.group('number')))
                base_hint = m.group('base_sha')
            elif head_branch.startswith('gh-readonly-queue/'):
                raise AttestationError(
                    f'unrecognized_merge_group_branch: {head_branch!r}'
                )
        if repo_root is not None:
            for parent_sha in _discover_merge_group_git_commits(
                repo_root, candidate_sha, base_hint=base_hint, trusted_base_sha=trusted_base_sha
            ):
                parent_prs = fetch(f'repos/{repository}/commits/{parent_sha}/pulls?per_page=100')
                if isinstance(parent_prs, list):
                    if len(parent_prs) >= 100:
                        raise AttestationError('pr_list_truncated: parent commit pull request response hit page limit')
                    for p in parent_prs:
                        if isinstance(p, dict) and p.get('number'):
                            pr_number_set.add(int(p['number']))
        elif not pr_number_set:
            commit_obj = fetch(f'repos/{repository}/commits/{candidate_sha}')
            parents = (commit_obj.get('parents') or []) if isinstance(commit_obj, dict) else []
            for parent in parents[1:] if len(parents) > 1 else parents:
                parent_sha = (parent or {}).get('sha')
                if _is_git_sha(parent_sha):
                    parent_prs = fetch(f'repos/{repository}/commits/{parent_sha}/pulls?per_page=100')
                    if isinstance(parent_prs, list):
                        if len(parent_prs) >= 100:
                            raise AttestationError('pr_list_truncated: parent commit pull request response hit page limit')
                        for p in parent_prs:
                            if isinstance(p, dict) and p.get('number'):
                                pr_number_set.add(int(p['number']))

    pr_numbers = sorted(pr_number_set)
    if not pr_numbers:
        raise AttestationError(
            'cannot resolve unambiguous PR provenance for candidate_sha; refusing attestation'
        )
    if event == 'pull_request' and len(pr_numbers) != 1:
        raise AttestationError(
            f'ambiguous_pr_provenance: pull_request run resolved {pr_numbers}, expected exactly 1 PR'
        )

    full_prs = []
    for num in pr_numbers:
        pr_obj = fetch(f'repos/{repository}/pulls/{num}')
        if not isinstance(pr_obj, dict) or int(pr_obj.get('number', 0)) != num:
            raise AttestationError(f'malformed pull request response for PR #{num}')
        if not isinstance(pr_obj.get('labels'), list):
            raise AttestationError(f'pull request #{num} response missing authoritative labels list')
        base = pr_obj.get('base') or {}
        head = pr_obj.get('head') or {}
        base_ref = base.get('ref')
        base_repo = (base.get('repo') or {}).get('full_name')
        head_repo = (head.get('repo') or {}).get('full_name')
        head_sha = head.get('sha')
        head_ref = head.get('ref')
        if base_ref != 'main':
            raise AttestationError(f"untrusted_pr_base: PR #{num} targets {base_ref!r}, expected 'main'")
        if base_repo != repository:
            raise AttestationError(
                f'untrusted_pr_base_repo: PR #{num} base repo {base_repo!r} != {repository!r}'
            )
        if head_repo != repository:
            raise AttestationError(
                f'untrusted_pr_head_repo: PR #{num} head repo {head_repo!r} != {repository!r}'
            )
        if not _is_git_sha(head_sha):
            raise AttestationError(f'invalid_pr_head_sha: PR #{num} head sha {head_sha!r}')
        if not isinstance(head_ref, str) or not head_ref:
            raise AttestationError(f'invalid_pr_head_ref: PR #{num} missing head ref')
        if event == 'pull_request':
            if head_sha != candidate_sha:
                raise AttestationError(
                    f'pr_head_sha_mismatch: PR #{num} head sha {head_sha} != candidate {candidate_sha}'
                )
            run_head_branch = run_metadata.get('head_branch')
            if run_head_branch and head_ref != run_head_branch:
                raise AttestationError(
                    f'pr_head_ref_mismatch: PR #{num} head ref {head_ref!r} != run head_branch {run_head_branch!r}'
                )
            if not head_ref.startswith('release/v'):
                raise AttestationError(
                    f'non_release_pr_head_ref: PR #{num} head ref {head_ref!r} must start with release/v'
                )
        full_prs.append(pr_obj)

    live_labels = sorted({
        lbl['name']
        for pr in full_prs
        for lbl in pr['labels']
        if isinstance(lbl, dict) and isinstance(lbl.get('name'), str) and lbl['name']
    })

    if executed_plan is not None:
        expected_cat = expected_catalog_sha256 or hashlib.sha256(tc.catalog_bytes()).hexdigest()
        raw_cat = executed_plan.get('catalog_sha256') if isinstance(executed_plan, dict) else None
        if raw_cat != expected_cat:
            raise AttestationError(
                f'executed_plan_catalog_mismatch: CI executed catalog_sha256 {raw_cat!r} '
                f'!= trusted {expected_cat!r}'
            )
        try:
            validated_plan = tc.validate_plan(executed_plan)
        except (ValueError, KeyError, TypeError) as error:
            raise AttestationError(f'invalid_executed_validation_plan: {error}') from None
        expected_context = 'merge_group' if event == 'merge_group' else 'release_pr'
        if validated_plan['context'] != expected_context:
            raise AttestationError(
                f"executed_plan_context_mismatch: plan context {validated_plan['context']!r} != {expected_context!r}"
            )
        if event == 'merge_group':
            if validated_plan['sha'] != candidate_sha:
                raise AttestationError(
                    f"executed_plan_sha_mismatch: merge_group plan sha {validated_plan['sha']!r} != {candidate_sha!r}"
                )
        else:
            pr_head_ref = (full_prs[0].get('head') or {}).get('ref')
            if validated_plan['version'] is not None and pr_head_ref != 'release/v' + validated_plan['version']:
                raise AttestationError(
                    f"executed_plan_version_mismatch: PR head ref {pr_head_ref!r} != "
                    f"'release/v{validated_plan['version']}'"
                )
            plan_sha = validated_plan['sha']
            if not _is_git_sha(plan_sha):
                raise AttestationError(
                    f'executed_plan_sha_mismatch: pull_request plan sha {plan_sha!r} is not a valid commit SHA'
                )
            ref_wf_shas = sorted({
                wf.get('sha')
                for wf in (run_metadata.get('referenced_workflows') or [])
                if isinstance(wf, dict) and _is_git_sha(wf.get('sha'))
            })
            if ref_wf_shas and plan_sha != candidate_sha and plan_sha not in ref_wf_shas:
                raise AttestationError(
                    f'executed_plan_sha_mismatch: pull_request plan sha {plan_sha} matches neither '
                    f'candidate {candidate_sha} nor referenced workflow SHAs {ref_wf_shas}'
                )
            if plan_sha != candidate_sha:
                if repo_root is None:
                    raise AttestationError(
                        f'synthetic_merge_tree_unverifiable: repo_root required to verify executed_plan '
                        f'sha {plan_sha} tree matches candidate {candidate_sha}'
                    )
                verify_executed_tree_matches_candidate(
                    repo_root, plan_sha, candidate_sha, label='executed_plan'
                )
        immutable_labels = list(validated_plan['labels'])
        if event == 'pull_request':
            if live_labels != immutable_labels:
                raise AttestationError(
                    f'post_ci_label_mutation: live PR labels {live_labels!r} differ from '
                    f'immutable CI executed plan labels {immutable_labels!r}'
                )
            resolved_from_trusted = tc.resolve(
                immutable_labels, 'release_pr', validated_plan['sha'], validated_plan['version']
            )
            if (resolved_from_trusted['catalog_sha256'] != validated_plan['catalog_sha256']
                    or resolved_from_trusted['selected'] != validated_plan['selected']
                    or resolved_from_trusted['profile'] != validated_plan['profile']):
                raise AttestationError(
                    'executed_plan_selection_mismatch: pull_request executed CI plan differs '
                    'from trusted resolution'
                )
            labels = immutable_labels
        else:
            # merge_group CI executes without PR labels in the webhook payload; refuse if any
            # live PR carries selection labels that alter or exceed the executed plan.
            if tc._selection_labels(live_labels) != tc._selection_labels(immutable_labels):
                raise AttestationError(
                    f'executed_plan_label_mismatch: merge_group PR selection labels '
                    f'{tc._selection_labels(live_labels)!r} differ from immutable CI executed plan '
                    f'{tc._selection_labels(immutable_labels)!r}'
                )
            resolved_from_live = tc.resolve(
                live_labels, 'merge_group', validated_plan['sha'], validated_plan['version']
            )
            if (resolved_from_live['catalog_sha256'] != validated_plan['catalog_sha256']
                    or resolved_from_live['selected'] != validated_plan['selected']
                    or resolved_from_live['profile'] != validated_plan['profile']):
                raise AttestationError(
                    'executed_plan_selection_mismatch: merge_group PR labels resolve differently from executed CI plan'
                )
            labels = live_labels
    else:
        labels = live_labels

    merge_group_members = []
    if event == 'merge_group':
        for pr in full_prs:
            pr_labels = sorted({
                lbl['name']
                for lbl in pr['labels']
                if isinstance(lbl, dict) and isinstance(lbl.get('name'), str) and lbl['name']
            })
            merge_group_members.append({
                'number': int(pr['number']),
                'head_sha': (pr.get('head') or {}).get('sha', ''),
                'head_ref': (pr.get('head') or {}).get('ref', ''),
                'base_ref': (pr.get('base') or {}).get('ref', ''),
                'labels': pr_labels,
            })
    return {
        'pr_numbers': pr_numbers,
        'prs': full_prs,
        'labels': labels,
        'merge_group_members': merge_group_members,
    }


def compute_devrec_digest(root=ROOT):
    """Compute canonical digest over reviewed DevRec PR/release validation policy."""
    projected = devrec_records.project(Path(root))
    pr_val = release_policy.pr_validation(Path(root), tc.catalog_bytes, projected)
    matrix = release_policy.build_matrix(Path(root), projected=projected)
    payload = {'pr_validation': pr_val, 'build_matrix': matrix}
    raw = json.dumps(payload, sort_keys=True, separators=(',', ':')).encode('utf-8')
    return 'sha256:' + hashlib.sha256(raw).hexdigest()


def _extract_git_paths(repo_root, commit_sha, paths, dest_dir):
    """Extract exact committed paths from commit_sha into dest_dir without mutating working tree."""
    if not _is_git_sha(commit_sha):
        raise AttestationError(f'invalid commit SHA for archive extraction: {commit_sha!r}')
    if not paths:
        return
    try:
        proc = subprocess.run(
            ['git', 'ls-tree', '-rz', '--full-tree', commit_sha + '^{commit}', '--', *paths],
            cwd=repo_root,
            capture_output=True,
            check=True,
            timeout=30,
        )
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or b'').decode('utf-8', errors='replace').strip()
        raise AttestationError(
            f'uninspectable_commit_paths: cannot inspect {paths!r} in {commit_sha}: {detail}'
        ) from None
    entries = []
    for raw in proc.stdout.split(b'\0'):
        if not raw:
            continue
        meta, path_bytes = raw.split(b'\t', 1)
        mode, kind, oid = meta.decode('utf-8').split()
        rel = path_bytes.decode('utf-8')
        if kind != 'blob' or mode not in ('100644', '100755') or not devrec_records.relative(rel):
            raise AttestationError(f'untrusted mode/kind/path {mode} {kind} {rel!r} in {commit_sha}')
        entries.append((rel, oid))
    blobs = _git_read_blobs_batch(repo_root, [oid for _, oid in entries])
    dest_root = Path(dest_dir)
    for rel, oid in entries:
        out_path = dest_root / rel
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_bytes(blobs[oid])


def compute_git_devrec_digest(repo_root, commit_sha):
    """Compute canonical DevRec policy digest directly from a committed git tree."""
    with tempfile.TemporaryDirectory(prefix='af-git-devrec-') as tmp:
        stage = Path(tmp).resolve()
        _extract_git_paths(repo_root, commit_sha, ['.config/devrec'], stage)
        if not (stage / '.config/devrec').is_dir():
            raise AttestationError(f'missing_devrec_state: commit {commit_sha} has no .config/devrec directory')
        projected = devrec_records.project(stage)
        membership = devrec_records.bodies(projected, 'release-pr-input')
        file_paths = sorted(
            path for path, kind in membership.items()
            if kind == 'file' and devrec_records.relative(path) and ':' not in path
        )
        if file_paths:
            _extract_git_paths(repo_root, commit_sha, file_paths, stage)
        return compute_devrec_digest(stage)


def verify_candidate_devrec_digest(repo_root, commit_sha, expected_devrec_digest, *, label='candidate'):
    """Fail closed if commit_sha's projected DevRec validation/release policy differs from expected."""
    if not _is_sha256_digest(expected_devrec_digest):
        raise AttestationError(f'invalid expected_devrec_digest: {expected_devrec_digest!r}')
    actual_digest = compute_git_devrec_digest(repo_root, commit_sha)
    if actual_digest != expected_devrec_digest:
        raise AttestationError(
            f'candidate_devrec_digest_mismatch: {label} {commit_sha} devrec_digest '
            f'{actual_digest} != trusted {expected_devrec_digest}'
        )
    return actual_digest


def verify_producing_jobs(jobs_by_attempt, required_job_names, current_attempt):
    """Apply B4 attempt-ledger semantics and reject forged/duplicate/untrusted producing jobs."""
    if type(current_attempt) is not int or current_attempt < 1:
        raise AttestationError('current_attempt must be a positive integer')
    if not required_job_names:
        raise AttestationError('required_job_names must be non-empty')
    required_set = set(required_job_names)

    # Check every attempt 1..=current_attempt for duplicate/forged same-name jobs
    latest_by_name = {}
    for attempt in range(1, current_attempt + 1):
        raw_jobs = jobs_by_attempt.get(attempt)
        if raw_jobs is None:
            raw_jobs = jobs_by_attempt.get(str(attempt), [])
        jobs = _unwrap_collection(raw_jobs, 'jobs', f'jobs list for attempt {attempt}')
        counts = Counter(j.get('name') for j in jobs if isinstance(j, dict))
        duplicates = sorted(name for name, cnt in counts.items() if cnt > 1)
        if duplicates:
            raise AttestationError(
                f'forged_duplicate_job_name: attempt {attempt} contains duplicate jobs: {duplicates}'
            )
        for job in jobs:
            if not isinstance(job, dict) or not isinstance(job.get('name'), str) or not job['name']:
                raise AttestationError(f'malformed job entry in attempt {attempt}')
            latest_by_name[job['name']] = (attempt, job)

    verified_jobs = []
    for name in sorted(required_set):
        if name not in latest_by_name:
            raise AttestationError(f'missing_required_job: required job {name!r} never executed')
        attempt, job = latest_by_name[name]
        if job.get('status') != 'completed' or job.get('conclusion') != 'success':
            raise AttestationError(
                f'job_not_successful: latest attempt {attempt} of {name!r} has '
                f"status={job.get('status')!r}, conclusion={job.get('conclusion')!r}"
            )
        labels = job.get('labels')
        if not is_admitted_runner(labels):
            raise AttestationError(
                f'untrusted_runner_label: job {name!r} ran on unadmitted runner labels {labels!r}'
            )
        job_id = job.get('id')
        if type(job_id) is not int or job_id < 1:
            raise AttestationError(f'invalid job id for {name!r}: {job_id!r}')
        verified_jobs.append({
            'name': name,
            'job_id': job_id,
            'run_attempt': attempt,
            'runner_labels': sorted(set(labels)),
            'conclusion': 'success',
        })
    return verified_jobs


def validate_producer_run_metadata(run_metadata, repository, *, expected_commit_sha=None):
    """Authenticate producing workflow run metadata before any candidate checkout or execution."""
    if not isinstance(run_metadata, dict):
        raise AttestationError('run_metadata must be an object')
    run_repo = (run_metadata.get('repository') or {}).get('full_name')
    head_repo = (run_metadata.get('head_repository') or {}).get('full_name')
    if run_repo != repository:
        raise AttestationError(f'substituted_producer_repo: run repo {run_repo!r} != {repository!r}')
    if head_repo != repository:
        raise AttestationError(f'untrusted_fork_producer: head_repository {head_repo!r} != {repository!r}')
    event = run_metadata.get('event')
    if event not in ALLOWED_PRODUCER_EVENTS:
        raise AttestationError(f'untrusted_producer_event: {event!r} not in {sorted(ALLOWED_PRODUCER_EVENTS)}')
    head_sha = run_metadata.get('head_sha')
    if not _is_git_sha(head_sha):
        raise AttestationError(f'invalid producer head_sha: {head_sha!r}')
    if expected_commit_sha is not None and head_sha != expected_commit_sha:
        raise AttestationError(f'producer head_sha {head_sha!r} != {expected_commit_sha!r}')
    if run_metadata.get('status') != 'completed' or run_metadata.get('conclusion') != 'success':
        raise AttestationError('producing workflow run did not complete with success')
    run_id = run_metadata.get('id')
    run_attempt = run_metadata.get('run_attempt', 1)
    if type(run_id) is not int or run_id < 1:
        raise AttestationError(f'invalid producing run_id: {run_id!r}')
    if type(run_attempt) is not int or run_attempt < 1:
        raise AttestationError(f'invalid producing run_attempt: {run_attempt!r}')

    caller_path, _, _caller_ref = str(run_metadata.get('path', '')).partition('@')
    if caller_path != CALLER_WORKFLOW_PATH:
        raise AttestationError(
            f'substituted_caller_workflow: expected {CALLER_WORKFLOW_PATH!r}, got {caller_path!r}'
        )
    ref_workflows = run_metadata.get('referenced_workflows') or []
    expected_reusable_canonical = f'{repository}/{REUSABLE_WORKFLOW_PATH}'
    matched_wf_shas = []
    for ref_wf in ref_workflows:
        if not isinstance(ref_wf, dict):
            continue
        wf_path = str(ref_wf.get('path', ''))
        wf_sha = ref_wf.get('sha')
        # GitHub formats referenced_workflows.path as OWNER/REPO/.github/workflows/validate.yml@ref
        canonical = wf_path.split('@', 1)[0]
        if canonical == expected_reusable_canonical:
            if not _is_git_sha(wf_sha):
                raise AttestationError(
                    f'missing_reusable_workflow_sha: referenced workflow {wf_path!r} missing valid commit sha'
                )
            matched_wf_shas.append(wf_sha)
        elif canonical.endswith(REUSABLE_WORKFLOW_PATH):
            raise AttestationError(f'foreign_or_spoofed_reusable_workflow: {wf_path!r}')
    if not matched_wf_shas:
        raise AttestationError(
            f'missing_reusable_workflow: run did not reference trusted {expected_reusable_canonical}'
        )
    return run_id, run_attempt, event, head_sha, matched_wf_shas


def verify_producing_run_and_artifacts(*, run_metadata, artifacts_metadata,
                                       repository, commit_sha, version,
                                       required_targets, trusted_orchestration_sha,
                                       tarball_dir=None, artifact_zip_dir=None,
                                       job_id_by_target=None, repo_root=None,
                                       orchestration_verifier=None):
    """Authenticate producing workflow run, referenced workflows, and target artifacts."""
    run_id, run_attempt, event, _head_sha, matched_wf_shas = validate_producer_run_metadata(
        run_metadata, repository, expected_commit_sha=commit_sha
    )

    # For local reusable workflows (`./.github/workflows/validate.yml`), GitHub records
    # `referenced_workflows[].sha` as the executed workflow commit (PR merge/head or merge_group
    # SHA), never `main` HEAD. Verify that every executed `wf_sha` has the exact same trusted
    # orchestration tree (workflows, local composite actions, policy scripts) as `trusted_orchestration_sha`.
    for wf_sha in matched_wf_shas:
        if wf_sha != trusted_orchestration_sha:
            if orchestration_verifier is not None:
                orchestration_verifier(wf_sha, trusted_orchestration_sha)
            elif repo_root is not None:
                verify_candidate_orchestration_unchanged(repo_root, wf_sha, trusted_orchestration_sha)
            else:
                raise AttestationError(
                    f'reusable_workflow_sha_mismatch: {wf_sha} != trusted {trusted_orchestration_sha} '
                    '(repo_root required to verify executed workflow orchestration tree)'
                )
        if event == 'pull_request' or wf_sha != commit_sha:
            if wf_sha != commit_sha:
                if repo_root is None:
                    raise AttestationError(
                        f'synthetic_merge_tree_unverifiable: repo_root required to verify executed '
                        f'workflow {wf_sha} tree matches candidate {commit_sha}'
                    )
                verify_executed_tree_matches_candidate(
                    repo_root, wf_sha, commit_sha, label='referenced_workflow'
                )

    # Authenticate target artifacts: unique, unexpired, owned by this exact run_id and head_sha
    tag = 'v' + version
    expected_names = {f'af-{tag}-{target}.tar.gz': target for target in sorted(set(required_targets))}
    artifacts_list = _unwrap_collection(artifacts_metadata, 'artifacts', 'artifacts_metadata')
    matched = {}
    for artifact in artifacts_list:
        if not isinstance(artifact, dict):
            continue
        name = artifact.get('name')
        if name not in expected_names:
            continue
        if artifact.get('expired'):
            raise AttestationError(f'expired_artifact: {name}')
        origin = artifact.get('workflow_run') or {}
        if origin.get('id') != run_id:
            raise AttestationError(
                f"substituted_artifact_producer: artifact {name} belongs to run {origin.get('id')}, not {run_id}"
            )
        if origin.get('head_sha') != commit_sha:
            raise AttestationError(
                f"artifact_head_sha_mismatch: artifact {name} head_sha {origin.get('head_sha')!r} != {commit_sha!r}"
            )
        if name in matched:
            raise AttestationError(f'duplicate_artifact: multiple artifacts named {name}')
        matched[name] = artifact

    missing_names = sorted(set(expected_names) - set(matched))
    if missing_names:
        raise AttestationError(f'missing_target_artifacts: {missing_names}')

    if tarball_dir is None and artifact_zip_dir is None:
        raise AttestationError(
            'missing_tarball_dir: extracted tarballs or artifact zips are required; '
            'never copy outer .zip artifact.digest into inner tarball_sha256'
        )

    verified_artifacts = []
    for name, target in sorted(expected_names.items(), key=lambda pair: pair[1]):
        artifact = matched[name]
        artifact_id = artifact.get('id')
        if type(artifact_id) is not int or artifact_id < 1:
            raise AttestationError(f'invalid artifact_id for {name}')
        api_digest = artifact.get('digest')
        zip_info = None
        if artifact_zip_dir is not None:
            zip_path = Path(artifact_zip_dir) / f'{artifact_id}.zip'
            zip_info = verify_and_extract_artifact_zip(
                zip_path, expected_name=name, api_digest=api_digest, dest_dir=None
            )
        elif isinstance(api_digest, str) and api_digest:
            raise AttestationError(
                f'missing_artifact_zip_dir: artifact {name} carries outer .zip API digest; '
                'artifact_zip_dir is required to verify the outer .zip before hashing the inner .tar.gz'
            )

        if tarball_dir is not None:
            tarball_path = Path(tarball_dir) / name
            if not tarball_path.is_file():
                raise AttestationError(f'missing downloaded tarball: {tarball_path}')
            tarball_sha256 = sha256_file(tarball_path)
            size_bytes = tarball_path.stat().st_size
            if zip_info is not None:
                if tarball_sha256 != zip_info['tarball_sha256'] or size_bytes != zip_info['size_bytes']:
                    raise AttestationError(
                        f'tarball_digest_mismatch: {name} disk sha256 {tarball_sha256} '
                        f"(size {size_bytes}) != verified zip member {zip_info['tarball_sha256']} "
                        f"(size {zip_info['size_bytes']})"
                    )
        else:
            tarball_sha256 = zip_info['tarball_sha256']
            size_bytes = zip_info['size_bytes']

        if not _is_hex64(tarball_sha256):
            raise AttestationError(f'invalid tarball_sha256 for {name}: {tarball_sha256!r}')
        if type(size_bytes) is not int or size_bytes < 1:
            raise AttestationError(f'invalid size_bytes for {name}: {size_bytes!r}')
        job_id = (job_id_by_target or {}).get(target, artifact.get('job_id'))
        if type(job_id) is not int or job_id < 1:
            raise AttestationError(f'missing producing job_id for target {target}')
        verified_artifacts.append({
            'target': target,
            'name': name,
            'artifact_id': artifact_id,
            'job_id': job_id,
            'tarball_sha256': tarball_sha256,
            'size_bytes': size_bytes,
        })
    return run_id, run_attempt, event, verified_artifacts


def _extract_minisign_public_key_b64(public_key_path):
    """Extract the single base64 public key line from a minisign .pub file (1-line or 2-line)."""
    path = Path(public_key_path)
    if not path.is_file():
        raise AttestationError(f'attestation public key not found: {path}')
    lines = [line.strip() for line in path.read_text(encoding='utf-8').splitlines() if line.strip()]
    key_lines = [line for line in lines if not line.startswith('untrusted comment:')]
    if len(key_lines) != 1:
        raise AttestationError(f'malformed minisign public key file: {path}')
    return key_lines[0]


def sign_attestation_file(attestation_path, secret_key_path, *, sig_path=None,
                          trusted_comment=None, passphrase=None):
    attestation_path = Path(attestation_path)
    sig_path = Path(sig_path) if sig_path else Path(str(attestation_path) + '.minisig')
    comment = trusted_comment or f'{ATTESTATION_TRUSTED_COMMENT_PREFIX}{attestation_path.name}'
    if not isinstance(comment, str) or not comment.startswith(ATTESTATION_TRUSTED_COMMENT_PREFIX):
        raise AttestationError(
            f'invalid_attestation_trusted_comment: trusted comment must start with '
            f'{ATTESTATION_TRUSTED_COMMENT_PREFIX!r}'
        )
    if any(ch in comment for ch in ('\n', '\r', '\0')):
        raise AttestationError('invalid_attestation_trusted_comment: control characters forbidden')
    if passphrase is not None:
        if not isinstance(passphrase, str) or any(ch in passphrase for ch in ('\n', '\r', '\0')):
            raise AttestationError('invalid minisign passphrase')
        stdin_text = (passphrase + '\n') if passphrase else ''
    else:
        stdin_text = ''
    proc = subprocess.run(
        ['minisign', '-S', '-s', str(secret_key_path),
         '-m', str(attestation_path), '-x', str(sig_path), '-t', comment],
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise AttestationError(f'minisign sign failed: {proc.stderr.strip() or proc.stdout.strip()}')
    return sig_path


def verify_attestation_signature(attestation_path, public_key_path, sig_path=None, *,
                                 expected_trusted_comment_prefix=ATTESTATION_TRUSTED_COMMENT_PREFIX,
                                 forbidden_public_key_path=None):
    attestation_path = Path(attestation_path)
    sig_path = Path(sig_path) if sig_path else Path(str(attestation_path) + '.minisig')
    if not attestation_path.is_file():
        raise AttestationError(f'attestation file not found: {attestation_path}')
    if not sig_path.is_file():
        raise AttestationError(f'attestation signature file not found: {sig_path}')
    pubkey_b64 = _extract_minisign_public_key_b64(public_key_path)
    if forbidden_public_key_path is not None and Path(forbidden_public_key_path).is_file():
        forbidden_b64 = _extract_minisign_public_key_b64(forbidden_public_key_path)
        if pubkey_b64 == forbidden_b64:
            raise AttestationError(
                'forbidden_shared_release_key: attestation public key must be distinct from '
                f'production release signing key ({forbidden_public_key_path})'
            )
    proc = subprocess.run(
        ['minisign', '-V', '-Q', '-m', str(attestation_path),
         '-x', str(sig_path), '-P', pubkey_b64],
        capture_output=True,
        text=True,
        timeout=30,
    )
    if proc.returncode != 0:
        raise AttestationError(
            f'invalid_attestation_signature: {proc.stderr.strip() or proc.stdout.strip()}'
        )
    verified_comment = proc.stdout.strip()
    if expected_trusted_comment_prefix:
        if not verified_comment.startswith(expected_trusted_comment_prefix):
            raise AttestationError(
                f'attestation_trusted_comment_domain_mismatch: expected trusted comment prefix '
                f'{expected_trusted_comment_prefix!r}, got {verified_comment!r}'
            )
    return True


def issue_attestation(*, repository, run_metadata, jobs_by_attempt, required_job_names,
                      artifacts_metadata, qualification_identity,
                      trusted_orchestration_sha, orchestration_tree_digest,
                      tarball_dir=None, artifact_zip_dir=None, job_id_by_target=None,
                      repo_root=None, orchestration_verifier=None,
                      revocation_epoch=DEFAULT_REVOCATION_EPOCH,
                      ttl_hours=DEFAULT_ATTESTATION_TTL_HOURS,
                      clock=utc_now):
    """Build and validate a complete af.release-validation-attestation/1 statement."""
    if not _is_repo(repository):
        raise AttestationError(f'invalid repository: {repository!r}')
    if not _is_git_sha(trusted_orchestration_sha):
        raise AttestationError(f'invalid trusted_orchestration_sha: {trusted_orchestration_sha!r}')
    if not _is_sha256_digest(orchestration_tree_digest):
        raise AttestationError(f'invalid orchestration_tree_digest: {orchestration_tree_digest!r}')
    if type(revocation_epoch) is not int or revocation_epoch < 1:
        raise AttestationError('revocation_epoch must be a positive integer')
    if ttl_hours <= 0:
        raise AttestationError('ttl_hours must be positive')

    qid = tc.validate_qualification_identity(qualification_identity)
    if qid['repository'] != repository:
        raise AttestationError('qualification_identity repository differs from attestation repository')

    run_id, run_attempt, event, artifacts = verify_producing_run_and_artifacts(
        run_metadata=run_metadata,
        artifacts_metadata=artifacts_metadata,
        repository=repository,
        commit_sha=qid['commit_sha'],
        version=qid['version'],
        required_targets=qid['required_targets'],
        trusted_orchestration_sha=trusted_orchestration_sha,
        tarball_dir=tarball_dir,
        artifact_zip_dir=artifact_zip_dir,
        job_id_by_target=job_id_by_target,
        repo_root=repo_root,
        orchestration_verifier=orchestration_verifier,
    )
    producing_jobs = verify_producing_jobs(jobs_by_attempt, required_job_names, run_attempt)

    # Cross-check every artifact's producing job_id belongs to verified producing_jobs
    verified_job_ids = {job['job_id'] for job in producing_jobs}
    for artifact in artifacts:
        if artifact['job_id'] not in verified_job_ids:
            raise AttestationError(
                f"unverified_artifact_job: artifact {artifact['name']} references job_id "
                f"{artifact['job_id']} not in verified producing_jobs"
            )

    now = clock()
    expires = now + dt.timedelta(hours=ttl_hours)
    statement = {
        'schema': ATTESTATION_SCHEMA,
        'repository': repository,
        'event': event,
        'run_id': run_id,
        'run_attempt': run_attempt,
        'producing_jobs': producing_jobs,
        'artifacts': artifacts,
        'commit_sha': qid['commit_sha'],
        'tree_sha': qid['tree_sha'],
        'trusted_orchestration_sha': trusted_orchestration_sha,
        'orchestration_tree_digest': orchestration_tree_digest,
        'harness_digest': qid['harness_digest'],
        'devrec_digest': qid['devrec_digest'],
        'qualification_identity': qid,
        'qualification_digest': tc.qualification_identity_digest(qid),
        'revocation_epoch': revocation_epoch,
        'issued_at': format_iso(now),
        'expires_at': format_iso(expires),
    }
    return statement


def validate_attestation_structure(statement):
    required = {
        'schema', 'repository', 'event', 'run_id', 'run_attempt',
        'producing_jobs', 'artifacts', 'commit_sha', 'tree_sha',
        'trusted_orchestration_sha', 'orchestration_tree_digest',
        'harness_digest', 'devrec_digest', 'qualification_identity',
        'qualification_digest', 'revocation_epoch', 'issued_at', 'expires_at',
    }
    if not isinstance(statement, dict) or set(statement) != required:
        raise AttestationError('invalid af.release-validation-attestation/1 shape')
    if statement['schema'] != ATTESTATION_SCHEMA:
        raise AttestationError('unsupported attestation schema')
    if not _is_repo(statement['repository']):
        raise AttestationError('invalid attestation repository')
    if statement['event'] not in ALLOWED_PRODUCER_EVENTS:
        raise AttestationError(f"invalid attestation event: {statement['event']!r}")
    if type(statement['run_id']) is not int or statement['run_id'] < 1:
        raise AttestationError('invalid attestation run_id')
    if type(statement['run_attempt']) is not int or statement['run_attempt'] < 1:
        raise AttestationError('invalid attestation run_attempt')
    if not _is_git_sha(statement['commit_sha']) or not _is_git_sha(statement['tree_sha']):
        raise AttestationError('invalid attestation commit_sha or tree_sha')
    if not _is_git_sha(statement['trusted_orchestration_sha']):
        raise AttestationError('invalid attestation trusted_orchestration_sha')
    if not _is_sha256_digest(statement['orchestration_tree_digest']):
        raise AttestationError('invalid attestation orchestration_tree_digest')
    if type(statement['revocation_epoch']) is not int or statement['revocation_epoch'] < 1:
        raise AttestationError('invalid attestation revocation_epoch')
    issued = parse_iso(statement['issued_at'])
    expires = parse_iso(statement['expires_at'])
    if expires <= issued:
        raise AttestationError('attestation expires_at must be after issued_at')
    qid = tc.validate_qualification_identity(statement['qualification_identity'])
    if statement['qualification_digest'] != tc.qualification_identity_digest(qid):
        raise AttestationError('qualification_digest mismatch')
    jobs = statement['producing_jobs']
    if not isinstance(jobs, list) or not jobs:
        raise AttestationError('producing_jobs must be a non-empty list')
    seen_names = set()
    job_ids = set()
    for job in jobs:
        if (not isinstance(job, dict)
                or set(job) != {'name', 'job_id', 'run_attempt', 'runner_labels', 'conclusion'}
                or not isinstance(job['name'], str) or not job['name']
                or job['name'] in seen_names
                or type(job['job_id']) is not int or job['job_id'] < 1
                or type(job['run_attempt']) is not int or job['run_attempt'] < 1
                or job['conclusion'] != 'success'
                or not is_admitted_runner(job['runner_labels'])):
            raise AttestationError(f'invalid or untrusted producing_job entry: {job!r}')
        seen_names.add(job['name'])
        job_ids.add(job['job_id'])
    artifacts = statement['artifacts']
    if not isinstance(artifacts, list) or not artifacts:
        raise AttestationError('artifacts must be a non-empty list')
    seen_targets = set()
    for artifact in artifacts:
        if (not isinstance(artifact, dict)
                or set(artifact) != {'target', 'name', 'artifact_id', 'job_id', 'tarball_sha256', 'size_bytes'}
                or artifact['target'] in seen_targets
                or type(artifact['artifact_id']) is not int or artifact['artifact_id'] < 1
                or artifact['job_id'] not in job_ids
                or not _is_hex64(artifact['tarball_sha256'])
                or type(artifact['size_bytes']) is not int or artifact['size_bytes'] < 1):
            raise AttestationError(f'invalid artifact entry: {artifact!r}')
        seen_targets.add(artifact['target'])
    if sorted(seen_targets) != qid['required_targets']:
        raise AttestationError('attestation artifacts targets differ from qualification_identity required_targets')
    return statement


def verify_attestation(statement, *, remote_tag_binding, final_tagged_plan,
                       expected_repository, expected_orchestration_digest,
                       expected_trusted_orchestration_sha=None,
                       require_exact_orchestration_sha=False,
                       expected_harness_digest=None, expected_devrec_digest=None,
                       expected_targets=None, min_revocation_epoch=DEFAULT_REVOCATION_EPOCH,
                       required_platforms=tc.REQUIRED_RELEASE_PLATFORMS,
                       clock=utc_now):
    """Fail-closed verification of an af.release-validation-attestation/1 statement for release reuse.

    Verifies `orchestration_tree_digest` against the current trusted `main` revision rather than
    requiring pre-merge `trusted_orchestration_sha` to equal post-merge `main` HEAD, because
    landing the release PR advances `main` even when no orchestration files changed.
    """
    reasons = []

    def refuse(code, detail):
        reasons.append(f'{code}: {detail}')
        return {
            'schema': ATTESTATION_VERIFY_SCHEMA,
            'reuse_attested': False,
            'reasons': reasons,
            'attested_run_id': None,
            'artifacts': [],
            'transition': None,
        }

    try:
        validate_attestation_structure(statement)
    except (AttestationError, ValueError, KeyError, TypeError) as error:
        return refuse('invalid_attestation', str(error))

    if statement['repository'] != expected_repository:
        return refuse('repository_mismatch', f"{statement['repository']!r} != {expected_repository!r}")
    if statement['revocation_epoch'] < min_revocation_epoch:
        return refuse(
            'attestation_revoked',
            f"revocation_epoch {statement['revocation_epoch']} < minimum {min_revocation_epoch}",
        )
    now = clock()
    if parse_iso(statement['expires_at']) <= now:
        return refuse('attestation_expired', f"expired at {statement['expires_at']}")
    if parse_iso(statement['issued_at']) > now + dt.timedelta(minutes=5):
        return refuse('attestation_future_issued', f"issued_at {statement['issued_at']} is in the future")
    if (require_exact_orchestration_sha
            and expected_trusted_orchestration_sha is not None
            and statement['trusted_orchestration_sha'] != expected_trusted_orchestration_sha):
        return refuse(
            'untrusted_orchestration_sha',
            f"{statement['trusted_orchestration_sha']} != {expected_trusted_orchestration_sha}",
        )
    if statement['orchestration_tree_digest'] != expected_orchestration_digest:
        return refuse(
            'orchestration_digest_mismatch',
            f"{statement['orchestration_tree_digest']} != {expected_orchestration_digest}",
        )

    tag = remote_tag_binding.get('tag', '')
    for artifact in statement['artifacts']:
        expected_name = f"af-{tag}-{artifact['target']}.tar.gz"
        if artifact['name'] != expected_name:
            return refuse('artifact_name_mismatch', f"{artifact['name']!r} != {expected_name!r}")

    transition = tc.verify_candidate_to_tag_transition(
        statement,
        remote_tag_binding,
        final_tagged_plan,
        expected_harness_digest=expected_harness_digest,
        expected_devrec_digest=expected_devrec_digest,
        expected_targets=expected_targets,
        required_platforms=required_platforms,
    )
    if not transition['reuse_attested']:
        return {
            'schema': ATTESTATION_VERIFY_SCHEMA,
            'reuse_attested': False,
            'reasons': list(transition['reasons']),
            'attested_run_id': None,
            'artifacts': [],
            'transition': transition,
        }

    return {
        'schema': ATTESTATION_VERIFY_SCHEMA,
        'reuse_attested': True,
        'reasons': [],
        'attested_run_id': statement['run_id'],
        'attested_run_attempt': statement['run_attempt'],
        'artifacts': statement['artifacts'],
        'qualification_digest': statement['qualification_digest'],
        'transition': transition,
    }


def download_verified_artifacts(*, attestation_path, signature_path, public_key_path,
                                repository, tag, source_sha, run_id, output_dir,
                                repo_root=ROOT, artifact_fetcher=None,
                                min_revocation_epoch=DEFAULT_REVOCATION_EPOCH,
                                clock=utc_now):
    """Download attested release tarballs strictly by immutable artifact_id into flat output_dir.

    Re-verifies the minisign signature on the attestation, re-enforces revocation epoch and
    expiration bounds, fetches each archive strictly by `artifacts[*].artifact_id`, enforces
    single-file flat zip layout (no nested subdirectories), and verifies every extracted
    tarball's SHA-256 and byte length against the signed statement.
    """
    if not _is_repo(repository):
        raise AttestationError(f'invalid repository: {repository!r}')
    if not _is_git_sha(source_sha):
        raise AttestationError(f'invalid source_sha: {source_sha!r}')
    if type(run_id) is not int or run_id < 1:
        raise AttestationError(f'invalid run_id: {run_id!r}')
    if not isinstance(tag, str) or not tag.startswith('v'):
        raise AttestationError(f'invalid release tag: {tag!r}')
    if type(min_revocation_epoch) is not int or min_revocation_epoch < 1:
        raise AttestationError(f'invalid min_revocation_epoch: {min_revocation_epoch!r}')

    release_pub = Path(repo_root) / 'crates/af/keys/release.pub'
    verify_attestation_signature(
        attestation_path,
        public_key_path,
        signature_path,
        forbidden_public_key_path=release_pub if release_pub.is_file() else None,
    )
    statement = validate_attestation_structure(
        json.loads(Path(attestation_path).read_text(encoding='utf-8'))
    )
    if statement['revocation_epoch'] < min_revocation_epoch:
        raise AttestationError(
            f"attestation_revoked: revocation_epoch {statement['revocation_epoch']} "
            f"< minimum {min_revocation_epoch}"
        )
    now = clock()
    if parse_iso(statement['expires_at']) <= now:
        raise AttestationError(f"attestation_expired: expired at {statement['expires_at']}")
    if parse_iso(statement['issued_at']) > now + dt.timedelta(minutes=5):
        raise AttestationError(
            f"attestation_future_issued: issued_at {statement['issued_at']} is in the future"
        )
    if statement['repository'] != repository:
        raise AttestationError(
            f"repository_mismatch: attestation {statement['repository']!r} != {repository!r}"
        )
    if statement['run_id'] != run_id:
        raise AttestationError(
            f"run_id_mismatch: attestation {statement['run_id']} != {run_id}"
        )
    if statement['commit_sha'] != source_sha:
        raise AttestationError(
            f"commit_sha_mismatch: attestation {statement['commit_sha']} != {source_sha}"
        )
    expected_tag = 'v' + statement['qualification_identity']['version']
    if tag != expected_tag:
        raise AttestationError(f'tag_mismatch: expected {expected_tag!r}, got {tag!r}')

    policy_targets = sorted(
        row['target'] for row in release_policy.build_matrix(Path(repo_root))['include']
    )
    attested_targets = sorted(a['target'] for a in statement['artifacts'])
    if attested_targets != policy_targets:
        raise AttestationError(
            f'target_inventory_mismatch: attested {attested_targets} != policy {policy_targets}'
        )

    def default_fetcher(repo_name, artifact_id, zip_dest):
        with Path(zip_dest).open('wb') as zout:
            proc = subprocess.run(
                ['gh', 'api', f'repos/{repo_name}/actions/artifacts/{artifact_id}/zip'],
                stdout=zout,
                stderr=subprocess.PIPE,
                timeout=300,
            )
        if proc.returncode != 0:
            raise AttestationError(
                f'failed downloading artifact {artifact_id}: '
                f'{proc.stderr.decode("utf-8", errors="replace").strip()}'
            )

    fetch = artifact_fetcher or default_fetcher
    out_dir = Path(output_dir)
    if out_dir.exists():
        shutil.rmtree(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    extracted = []
    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        for artifact in statement['artifacts']:
            target = artifact['target']
            name = artifact['name']
            expected_name = f'af-{tag}-{target}.tar.gz'
            if name != expected_name:
                raise AttestationError(f'artifact_name_mismatch: {name!r} != {expected_name!r}')
            artifact_id = artifact['artifact_id']
            zip_path = tmp_dir / f'{artifact_id}.zip'
            fetch(repository, artifact_id, zip_path)
            if not zip_path.is_file():
                raise AttestationError(f'artifact_download_missing: {zip_path}')
            try:
                with zipfile.ZipFile(zip_path) as zf:
                    members = [m for m in zf.namelist() if not m.endswith('/')]
                    if members != [name]:
                        raise AttestationError(
                            f'unexpected_artifact_layout: artifact {artifact_id} has members '
                            f'{members!r}, expected [{name!r}]'
                        )
                    dest = out_dir / name
                    dest.write_bytes(zf.read(name))
            except zipfile.BadZipFile as error:
                raise AttestationError(f'corrupt_artifact_zip: {zip_path.name}: {error}') from None
            actual_sha256 = sha256_file(dest)
            actual_size = dest.stat().st_size
            if actual_sha256 != artifact['tarball_sha256']:
                dest.unlink(missing_ok=True)
                raise AttestationError(
                    f'attested_tarball_digest_mismatch: {name} actual {actual_sha256} '
                    f"!= signed {artifact['tarball_sha256']}"
                )
            if actual_size != artifact['size_bytes']:
                dest.unlink(missing_ok=True)
                raise AttestationError(
                    f'attested_tarball_size_mismatch: {name} actual {actual_size} '
                    f"!= signed {artifact['size_bytes']}"
                )
            extracted.append({
                'target': target,
                'name': name,
                'artifact_id': artifact_id,
                'tarball_sha256': actual_sha256,
                'size_bytes': actual_size,
                'path': str(dest),
            })

    actual_files = sorted(p.name for p in out_dir.iterdir())
    expected_files = sorted(a['name'] for a in statement['artifacts'])
    if actual_files != expected_files:
        raise AttestationError(
            f'output_dir_inventory_mismatch: found {actual_files}, expected {expected_files}'
        )
    return extracted


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)

    orch = sub.add_parser('orchestration-digest')
    orch.add_argument('--root', default=str(ROOT))
    orch.add_argument('--commit', default='')

    harness = sub.add_parser('verify-harness')
    harness.add_argument('--root', default=str(ROOT))
    harness.add_argument('--cli-root', default='')
    harness.add_argument('--pr-base', default='')

    val_prod = sub.add_parser('validate-producer')
    val_prod.add_argument('--repository', required=True)
    val_prod.add_argument('--run-metadata', required=True)
    val_prod.add_argument('--trusted-orchestration-sha', default='')
    val_prod.add_argument('--repo-root', default=str(ROOT))
    val_prod.add_argument('--metadata-only', action='store_true')

    iss = sub.add_parser('issue')
    iss.add_argument('--repository', required=True)
    iss.add_argument('--run-metadata', required=True)
    iss.add_argument('--jobs-by-attempt', required=True)
    iss.add_argument('--required-job', action='append', required=True)
    iss.add_argument('--artifacts-metadata', required=True)
    iss.add_argument('--qualification-identity', required=True)
    iss.add_argument('--trusted-orchestration-sha', required=True)
    iss.add_argument('--repo-root', default=str(ROOT))
    iss.add_argument('--tarball-dir', default='')
    iss.add_argument('--artifact-zip-dir', default='')
    iss.add_argument('--job-id-by-target', default='')
    iss.add_argument('--revocation-epoch', type=int, default=DEFAULT_REVOCATION_EPOCH)
    iss.add_argument('--ttl-hours', type=int, default=DEFAULT_ATTESTATION_TTL_HOURS)
    iss.add_argument('--minisign-key', default='')
    iss.add_argument('--passphrase-env', default='')
    iss.add_argument('--output', required=True)

    sgn = sub.add_parser('sign')
    sgn.add_argument('--attestation', required=True)
    sgn.add_argument('--minisign-key', required=True)
    sgn.add_argument('--passphrase-env', default='')
    sgn.add_argument('--signature-output', default='')

    ver = sub.add_parser('verify')
    ver.add_argument('--attestation', required=True)
    ver.add_argument('--signature', required=True)
    ver.add_argument('--public-key', required=True)
    ver.add_argument('--remote-tag-binding', required=True)
    ver.add_argument('--final-tagged-plan', required=True)
    ver.add_argument('--repository', required=True)
    ver.add_argument('--trusted-orchestration-sha', required=True)
    ver.add_argument('--orchestration-digest', default='')
    ver.add_argument('--expected-harness-digest', default='')
    ver.add_argument('--expected-devrec-digest', default='')
    ver.add_argument('--expected-target', action='append', default=[])
    ver.add_argument('--repo-root', default=str(ROOT))
    ver.add_argument('--min-revocation-epoch', type=int, default=DEFAULT_REVOCATION_EPOCH)
    ver.add_argument('--github-output', default='')
    ver.add_argument('--strict', action='store_true')

    dl = sub.add_parser('download-verified-artifacts')
    dl.add_argument('--attestation', required=True)
    dl.add_argument('--signature', required=True)
    dl.add_argument('--public-key', required=True)
    dl.add_argument('--repository', required=True)
    dl.add_argument('--tag', required=True)
    dl.add_argument('--source-sha', required=True)
    dl.add_argument('--run-id', type=int, required=True)
    dl.add_argument('--output-dir', required=True)
    dl.add_argument('--repo-root', default=str(ROOT))
    dl.add_argument('--min-revocation-epoch', type=int, default=DEFAULT_REVOCATION_EPOCH)

    args = parser.parse_args(argv)

    if args.command == 'orchestration-digest':
        if args.commit:
            digest, entries = compute_git_orchestration_digest(args.root, args.commit)
        else:
            digest, entries = compute_orchestration_digest(args.root)
        print(json.dumps({'orchestration_tree_digest': digest, 'files': entries}, indent=2, sort_keys=True))
        return 0

    if args.command == 'verify-harness':
        digest = verify_exact_harness(
            args.root, pr_base=args.pr_base or None, cli_root=args.cli_root or None
        )
        print(digest)
        return 0

    if args.command == 'validate-producer':
        run_meta = json.loads(Path(args.run_metadata).read_text(encoding='utf-8'))
        run_id, run_attempt, event, head_sha, wf_shas = validate_producer_run_metadata(
            run_meta, args.repository
        )
        if args.metadata_only:
            print(json.dumps({
                'run_id': run_id,
                'run_attempt': run_attempt,
                'event': event,
                'head_sha': head_sha,
                'referenced_workflow_shas': wf_shas,
            }, indent=2, sort_keys=True))
            return 0
        if not args.trusted_orchestration_sha:
            raise AttestationError('--trusted-orchestration-sha is required unless --metadata-only is set')
        digest, _ = verify_candidate_orchestration_unchanged(
            args.repo_root, head_sha, args.trusted_orchestration_sha
        )
        for wf_sha in wf_shas:
            if wf_sha != args.trusted_orchestration_sha and wf_sha != head_sha:
                verify_candidate_orchestration_unchanged(
                    args.repo_root, wf_sha, args.trusted_orchestration_sha
                )
            if event == 'pull_request' or wf_sha != head_sha:
                verify_executed_tree_matches_candidate(
                    args.repo_root, wf_sha, head_sha, label='referenced_workflow'
                )
        print(json.dumps({
            'run_id': run_id,
            'run_attempt': run_attempt,
            'event': event,
            'head_sha': head_sha,
            'referenced_workflow_shas': wf_shas,
            'orchestration_tree_digest': digest,
        }, indent=2, sort_keys=True))
        return 0

    if args.command == 'sign':
        att_path = Path(args.attestation)
        statement = json.loads(att_path.read_text(encoding='utf-8'))
        validate_attestation_structure(statement)
        passphrase = os.environ.get(args.passphrase_env) if args.passphrase_env else None
        sig_path = sign_attestation_file(
            att_path,
            args.minisign_key,
            sig_path=args.signature_output or None,
            passphrase=passphrase,
        )
        print(json.dumps({'attestation': str(att_path), 'signature': str(sig_path)}, sort_keys=True))
        return 0

    if args.command == 'issue':
        qid = json.loads(Path(args.qualification_identity).read_text(encoding='utf-8'))
        digest, _ = verify_candidate_orchestration_unchanged(
            args.repo_root, qid['commit_sha'], args.trusted_orchestration_sha
        )
        run_meta = json.loads(Path(args.run_metadata).read_text(encoding='utf-8'))
        jobs_map = json.loads(Path(args.jobs_by_attempt).read_text(encoding='utf-8'))
        artifacts_meta = json.loads(Path(args.artifacts_metadata).read_text(encoding='utf-8'))
        job_id_map = (
            json.loads(Path(args.job_id_by_target).read_text(encoding='utf-8'))
            if args.job_id_by_target else None
        )
        statement = issue_attestation(
            repository=args.repository,
            run_metadata=run_meta,
            jobs_by_attempt=jobs_map,
            required_job_names=args.required_job,
            artifacts_metadata=artifacts_meta,
            qualification_identity=qid,
            trusted_orchestration_sha=args.trusted_orchestration_sha,
            orchestration_tree_digest=digest,
            tarball_dir=args.tarball_dir or None,
            artifact_zip_dir=args.artifact_zip_dir or None,
            job_id_by_target=job_id_map,
            repo_root=args.repo_root,
            revocation_epoch=args.revocation_epoch,
            ttl_hours=args.ttl_hours,
        )
        out_path = Path(args.output)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_bytes(canonical_json_bytes(statement))
        if args.minisign_key:
            passphrase = os.environ.get(args.passphrase_env) if args.passphrase_env else None
            sign_attestation_file(out_path, args.minisign_key, passphrase=passphrase)
        print(json.dumps(statement, indent=2, sort_keys=True))
        return 0

    if args.command == 'verify':
        try:
            release_pub = Path(args.repo_root) / 'crates/af/keys/release.pub'
            verify_attestation_signature(
                args.attestation,
                args.public_key,
                args.signature,
                forbidden_public_key_path=release_pub if release_pub.is_file() else None,
            )
            statement = json.loads(Path(args.attestation).read_text(encoding='utf-8'))
            tag_binding = json.loads(Path(args.remote_tag_binding).read_text(encoding='utf-8'))
            final_plan = json.loads(Path(args.final_tagged_plan).read_text(encoding='utf-8'))
            orch_digest = args.orchestration_digest
            if not orch_digest:
                orch_digest, _ = compute_git_orchestration_digest(
                    args.repo_root, args.trusted_orchestration_sha
                )
            expected_harness = args.expected_harness_digest or verify_exact_harness(args.repo_root)
            expected_devrec = args.expected_devrec_digest or compute_devrec_digest(args.repo_root)
            expected_targets = (
                sorted(set(args.expected_target))
                if args.expected_target
                else sorted(
                    row['target']
                    for row in release_policy.build_matrix(Path(args.repo_root))['include']
                )
            )
            verdict = verify_attestation(
                statement,
                remote_tag_binding=tag_binding,
                final_tagged_plan=final_plan,
                expected_repository=args.repository,
                expected_trusted_orchestration_sha=args.trusted_orchestration_sha,
                expected_orchestration_digest=orch_digest,
                expected_harness_digest=expected_harness,
                expected_devrec_digest=expected_devrec,
                expected_targets=expected_targets,
                min_revocation_epoch=args.min_revocation_epoch,
            )
        except (AttestationError, ValueError, KeyError, OSError, subprocess.SubprocessError, json.JSONDecodeError) as error:
            verdict = {
                'schema': ATTESTATION_VERIFY_SCHEMA,
                'reuse_attested': False,
                'reasons': [str(error)],
                'attested_run_id': None,
                'artifacts': [],
                'transition': None,
            }
        if args.github_output:
            with Path(args.github_output).open('a', encoding='utf-8') as stream:
                stream.write('reuse_attested=' + str(verdict['reuse_attested']).lower() + '\n')
                if verdict.get('attested_run_id') is not None:
                    stream.write('attested_run_id=' + str(verdict['attested_run_id']) + '\n')
        print(json.dumps(verdict, indent=2, sort_keys=True))
        if args.strict and not verdict['reuse_attested']:
            return 1
        return 0

    if args.command == 'download-verified-artifacts':
        extracted = download_verified_artifacts(
            attestation_path=args.attestation,
            signature_path=args.signature,
            public_key_path=args.public_key,
            repository=args.repository,
            tag=args.tag,
            source_sha=args.source_sha,
            run_id=args.run_id,
            output_dir=args.output_dir,
            repo_root=args.repo_root,
            min_revocation_epoch=args.min_revocation_epoch,
        )
        print(json.dumps({'artifacts': extracted}, indent=2, sort_keys=True))
        return 0

    return 2


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (AttestationError, ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        print(f'release-attestation: {error}', file=sys.stderr)
        sys.exit(1)
