#!/usr/bin/env python3
"""Unprivileged Stable exact-payload qualification and complete-set aggregation."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile

sys.dont_write_bytecode = True

_bundle_spec = importlib.util.spec_from_file_location(
    'release_bundle', Path(__file__).resolve().with_name('release-bundle.py'))
release_bundle = importlib.util.module_from_spec(_bundle_spec)
_bundle_spec.loader.exec_module(release_bundle)

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_policy  # noqa: E402

RECEIPT_SCHEMA = 'af.release-qualify-receipt/1'
AGGREGATE_SCHEMA = 'af.release-qualify-aggregate/1'
DEFAULT_SUITE = 'exact-payload'
SHELL_COMPLETIONS = ('bash', 'zsh', 'fish', 'elvish', 'powershell')
REQUIRED_SUITE_INVENTORY = (
    'completions_present',
    'embedded_release_key',
    'man_pages_present',
    'release_smoke',
    'version_check',
)
RECEIPT_KEYS = frozenset({
    'schema', 'tag', 'sha', 'run_id', 'run_attempt',
    'bundle_run_id', 'bundle_artifact_id', 'bundle_digest', 'sha256sums_digest',
    'target', 'runner', 'cross', 'suite', 'shard_id', 'shard_count',
    'archive_name', 'archive_sha256', 'executable_sha256',
    'observed_suite_inventory', 'status',
})


def canonical_json(data):
    return (json.dumps(data, sort_keys=True, separators=(',', ':')) + '\n').encode('utf-8')


def canonical_aggregate_digest(document):
    body = {k: v for k, v in document.items() if k != 'aggregate_digest'}
    return 'sha256:' + hashlib.sha256(canonical_json(body)).hexdigest()


def qualify_matrix(root, *, projected=None):
    """Build the reviewed target-by-suite qualification matrix from DevRec policy."""
    build = release_policy.build_matrix(root, projected=projected)
    cells = []
    for row in build['include']:
        target = row['target']
        runner = row['os']
        cross = row['cross']
        release_policy.package_emulator(target, runner, cross)
        cells.append({
            'target': target,
            'os': runner,
            'cross': cross,
            'suite': DEFAULT_SUITE,
            'shard_id': 0,
            'shard_count': 1,
            'cell_id': f'{target}--{DEFAULT_SUITE}--0',
        })
    if not cells:
        raise ValueError('qualification matrix is empty')
    return {'include': cells}


def _validate_tar_member(member):
    """Validate a tar member's type and raw slash-delimited path segments."""
    if member.issym() or member.islnk() or member.isdev():
        raise ValueError('signed release archive contains unsafe entry: ' + member.name)
    if not (member.isdir() or member.isfile()):
        raise ValueError('unsupported archive member type: ' + member.name)
    if member.name in ('.', './') and member.isdir():
        return None
    raw_name = member.name[2:] if member.name.startswith('./') else member.name
    if member.isdir() and raw_name.endswith('/'):
        raw_name = raw_name[:-1]
    if not raw_name or raw_name.startswith('/') or '\\' in raw_name:
        raise ValueError('signed release archive contains invalid path: ' + member.name)
    parts = raw_name.split('/')
    if any(part in ('', '.', '..') for part in parts):
        raise ValueError('signed release archive contains path traversal: ' + member.name)
    return '/'.join(parts)


def safe_extract_tar_gz(archive_path, dest_dir):
    """Safely unpack a signed release tar.gz refusing symlinks, hardlinks, and traversal."""
    dest_dir = Path(dest_dir).resolve()
    dest_dir.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive_path, 'r:gz') as archive:
        members = archive.getmembers()
        if not members:
            raise ValueError('signed release archive is empty')
        seen_names = set()
        for member in members:
            canonical_name = _validate_tar_member(member)
            if canonical_name is None:
                continue
            if canonical_name in seen_names:
                raise ValueError('signed release archive contains duplicate entry: ' + canonical_name)
            seen_names.add(canonical_name)
            target = (dest_dir / canonical_name).resolve()
            if dest_dir != target and dest_dir not in target.parents:
                raise ValueError('signed release archive escapes destination: ' + member.name)
            if member.isdir():
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                extracted = archive.extractfile(member)
                if extracted is None:
                    raise ValueError('unreadable archive member: ' + member.name)
                with extracted, target.open('wb') as dst:
                    shutil.copyfileobj(extracted, dst)
                target.chmod(0o755 if canonical_name == 'af' else (member.mode & 0o755) | 0o644)


