#!/usr/bin/env python3
"""Restore, verify, and download the immutable signed release asset bundle."""
import argparse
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

_observation_spec = importlib.util.spec_from_file_location(
    'release_observation', Path(__file__).resolve().with_name('release-observation.py'))
observation = importlib.util.module_from_spec(_observation_spec)
_observation_spec.loader.exec_module(observation)
sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_policy  # noqa: E402

EXPECTED_BUNDLE_ENTRIES = frozenset({'dist', 'SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'})
TAG_PATTERN = re.compile(r'^v[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?$')
SHA_PATTERN = re.compile(r'^[0-9a-f]{40}$')
CHECKSUM_LINE_PATTERN = re.compile(r'^([0-9a-f]{64})  ([^\s/\\][^/\\]*)$')


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open('rb') as stream:
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def read(endpoint, include=False):
    result = subprocess.run(['gh', 'api', 'repos/{owner}/{repo}/' + endpoint,
                             *(['--include'] if include else [])], capture_output=True, text=True)
    if result.returncode:
        raise ValueError('incomplete_observation: GitHub read failed; retry original bundle recovery')
    return result.stdout


def read_bytes(endpoint):
    result = subprocess.run(['gh', 'api', 'repos/{owner}/{repo}/' + endpoint], capture_output=True)
    if result.returncode:
        raise ValueError('incomplete_observation: GitHub binary read failed; retry bundle download')
    return result.stdout


def verify_sha256sums(sums_path, dist_dir, expected_names=None):
    """Portable dist/-relative SHA256SUMS verifier (works identically on Linux and macOS)."""
    sums_path = Path(sums_path)
    dist_dir = Path(dist_dir)
    if not sums_path.is_file() or sums_path.is_symlink():
        raise ValueError('SHA256SUMS is missing or not a regular file')
    if not dist_dir.is_dir() or dist_dir.is_symlink():
        raise ValueError('dist directory is missing or not a directory')
    raw_lines = sums_path.read_text(encoding='utf-8').splitlines()
    if not raw_lines:
        raise ValueError('SHA256SUMS is empty')
    sums = {}
    for line in raw_lines:
        match = CHECKSUM_LINE_PATTERN.fullmatch(line)
        if not match:
            raise ValueError('malformed SHA256SUMS line: ' + line)
        checksum, name = match.groups()
        if name in ('.', '..') or '/' in name or '\\' in name or name in sums:
            raise ValueError('invalid or duplicate SHA256SUMS entry: ' + name)
        sums[name] = checksum
    if expected_names is not None:
        if set(sums) != set(expected_names):
            raise ValueError('signed checksum inventory differs from reviewed policy')
        actual_dir = {p.name for p in dist_dir.iterdir()}
        if actual_dir != set(expected_names):
            raise ValueError('dist directory inventory differs from signed checksums')
    for name, expected_hex in sorted(sums.items()):
        target = dist_dir / name
        if target.is_symlink() or not target.is_file():
            raise ValueError('missing or non-regular signed file in dist/: ' + name)
        actual_hex = sha256_file(target)
        if actual_hex != expected_hex:
            raise ValueError('signed digest mismatch in dist/: ' + name)
    return sums


def compute_bundle_digest(root, *, strict_inventory=True):
    """Canonical SHA-256 over the exact signed bundle inventory."""
    root = Path(root)
    if not root.is_dir():
        raise ValueError('bundle directory does not exist')
    top = {entry.name for entry in root.iterdir()}
    if strict_inventory:
        if top != EXPECTED_BUNDLE_ENTRIES:
            raise ValueError('signed bundle inventory differs')
    elif not EXPECTED_BUNDLE_ENTRIES.issubset(top):
        raise ValueError('signed bundle inventory incomplete')
    records = []
    for name in ('SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'):
        path = root / name
        if path.is_symlink() or not path.is_file():
            raise ValueError('bundle member is not a regular file: ' + name)
        records.append((name, sha256_file(path)))
    dist_dir = root / 'dist'
    if dist_dir.is_symlink() or not dist_dir.is_dir():
        raise ValueError('bundle dist entry is not a directory')
    for child in sorted(dist_dir.iterdir(), key=lambda p: p.name):
        if child.is_symlink() or not child.is_file():
            raise ValueError('bundle dist member is not a regular file: ' + child.name)
        records.append(('dist/' + child.name, sha256_file(child)))
    payload = ''.join(f'{rel}\0{digest}\n' for rel, digest in sorted(records)).encode('utf-8')
    return 'sha256:' + sha256_bytes(payload)


def _archive_name(tag, target):
    if not TAG_PATTERN.fullmatch(tag):
        raise ValueError('expected exact v-prefixed release tag: ' + str(tag))
    return f'af-{tag}-{target}.tar.gz'


def _parse_expected_digests(expected_digests_path, expected_digests_json, *, require=False):
    if expected_digests_path is not None:
        raw = expected_digests_path.read_text(encoding='utf-8')
        if not raw.strip():
            raise ValueError('expected target digests file is empty')
        parsed = json.loads(raw)
    elif expected_digests_json and expected_digests_json.strip():
        parsed = json.loads(expected_digests_json)
    else:
        if require:
            raise ValueError('reuse_attested=true requires non-empty --expected-digests-json')
        return None
    if not isinstance(parsed, dict) or not parsed:
        raise ValueError('expected target digests must be a non-empty JSON object')
    return parsed


def _validate_expected_digests(expected_digests, targets, *, require=False):
    if expected_digests is None:
        if require:
            raise ValueError('reuse_attested=true requires non-empty expected target digests')
        return None
    if not isinstance(expected_digests, dict) or not expected_digests:
        raise ValueError('expected target digests must be a non-empty JSON object')
    if set(expected_digests) != set(targets):
        raise ValueError('expected target digests do not match reviewed policy targets')
    normalized = {}
    for target, raw_digest in expected_digests.items():
        digest = raw_digest.removeprefix('sha256:') if isinstance(raw_digest, str) else ''
        if not re.fullmatch(r'[0-9a-f]{64}', digest):
            raise ValueError('invalid expected digest format for target: ' + target)
        normalized[target] = digest
    return normalized


def verify_dist_archives(dist_dir, tag, *, expected_targets=None, expected_digests=None,
                         require_expected_digests=False):
    """Verify exact downloaded dist/ archive inventory and attested digests before signing."""
    dist_dir = Path(dist_dir)
    if not TAG_PATTERN.fullmatch(tag):
        raise ValueError('expected exact v-prefixed release tag: ' + str(tag))
    if expected_targets is None:
        targets = [entry['target'] for entry in release_policy.build_matrix(Path.cwd())['include']]
    else:
        targets = list(expected_targets)
    normalized_digests = _validate_expected_digests(
        expected_digests, targets, require=require_expected_digests)
    if dist_dir.is_symlink() or not dist_dir.is_dir():
        raise ValueError('downloaded dist directory is missing or not a directory')
    expected_archives = {_archive_name(tag, target) for target in targets}
    actual_names = {entry.name for entry in dist_dir.iterdir()}
    if actual_names != expected_archives:
        raise ValueError('downloaded dist/ archive inventory differs from reviewed policy')
    actual_digests = {}
    for target in sorted(targets):
        archive = _archive_name(tag, target)
        path = dist_dir / archive
        if path.is_symlink() or not path.is_file():
            raise ValueError('downloaded dist/ member is not a regular file: ' + archive)
        actual_digests[target] = sha256_file(path)
    if normalized_digests is not None:
        for target, expected_hex in normalized_digests.items():
            if actual_digests[target] != expected_hex:
                raise ValueError('downloaded archive digest differs from attested target: ' + target)
    return actual_digests