def archive_executable_sha256(archive_path):
    """Read the exact `af` executable member inside a signed release tar.gz and return its SHA-256."""
    with tarfile.open(archive_path, 'r:gz') as archive:
        members = archive.getmembers()
        if not members:
            raise ValueError('signed release archive is empty')
        seen_names = set()
        matches = []
        for member in members:
            canonical_name = _validate_tar_member(member)
            if canonical_name is None:
                continue
            if canonical_name in seen_names:
                raise ValueError('signed release archive contains duplicate entry: ' + canonical_name)
            seen_names.add(canonical_name)
            if canonical_name == 'af':
                if not member.isfile():
                    raise ValueError('archive `af` member is not a regular file')
                matches.append(member)
        if len(matches) != 1:
            raise ValueError('archive must contain exactly one `af` executable member')
        stream = archive.extractfile(matches[0])
        if stream is None:
            raise ValueError('cannot read `af` member from archive')
        with stream:
            digest = hashlib.sha256()
            while chunk := stream.read(1024 * 1024):
                digest.update(chunk)
            return digest.hexdigest()


def write_unpacked_runner(wrapper_path, binary_path, target, runner, cross):
    """Write a target-aware runner wrapper executing the unpacked signed binary."""
    emulator = release_policy.package_emulator(target, runner, cross)
    command = [emulator, str(binary_path)] if emulator else [str(binary_path)]
    wrapper_path.write_text(f'#!/bin/sh\nexec {shlex.join(command)} "$@"\n', encoding='utf-8')
    wrapper_path.chmod(0o755)
    return emulator