def verify_bundle_dir(root, tag, source, *, pubkey=None, expected_targets=None,
                      expected_digests=None, require_expected_digests=False,
                      expected_run_id=None, repo=None, strict_inventory=True):
    """Verify bundle inventory, provenance, minisign signature, and dist/-relative SHA256SUMS."""
    root = Path(root)
    if not TAG_PATTERN.fullmatch(tag) or not SHA_PATTERN.fullmatch(source):
        raise ValueError('expected exact release tag and source SHA')
    top = {p.name for p in root.iterdir()}
    if strict_inventory:
        if top != EXPECTED_BUNDLE_ENTRIES:
            raise ValueError('signed bundle inventory differs')
    elif not EXPECTED_BUNDLE_ENTRIES.issubset(top):
        raise ValueError('signed bundle inventory incomplete')
    dist_dir = root / 'dist'
    if dist_dir.is_symlink() or not dist_dir.is_dir():
        raise ValueError('signed bundle dist entry is not a directory')
    prov_path = dist_dir / 'release-provenance.json'
    if prov_path.is_symlink() or not prov_path.is_file():
        raise ValueError('signed bundle provenance is missing or not a regular file')
    provenance = json.loads(prov_path.read_text(encoding='utf-8'))
    expected_repo = repo if repo is not None else os.environ.get('GH_REPO')
    if not isinstance(expected_repo, str) or not expected_repo.strip():
        raise ValueError('expected repository (GH_REPO) is required for provenance verification')
    if (not isinstance(provenance, dict)
            or set(provenance) != {'schema', 'version', 'source', 'repository', 'run_id'}
            or provenance['schema'] != 'af.release-provenance/1'
            or not isinstance(provenance['run_id'], str)
            or not re.fullmatch(r'[0-9]+', provenance['run_id'])
            or not isinstance(provenance['repository'], str)
            or not provenance['repository'].strip()
            or provenance['source'] != source
            or provenance['version'] != tag[1:]
            or provenance['repository'] != expected_repo
            or (expected_run_id is not None and provenance['run_id'] != str(expected_run_id))):
        raise ValueError('signed bundle provenance differs')
    for filename in ('SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'):
        member = root / filename
        if member.is_symlink() or not member.is_file():
            raise ValueError('bundle member is not a regular file: ' + filename)
    key_path = Path(pubkey) if pubkey is not None else Path('crates/af/keys/release.pub')
    subprocess.run(['minisign', '-V', '-q', '-m', str(root / 'SHA256SUMS'),
                    '-x', str(root / 'SHA256SUMS.minisig'),
                    '-p', str(key_path)], check=True)
    if expected_targets is None:
        targets = [entry['target'] for entry in release_policy.build_matrix(Path.cwd())['include']]
    else:
        targets = list(expected_targets)
    normalized_digests = _validate_expected_digests(
        expected_digests, targets, require=require_expected_digests)
    expected_archives = {_archive_name(tag, target) for target in targets}
    expected_dist = expected_archives | {'release-provenance.json'}
    actual_dist = {p.name for p in (root / 'dist').iterdir()}
    if actual_dist != expected_dist:
        raise ValueError('signed bundle dist/ inventory differs from reviewed policy')
    sums = verify_sha256sums(root / 'SHA256SUMS', root / 'dist', expected_dist)
    if normalized_digests is not None:
        for target, digest in normalized_digests.items():
            archive = _archive_name(tag, target)
            if sums.get(archive) != digest:
                raise ValueError('restored bundle digest differs from attested target: ' + target)
    return {
        'bundle_digest': compute_bundle_digest(root, strict_inventory=strict_inventory),
        'sha256sums_digest': 'sha256:' + sha256_file(root / 'SHA256SUMS'),
        'sums': sums,
        'provenance': provenance,
    }


def _verify_release_run_provenance(run_id, source):
    run = json.loads(read('actions/runs/' + str(run_id)))
    workflow = json.loads(read('actions/workflows/release.yml'))
    canonical, separator, ref = run['path'].partition('@')
    if (run.get('workflow_id') != workflow['id'] or (separator and not ref.strip())
            or run['head_sha'] != source
            or canonical != '.github/workflows/release.yml' or run['event'] != 'push'):
        raise ValueError('signed bundle has foreign workflow/source provenance')
    return run


def _safe_extract_zip(zip_path, dest_dir):
    dest_dir = Path(dest_dir).resolve()
    dest_dir.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(zip_path, 'r') as archive:
        seen_names = set()
        for info in archive.infolist():
            mode = info.external_attr >> 16
            file_type = mode & 0o170000
            if file_type == 0o120000:
                raise ValueError('signed bundle archive contains a symlink: ' + info.filename)
            if file_type not in (0, 0o100000, 0o040000):
                raise ValueError('signed bundle archive contains unsupported entry type: ' + info.filename)
            if info.is_dir() and info.filename in ('.', './'):
                continue
            raw_name = info.filename[2:] if info.filename.startswith('./') else info.filename
            if info.is_dir() and raw_name.endswith('/'):
                raw_name = raw_name[:-1]
            if not raw_name or raw_name.startswith('/') or '\\' in raw_name:
                raise ValueError('signed bundle archive contains invalid path: ' + info.filename)
            parts = raw_name.split('/')
            if any(part in ('', '.', '..') for part in parts):
                raise ValueError('signed bundle archive contains path traversal: ' + info.filename)
            canonical_name = '/'.join(parts)
            if not info.is_dir():
                if canonical_name in seen_names:
                    raise ValueError('signed bundle archive contains duplicate entry: ' + canonical_name)
                seen_names.add(canonical_name)
            target = (dest_dir / canonical_name).resolve()
            if dest_dir != target and dest_dir not in target.parents:
                raise ValueError('signed bundle archive escapes destination: ' + info.filename)
            if info.is_dir():
                if canonical_name in seen_names:
                    raise ValueError('signed bundle archive contains duplicate entry: ' + canonical_name)
                target.mkdir(parents=True, exist_ok=True)
            else:
                if target.is_dir():
                    raise ValueError('signed bundle archive entry collides with directory: ' + canonical_name)
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.open(info, 'r') as src, target.open('wb') as dst:
                    shutil.copyfileobj(src, dst)