def qualify_cell(*, tag, sha, target, runner, cross, suite, shard_id, shard_count,
                 bundle_dir, bundle_run_id, bundle_artifact_id, bundle_digest,
                 run_id, run_attempt, output_path, pubkey=None, expected_targets=None,
                 smoke_script=None, scratch_dir=None, repo=None):
    """Verify signed bundle, unpack exact target archive, run exact-payload checks, emit receipt."""
    if suite != DEFAULT_SUITE:
        raise ValueError('unsupported qualification suite: ' + str(suite))
    if type(shard_id) is not int or type(shard_count) is not int or shard_count < 1 or not (0 <= shard_id < shard_count):
        raise ValueError('invalid shard_id/shard_count')
    if not re.fullmatch(r'[0-9]+', str(run_id)) or type(run_attempt) is not int or run_attempt < 1:
        raise ValueError('invalid run_id/run_attempt')
    if not re.fullmatch(r'[0-9]+', str(bundle_run_id)) or not re.fullmatch(r'[0-9]+', str(bundle_artifact_id)):
        raise ValueError('invalid bundle_run_id/bundle_artifact_id')

    release_policy.package_emulator(target, runner, cross)

    bundle_dir = Path(bundle_dir)
    verified = release_bundle.verify_bundle_dir(
        bundle_dir, tag, sha,
        pubkey=pubkey,
        expected_targets=expected_targets,
        expected_run_id=str(bundle_run_id),
        repo=repo,
        strict_inventory=True,
    )
    if verified['bundle_digest'] != bundle_digest:
        raise ValueError('signed bundle digest mismatch in qualify-cell')

    archive_name = f'af-{tag}-{target}.tar.gz'
    if archive_name not in verified['sums']:
        raise ValueError('signed bundle missing target archive: ' + archive_name)
    archive_path = bundle_dir / 'dist' / archive_name
    archive_sha256 = verified['sums'][archive_name]

    smoke = Path(smoke_script) if smoke_script is not None else Path('scripts/release-smoke.sh')
    if not smoke.is_file():
        raise ValueError('release smoke script is missing: ' + str(smoke))

    temp_ctx = None
    if scratch_dir is None:
        temp_ctx = tempfile.TemporaryDirectory(prefix='af-qualify-')
        work = Path(temp_ctx.name)
    else:
        work = Path(scratch_dir)
        work.mkdir(parents=True, exist_ok=True)

    try:
        unpacked = work / 'unpacked'
        if unpacked.exists():
            shutil.rmtree(unpacked)
        safe_extract_tar_gz(archive_path, unpacked)
        binary = unpacked / 'af'
        if binary.is_symlink() or not binary.is_file():
            raise ValueError('unpacked archive missing regular `af` executable')
        executable_sha256 = release_bundle.sha256_file(binary)

        wrapper = work / 'run-af'
        write_unpacked_runner(wrapper, binary, target, runner, cross)

        run_env = {
            **os.environ,
            'AF_SELF_OFFLINE': '1',
            'AF_TEST_BIN': str(binary),
            'AF_TEST_BIN_SHA256': executable_sha256,
        }
        observed = []

        # 1. Exact version check
        version_out = subprocess.check_output([str(wrapper), '--version'], env=run_env, text=True).strip()
        expected_version = f'af {tag[1:]}'
        if version_out != expected_version:
            raise ValueError(f'unpacked binary reports {version_out!r}, expected {expected_version!r}')
        observed.append('version_check')

        # 2. Embedded release verification key check
        version_json = json.loads(
            subprocess.check_output([str(wrapper), '--version', '--json'], env=run_env, text=True))
        if version_json.get('release_key') != 'embedded':
            raise ValueError('unpacked binary does not embed the release verification key')
        observed.append('embedded_release_key')

        # 3. Shell completions present and non-empty
        for shell in SHELL_COMPLETIONS:
            comp = unpacked / 'completions' / f'af.{shell}'
            if comp.is_symlink() or not comp.is_file() or comp.stat().st_size == 0:
                raise ValueError(f'unpacked archive missing completion file completions/af.{shell}')
        observed.append('completions_present')

        # 4. Man pages present and non-empty
        man_dir = unpacked / 'man'
        man_files = [p for p in man_dir.iterdir() if p.is_file() and not p.is_symlink() and p.stat().st_size > 0] \
            if man_dir.is_dir() and not man_dir.is_symlink() else []
        if not man_files:
            raise ValueError('unpacked archive missing non-empty man pages')
        observed.append('man_pages_present')

        # 5. Functional release smoke against the unpacked binary
        smoke_scratch = work / 'smoke'
        subprocess.run(['bash', str(smoke), str(wrapper), str(smoke_scratch)],
                       env=run_env, check=True)
        observed.append('release_smoke')

        observed.sort()
        receipt = {
            'schema': RECEIPT_SCHEMA,
            'tag': tag,
            'sha': sha,
            'run_id': str(run_id),
            'run_attempt': run_attempt,
            'bundle_run_id': str(bundle_run_id),
            'bundle_artifact_id': str(bundle_artifact_id),
            'bundle_digest': verified['bundle_digest'],
            'sha256sums_digest': verified['sha256sums_digest'],
            'target': target,
            'runner': runner,
            'cross': cross,
            'suite': suite,
            'shard_id': shard_id,
            'shard_count': shard_count,
            'archive_name': archive_name,
            'archive_sha256': archive_sha256,
            'executable_sha256': executable_sha256,
            'observed_suite_inventory': observed,
            'status': 'passed',
        }
        output_path = Path(output_path)
        output_path.parent.mkdir(parents=True, exist_ok=True)
        output_path.write_bytes(canonical_json(receipt))
        return receipt
    finally:
        if temp_ctx is not None:
            temp_ctx.cleanup()


def _discover_receipt_files(receipts_dir):
    receipts_dir = Path(receipts_dir)
    if receipts_dir.is_symlink() or not receipts_dir.is_dir():
        raise ValueError('qualification receipts directory does not exist: ' + str(receipts_dir))
    for entry in receipts_dir.rglob('*'):
        if entry.is_symlink():
            raise ValueError('qualification receipts directory contains symlink: ' + entry.name)
    files = sorted(p for p in receipts_dir.rglob('*.json') if p.is_file())
    if not files:
        raise ValueError('no qualification receipts found in ' + str(receipts_dir))
    return files


def aggregate_receipts(*, tag, sha, run_id, run_attempt, bundle_dir, bundle_run_id,
                       bundle_artifact_id, bundle_digest, receipts_dir, output_path,
                       pubkey=None, root=None, projected=None, repo=None,
                       expected_cell_attempts=None, artifact_name=None):
    """Fail-closed complete-set aggregation of Stable exact-payload qualification receipts.

    Supports partial reruns of a workflow run: untouched passing cells from earlier
    attempts (1 <= cell_attempt <= run_attempt) of the SAME run_id and exact same
    signed bundle identity are retained while higher attempts supersede earlier ones.
    Duplicate receipts within the same (cell, attempt), foreign run_id, future attempt,
    or mismatched expected_cell_attempts fail closed.
    """
    if not re.fullmatch(r'[0-9]+', str(run_id)) or type(run_attempt) is not int or run_attempt < 1:
        raise ValueError('invalid run_id/run_attempt')
    if not re.fullmatch(r'[0-9]+', str(bundle_run_id)) or not re.fullmatch(r'[0-9]+', str(bundle_artifact_id)):
        raise ValueError('invalid bundle_run_id/bundle_artifact_id')

    policy_root = Path(root) if root is not None else Path.cwd()
    expected_matrix = qualify_matrix(policy_root, projected=projected)['include']
    expected_targets = sorted({cell['target'] for cell in expected_matrix})
    expected_by_key = {
        (cell['target'], cell['suite'], cell['shard_id']): cell
        for cell in expected_matrix
    }

    bundle_dir = Path(bundle_dir)
    verified = release_bundle.verify_bundle_dir(
        bundle_dir, tag, sha,
        pubkey=pubkey,
        expected_targets=expected_targets,
        expected_run_id=str(bundle_run_id),
        repo=repo,
        strict_inventory=True,
    )
    if verified['bundle_digest'] != bundle_digest:
        raise ValueError('signed bundle digest mismatch in qualify-aggregate')

    # Precompute exact `af` executable digest from every signed target archive.
    expected_exe_digests = {}
    for target in expected_targets:
        archive_name = f'af-{tag}-{target}.tar.gz'
        expected_exe_digests[target] = archive_executable_sha256(bundle_dir / 'dist' / archive_name)

    receipt_files = _discover_receipt_files(receipts_dir)
    seen_attempts = {}
    selected = {}
    for path in receipt_files:
        raw = path.read_bytes()
        doc = json.loads(raw.decode('utf-8'))
        if not isinstance(doc, dict) or set(doc) != RECEIPT_KEYS:
            raise ValueError('malformed qualification receipt: ' + path.name)
        if doc['schema'] != RECEIPT_SCHEMA:
            raise ValueError('unsupported qualification receipt schema: ' + str(doc['schema']))
        if doc['status'] != 'passed':
            raise ValueError('qualification cell did not pass: ' + str(doc.get('target')))
        cell_attempt = doc['run_attempt']
        if (not isinstance(doc['run_id'], str)
                or not isinstance(doc['bundle_run_id'], str)
                or not isinstance(doc['bundle_artifact_id'], str)
                or doc['tag'] != tag or doc['sha'] != sha
                or doc['run_id'] != str(run_id)
                or type(cell_attempt) is not int
                or not (1 <= cell_attempt <= run_attempt)):
            raise ValueError('stale or mismatched run identity in receipt: ' + path.name)
        if (doc['bundle_run_id'] != str(bundle_run_id)
                or doc['bundle_artifact_id'] != str(bundle_artifact_id)
                or doc['bundle_digest'] != verified['bundle_digest']
                or doc['sha256sums_digest'] != verified['sha256sums_digest']):
            raise ValueError('signed bundle identity mismatch in receipt: ' + path.name)

        cell_key = (doc['target'], doc['suite'], doc['shard_id'])
        if cell_key not in expected_by_key:
            raise ValueError('unexpected qualification cell: ' + repr(cell_key))
        attempt_key = (cell_key, cell_attempt)
        if attempt_key in seen_attempts:
            raise ValueError('duplicate qualification receipt for cell: ' + repr(cell_key))
        seen_attempts[attempt_key] = path.name

        expected_cell = expected_by_key[cell_key]
        if (doc['runner'] != expected_cell['os']
                or doc['cross'] != expected_cell['cross']
                or doc['shard_count'] != expected_cell['shard_count']):
            raise ValueError('swapped or altered cell configuration: ' + repr(cell_key))

        expected_archive = f'af-{tag}-{doc["target"]}.tar.gz'
        if (doc['archive_name'] != expected_archive
                or doc['archive_sha256'] != verified['sums'].get(expected_archive)):
            raise ValueError('archive digest mismatch in receipt for ' + doc['target'])

        if doc['executable_sha256'] != expected_exe_digests[doc['target']]:
            raise ValueError('executable_sha256 does not match signed tarball `af` for ' + doc['target'])

        if doc['observed_suite_inventory'] != list(REQUIRED_SUITE_INVENTORY):
            raise ValueError('incomplete observed_suite_inventory for ' + doc['target'])

        prev = selected.get(cell_key)
        if prev is None or cell_attempt > prev['cell_run_attempt']:
            selected[cell_key] = {
                'target': doc['target'],
                'runner': doc['runner'],
                'cross': doc['cross'],
                'suite': doc['suite'],
                'shard_id': doc['shard_id'],
                'shard_count': doc['shard_count'],
                'cell_run_attempt': cell_attempt,
                'archive_name': doc['archive_name'],
                'archive_sha256': doc['archive_sha256'],
                'executable_sha256': doc['executable_sha256'],
                'observed_suite_inventory': doc['observed_suite_inventory'],
                'receipt_digest': 'sha256:' + hashlib.sha256(canonical_json(doc)).hexdigest(),
                'status': 'passed',
            }

    missing = sorted(set(expected_by_key) - set(selected))
    if missing:
        raise ValueError('missing qualification receipts for cells: ' + repr(missing))

    if expected_cell_attempts is not None:
        for cell_key, record in selected.items():
            cell_id = expected_by_key[cell_key]['cell_id']
            expected_att = expected_cell_attempts.get(cell_id)
            if expected_att is None or record['cell_run_attempt'] != expected_att:
                raise ValueError('stale qualification attempt for cell: ' + cell_id)

    cells = [selected[key] for key in sorted(selected)]
    aggregate = {
        'schema': AGGREGATE_SCHEMA,
        'tag': tag,
        'sha': sha,
        'run_id': str(run_id),
        'run_attempt': run_attempt,
        'bundle_run_id': str(bundle_run_id),
        'bundle_artifact_id': str(bundle_artifact_id),
        'bundle_digest': verified['bundle_digest'],
        'sha256sums_digest': verified['sha256sums_digest'],
        'cells': cells,
    }
    aggregate['aggregate_digest'] = canonical_aggregate_digest(aggregate)

    output_path = Path(output_path)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_bytes(canonical_json(aggregate))

    github_output = os.environ.get('GITHUB_OUTPUT')
    if github_output:
        with open(github_output, 'a', encoding='utf-8') as out:
            out.write('aggregate_digest=' + aggregate['aggregate_digest'] + '\n')
            if artifact_name:
                out.write('aggregate_artifact_name=' + artifact_name + '\n')
    return aggregate


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest='command', required=True)

    p_matrix = subparsers.add_parser('matrix')
    p_matrix.add_argument('--root', type=Path, default=Path('.'))

    p_cell = subparsers.add_parser('qualify-cell')
    p_cell.add_argument('--tag', required=True)
    p_cell.add_argument('--sha', required=True)
    p_cell.add_argument('--target', required=True)
    p_cell.add_argument('--runner', required=True)
    p_cell.add_argument('--cross', required=True)
    p_cell.add_argument('--suite', default=DEFAULT_SUITE)
    p_cell.add_argument('--shard-id', type=int, default=0)
    p_cell.add_argument('--shard-count', type=int, default=1)
    p_cell.add_argument('--bundle-dir', type=Path, required=True)
    p_cell.add_argument('--bundle-run-id', required=True)
    p_cell.add_argument('--bundle-artifact-id', required=True)
    p_cell.add_argument('--bundle-digest', required=True)
    p_cell.add_argument('--run-id', required=True)
    p_cell.add_argument('--run-attempt', type=int, required=True)
    p_cell.add_argument('--output', type=Path, required=True)
    p_cell.add_argument('--pubkey', type=Path, default=None)
    p_cell.add_argument('--expected-targets-json', default='')
    p_cell.add_argument('--smoke-script', type=Path, default=None)
    p_cell.add_argument('--scratch', type=Path, default=None)

    p_agg = subparsers.add_parser('aggregate')
    p_agg.add_argument('--tag', required=True)
    p_agg.add_argument('--sha', required=True)
    p_agg.add_argument('--run-id', required=True)
    p_agg.add_argument('--run-attempt', type=int, required=True)
    p_agg.add_argument('--bundle-dir', type=Path, required=True)
    p_agg.add_argument('--bundle-run-id', required=True)
    p_agg.add_argument('--bundle-artifact-id', required=True)
    p_agg.add_argument('--bundle-digest', required=True)
    p_agg.add_argument('--receipts-dir', type=Path, required=True)
    p_agg.add_argument('--output', type=Path, required=True)
    p_agg.add_argument('--pubkey', type=Path, default=None)
    p_agg.add_argument('--root', type=Path, default=Path('.'))
    p_agg.add_argument('--expected-cell-attempts-json', default='')
    p_agg.add_argument('--artifact-name', default='')

    args = parser.parse_args()
    try:
        if args.command == 'matrix':
            print(json.dumps(qualify_matrix(args.root), separators=(',', ':')))
        elif args.command == 'qualify-cell':
            expected_targets = None
            if args.expected_targets_json:
                parsed = json.loads(args.expected_targets_json)
                if isinstance(parsed, dict) and 'include' in parsed:
                    expected_targets = [row['target'] for row in parsed['include']]
                elif isinstance(parsed, list):
                    expected_targets = list(parsed)
                else:
                    raise ValueError('invalid --expected-targets-json payload')
            qualify_cell(
                tag=args.tag, sha=args.sha, target=args.target,
                runner=args.runner, cross=args.cross, suite=args.suite,
                shard_id=args.shard_id, shard_count=args.shard_count,
                bundle_dir=args.bundle_dir, bundle_run_id=args.bundle_run_id,
                bundle_artifact_id=args.bundle_artifact_id, bundle_digest=args.bundle_digest,
                run_id=args.run_id, run_attempt=args.run_attempt,
                output_path=args.output, pubkey=args.pubkey,
                expected_targets=expected_targets, smoke_script=args.smoke_script,
                scratch_dir=args.scratch,
            )
        else:
            expected_attempts = (json.loads(args.expected_cell_attempts_json)
                                 if args.expected_cell_attempts_json else None)
            aggregate_receipts(
                tag=args.tag, sha=args.sha, run_id=args.run_id,
                run_attempt=args.run_attempt, bundle_dir=args.bundle_dir,
                bundle_run_id=args.bundle_run_id, bundle_artifact_id=args.bundle_artifact_id,
                bundle_digest=args.bundle_digest, receipts_dir=args.receipts_dir,
                output_path=args.output, pubkey=args.pubkey, root=args.root,
                expected_cell_attempts=expected_attempts,
                artifact_name=args.artifact_name or None,
            )
    except (ValueError, OSError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as error:
        print('release-qualify: ' + str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