def restore(tag, source, *, expected_digests=None, require_expected_digests=False,
            expected_targets=None):
    if not TAG_PATTERN.fullmatch(tag) or not SHA_PATTERN.fullmatch(source):
        raise ValueError('expected exact release tag and source SHA')
    if expected_targets is None:
        targets = [entry['target'] for entry in release_policy.build_matrix(Path.cwd())['include']]
    else:
        targets = list(expected_targets)
    normalized_digests = _validate_expected_digests(
        expected_digests, targets, require=require_expected_digests)
    name = 'release-signed-' + tag + '-' + source
    bundles = observation.pages(lambda endpoint: json.loads(read(endpoint)),
                                'actions/artifacts?name=' + name, 'artifacts')
    bundles = [a for a in bundles if a['name'] == name]
    releases = observation.releases(lambda endpoint: read(endpoint, include=True),
                                    retry_delays=observation.PUBLICATION_RETRY_DELAYS)
    if not bundles:
        # Even an empty draft reserves the original signed identity.
        if any(r['tag_name'] == tag for r in releases):
            raise ValueError('original signed bundle unavailable; restore retained artifact before retry')
        return {
            'reused': False,
            'restored': False,
            'bundle_name': name,
            'bundle_run_id': '',
            'bundle_artifact_id': '',
            'bundle_digest': '',
            'sha256sums_digest': '',
        }
    if len(bundles) != 1 or bundles[0].get('expired') is not False:
        raise ValueError('original signed bundle ambiguous or expired; operator recovery required')
    artifact = bundles[0]
    origin = artifact['workflow_run']
    if origin['head_sha'] != source:
        raise ValueError('signed bundle has foreign workflow/source provenance')
    _verify_release_run_provenance(origin['id'], source)
    with tempfile.TemporaryDirectory() as temporary:
        subprocess.run(['gh', 'run', 'download', str(origin['id']), '--name', name,
                        '--dir', temporary], check=True)
        root = Path(temporary)
        for extracted_entry in root.rglob('*'):
            if extracted_entry.is_symlink():
                raise ValueError('signed bundle archive contains a symlink: ' + extracted_entry.name)
        verified = verify_bundle_dir(
            root, tag, source,
            expected_targets=targets,
            expected_digests=normalized_digests,
            require_expected_digests=require_expected_digests,
            expected_run_id=str(origin['id']),
        )
        dist_dest = Path('dist')
        if dist_dest.is_symlink():
            dist_dest.unlink()
        elif dist_dest.exists():
            shutil.rmtree(dist_dest)
        shutil.copytree(root / 'dist', dist_dest, symlinks=False)
        for filename in EXPECTED_BUNDLE_ENTRIES - {'dist'}:
            dest_file = Path(filename)
            if dest_file.is_symlink():
                dest_file.unlink()
            shutil.copyfile(root / filename, dest_file)
    return {
        'reused': True,
        'restored': True,
        'bundle_name': name,
        'bundle_run_id': str(origin['id']),
        'bundle_artifact_id': str(artifact['id']),
        'bundle_digest': verified['bundle_digest'],
        'sha256sums_digest': verified['sha256sums_digest'],
    }


def download_by_id(tag, source, run_id, artifact_id, expected_digest, destination, *,
                   pubkey=None, expected_targets=None):
    """Download the exact immutable signed bundle by (run_id, artifact_id) and verify digest."""
    if not re.fullmatch(r'[0-9]+', str(run_id)) or not re.fullmatch(r'[0-9]+', str(artifact_id)):
        raise ValueError('bundle_run_id and bundle_artifact_id must be numeric IDs')
    expected_name = 'release-signed-' + tag + '-' + source
    artifact = json.loads(read('actions/artifacts/' + str(artifact_id)))
    origin = artifact.get('workflow_run') or {}
    if (str(artifact.get('id')) != str(artifact_id)
            or artifact.get('name') != expected_name
            or artifact.get('expired') is not False
            or str(origin.get('id')) != str(run_id)
            or origin.get('head_sha') != source):
        raise ValueError('signed bundle artifact metadata does not match expected identity')
    _verify_release_run_provenance(run_id, source)
    raw_zip = read_bytes('actions/artifacts/' + str(artifact_id) + '/zip')
    destination = Path(destination)
    with tempfile.TemporaryDirectory() as temporary:
        zip_path = Path(temporary) / 'bundle.zip'
        zip_path.write_bytes(raw_zip)
        staging = Path(temporary) / 'extracted'
        _safe_extract_zip(zip_path, staging)
        verified = verify_bundle_dir(
            staging, tag, source,
            pubkey=pubkey,
            expected_targets=expected_targets,
            expected_run_id=str(run_id),
        )
        if verified['bundle_digest'] != expected_digest:
            raise ValueError('downloaded signed bundle digest differs from signed identity')
        if destination.exists() and destination.resolve() != Path.cwd().resolve():
            shutil.rmtree(destination)
        destination.mkdir(parents=True, exist_ok=True)
        if (destination / 'dist').exists():
            shutil.rmtree(destination / 'dist')
        shutil.copytree(staging / 'dist', destination / 'dist')
        for filename in EXPECTED_BUNDLE_ENTRIES - {'dist'}:
            shutil.copyfile(staging / filename, destination / filename)
    return verified


def _write_outputs(values):
    output_path = os.environ.get('GITHUB_OUTPUT')
    if output_path:
        with open(output_path, 'a', encoding='utf-8') as output:
            for key, value in values.items():
                text = str(value).lower() if isinstance(value, bool) else str(value)
                output.write(f'{key}={text}\n')
    else:
        print(json.dumps(values, sort_keys=True))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('tag')
    parser.add_argument('source')
    parser.add_argument('--expected-digests', type=Path, default=None,
                        help='Optional JSON file mapping target -> expected sha256 hex')
    parser.add_argument('--expected-digests-json', default='',
                        help='Optional JSON string mapping target -> expected sha256 hex')
    parser.add_argument('--require-expected-digests', action='store_true',
                        help='Fail closed if expected target digests are missing or empty')
    parser.add_argument('--expected-run-id', default='',
                        help='Optional expected workflow run_id in release-provenance.json')
    parser.add_argument('--verify-dist', action='store_true',
                        help='Verify downloaded dist/ archive inventory and attested digests before signing')
    parser.add_argument('--compute-digest', action='store_true',
                        help='Verify local signed bundle and emit bundle_digest and sha256sums_digest')
    parser.add_argument('--download-by-id', action='store_true',
                        help='Download signed bundle by exact (run_id, artifact_id) and verify digest')
    parser.add_argument('--dir', type=Path, default=Path('.'),
                        help='Local bundle directory for --verify-dist / --compute-digest')
    parser.add_argument('--dest', type=Path, default=Path('.'),
                        help='Destination directory for --download-by-id')
    parser.add_argument('--run-id', default='')
    parser.add_argument('--artifact-id', default='')
    parser.add_argument('--expected-digest', default='')
    parser.add_argument('--expected-targets-json', default='',
                        help='Optional JSON build_matrix or target list for target verification')
    parser.add_argument('--pubkey', type=Path, default=None)
    args = parser.parse_args()

    expected_targets = None
    if args.expected_targets_json:
        parsed = json.loads(args.expected_targets_json)
        if isinstance(parsed, dict) and 'include' in parsed:
            expected_targets = [row['target'] for row in parsed['include']]
        elif isinstance(parsed, list):
            expected_targets = list(parsed)
        else:
            raise ValueError('invalid --expected-targets-json payload')

    expected_digests = _parse_expected_digests(
        args.expected_digests, args.expected_digests_json,
        require=args.require_expected_digests,
    )

    if args.verify_dist:
        if not TAG_PATTERN.fullmatch(args.tag) or not SHA_PATTERN.fullmatch(args.source):
            raise ValueError('expected exact release tag and source SHA')
        verify_dist_archives(
            args.dir / 'dist', args.tag,
            expected_targets=expected_targets,
            expected_digests=expected_digests,
            require_expected_digests=args.require_expected_digests,
        )
        return

    if args.compute_digest:
        verified = verify_bundle_dir(
            args.dir, args.tag, args.source,
            pubkey=args.pubkey, expected_targets=expected_targets,
            expected_digests=expected_digests,
            require_expected_digests=args.require_expected_digests,
            expected_run_id=args.expected_run_id or None,
            strict_inventory=False,
        )
        _write_outputs({
            'bundle_name': 'release-signed-' + args.tag + '-' + args.source,
            'bundle_digest': verified['bundle_digest'],
            'sha256sums_digest': verified['sha256sums_digest'],
        })
        return

    if args.download_by_id:
        verified = download_by_id(
            args.tag, args.source, args.run_id, args.artifact_id,
            args.expected_digest, args.dest,
            pubkey=args.pubkey, expected_targets=expected_targets,
        )
        _write_outputs({
            'bundle_digest': verified['bundle_digest'],
            'sha256sums_digest': verified['sha256sums_digest'],
        })
        return

    result = restore(
        args.tag, args.source,
        expected_digests=expected_digests,
        require_expected_digests=args.require_expected_digests,
        expected_targets=expected_targets,
    )
    _write_outputs(result)


if __name__ == '__main__':
    main()
