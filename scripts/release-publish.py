#!/usr/bin/env python3
"""Reconcile one protected runner's draft/assets before publication; never clobber."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True

_observation_spec = importlib.util.spec_from_file_location(
    'release_observation', Path(__file__).resolve().with_name('release-observation.py'))
observation = importlib.util.module_from_spec(_observation_spec)
_observation_spec.loader.exec_module(observation)

_bundle_spec = importlib.util.spec_from_file_location(
    'release_bundle', Path(__file__).resolve().with_name('release-bundle.py'))
release_bundle = importlib.util.module_from_spec(_bundle_spec)
_bundle_spec.loader.exec_module(release_bundle)

_qualify_spec = importlib.util.spec_from_file_location(
    'release_qualify', Path(__file__).resolve().with_name('release-qualify.py'))
release_qualify = importlib.util.module_from_spec(_qualify_spec)
_qualify_spec.loader.exec_module(release_qualify)

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_policy  # noqa: E402

AGGREGATE_SCHEMA = 'af.release-qualify-aggregate/1'


def gh(*args):
    result = subprocess.run(['gh', *map(str, args)], capture_output=True, text=True)
    if result.returncode:
        raise ValueError('GitHub effect/read failed; rerun to reconcile before retry')
    return result.stdout


def find_release(tag):
    rows = observation.releases(lambda endpoint: gh(
        'api', 'repos/{owner}/{repo}/' + endpoint, '--include'),
        retry_delays=observation.PUBLICATION_RETRY_DELAYS)
    return next((row for row in rows if row['tag_name'] == tag), None)


def canonical_aggregate_digest(document):
    body = {k: v for k, v in document.items() if k != 'aggregate_digest'}
    encoded = (json.dumps(body, sort_keys=True, separators=(',', ':')) + '\n').encode('utf-8')
    return 'sha256:' + hashlib.sha256(encoded).hexdigest()


def verify_qualify_aggregate(path, tag, source, sums, bundle_digest, targets,
                             expected_aggregate_digest=None,
                             expected_bundle_run_id=None,
                             expected_bundle_artifact_id=None,
                             expected_run_id=None):
    """Fail-closed verification of the Stable exact-payload qualification aggregate receipt."""
    aggregate_path = Path(path)
    if not aggregate_path.is_file() or aggregate_path.is_symlink():
        raise ValueError('missing Stable qualification aggregate receipt: ' + str(aggregate_path))
    doc = json.loads(aggregate_path.read_text(encoding='utf-8'))
    expected_keys = {
        'schema', 'tag', 'sha', 'run_id', 'run_attempt',
        'bundle_run_id', 'bundle_artifact_id', 'bundle_digest',
        'sha256sums_digest', 'cells', 'aggregate_digest',
    }
    if not isinstance(doc, dict) or set(doc) != expected_keys:
        raise ValueError('malformed Stable qualification aggregate receipt')
    if doc['schema'] != AGGREGATE_SCHEMA:
        raise ValueError('unsupported Stable qualification aggregate schema: ' + str(doc['schema']))
    if (not isinstance(doc['run_id'], str)
            or not re.fullmatch(r'[0-9]+', doc['run_id'])
            or type(doc['run_attempt']) is not int
            or doc['run_attempt'] < 1
            or not isinstance(doc['bundle_run_id'], str)
            or not re.fullmatch(r'[0-9]+', doc['bundle_run_id'])
            or not isinstance(doc['bundle_artifact_id'], str)
            or not re.fullmatch(r'[0-9]+', doc['bundle_artifact_id'])):
        raise ValueError('malformed Stable qualification aggregate run/bundle identity')
    computed = canonical_aggregate_digest(doc)
    if doc['aggregate_digest'] != computed:
        raise ValueError('Stable qualification aggregate digest mismatch')
    if expected_aggregate_digest is not None and doc['aggregate_digest'] != expected_aggregate_digest:
        raise ValueError('Stable qualification aggregate digest differs from workflow output')
    if expected_run_id is not None and doc['run_id'] != str(expected_run_id):
        raise ValueError('Stable qualification aggregate run_id differs from workflow run')
    if expected_bundle_run_id is not None and doc['bundle_run_id'] != str(expected_bundle_run_id):
        raise ValueError('Stable qualification aggregate bundle_run_id differs from signed bundle')
    if expected_bundle_artifact_id is not None and doc['bundle_artifact_id'] != str(expected_bundle_artifact_id):
        raise ValueError('Stable qualification aggregate bundle_artifact_id differs from signed bundle')
    sums_digest = 'sha256:' + release_bundle.sha256_file(Path('SHA256SUMS'))
    if (doc['tag'] != tag or doc['sha'] != source
            or doc['bundle_digest'] != bundle_digest
            or doc['sha256sums_digest'] != sums_digest):
        raise ValueError('Stable qualification aggregate identity differs from signed bundle')
    expected_matrix = release_qualify.qualify_matrix(Path.cwd())['include']
    expected_by_key = {
        (row['target'], row['suite'], row['shard_id']): row
        for row in expected_matrix
    }
    cells = doc['cells']
    if not isinstance(cells, list) or not cells:
        raise ValueError('Stable qualification aggregate contains no cells')
    seen_targets = set()
    seen_cells = set()
    for cell in cells:
        if not isinstance(cell, dict) or cell.get('status') != 'passed':
            raise ValueError('Stable qualification cell did not pass')
        target = cell.get('target')
        cell_key = (target, cell.get('suite'), cell.get('shard_id'))
        if cell_key not in expected_by_key:
            raise ValueError('unexpected Stable qualification cell: ' + repr(cell_key))
        if cell_key in seen_cells:
            raise ValueError('duplicate Stable qualification cell: ' + repr(cell_key))
        seen_cells.add(cell_key)
        expected_cell = expected_by_key[cell_key]
        cell_attempt = cell.get('cell_run_attempt')
        if (cell.get('runner') != expected_cell['os']
                or cell.get('cross') != expected_cell['cross']
                or cell.get('shard_count') != expected_cell['shard_count']
                or type(cell_attempt) is not int
                or not (1 <= cell_attempt <= doc['run_attempt'])
                or not isinstance(cell.get('receipt_digest'), str)
                or not re.fullmatch(r'sha256:[0-9a-f]{64}', cell['receipt_digest'])):
            raise ValueError('Stable qualification cell metadata mismatch: ' + repr(cell_key))
        expected_archive = f'af-{tag}-{target}.tar.gz'
        if (target not in targets
                or cell.get('archive_name') != expected_archive
                or cell.get('archive_sha256') != sums.get(expected_archive)
                or not re.fullmatch(r'[0-9a-f]{64}', str(cell.get('executable_sha256', '')))
                or cell.get('observed_suite_inventory') != list(release_qualify.REQUIRED_SUITE_INVENTORY)):
            raise ValueError('Stable qualification cell archive/target mismatch: ' + str(target))
        actual_exe_sha = release_qualify.archive_executable_sha256(Path('dist') / expected_archive)
        if cell['executable_sha256'] != actual_exe_sha:
            raise ValueError('Stable qualification cell executable digest differs from dist archive: ' + str(target))
        seen_targets.add(target)
    if seen_cells != set(expected_by_key) or seen_targets != set(targets):
        raise ValueError('Stable qualification aggregate does not cover every release target')
    return doc


def publish(tag, source, files, notes, *, qualify_aggregate=None, expected_aggregate_digest=None,
            expected_bundle_run_id=None, expected_bundle_artifact_id=None,
            expected_bundle_digest=None, expected_run_id=None):
    if not re.fullmatch(r'v[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?', tag) or not re.fullmatch('[0-9a-f]{40}', source):
        raise ValueError('expected exact release tag and source SHA')
    expected_repo = os.environ.get('GH_REPO')
    if not isinstance(expected_repo, str) or not expected_repo.strip():
        raise ValueError('expected repository (GH_REPO) is required for publication verification')
    provenance = json.loads(Path('dist/release-provenance.json').read_text())
    if (not isinstance(provenance, dict)
            or set(provenance) != {'schema', 'version', 'source', 'repository', 'run_id'}
            or provenance['schema'] != 'af.release-provenance/1'
            or not isinstance(provenance['run_id'], str)
            or not re.fullmatch('[0-9]+', provenance['run_id'])
            or not isinstance(provenance['repository'], str)
            or not provenance['repository'].strip()
            or provenance['source'] != source or provenance['version'] != tag[1:]
            or provenance['repository'] != expected_repo):
        raise ValueError('local provenance differs from publication identity')
    if expected_bundle_run_id is not None and provenance['run_id'] != str(expected_bundle_run_id):
        raise ValueError('local provenance run_id differs from signed bundle')
    targets = [entry['target'] for entry in release_policy.build_matrix(Path.cwd())['include']]
    expected_archives = {'af-' + tag + '-' + target + '.tar.gz' for target in targets}
    if {p.name for p in files if p.suffix == '.gz'} != expected_archives:
        raise ValueError('platform archive inventory differs from reviewed policy')
    subprocess.run(['minisign', '-V', '-q', '-m', 'SHA256SUMS',
                    '-x', 'SHA256SUMS.minisig',
                    '-p', 'crates/af/keys/release.pub'], check=True)
    sums = release_bundle.verify_sha256sums(
        Path('SHA256SUMS'), Path('dist'), expected_archives | {'release-provenance.json'})
    for path in files:
        if path.name in expected_archives | {'release-provenance.json'}:
            if hashlib.sha256(path.read_bytes()).hexdigest() != sums.get(path.name):
                raise ValueError('local signed digest differs: ' + path.name)
    bundle_digest = release_bundle.compute_bundle_digest(Path.cwd(), strict_inventory=False)
    if expected_bundle_digest is not None and bundle_digest != expected_bundle_digest:
        raise ValueError('local signed bundle digest differs from signed identity')
    is_prerelease = '-rc.' in tag
    effective_bundle_run_id = expected_bundle_run_id if expected_bundle_run_id is not None else provenance['run_id']
    if not is_prerelease:
        if qualify_aggregate is None:
            raise ValueError('Stable release publication requires verified --qualify-aggregate receipt')
        verify_qualify_aggregate(
            qualify_aggregate, tag, source, sums, bundle_digest, targets,
            expected_aggregate_digest=expected_aggregate_digest,
            expected_bundle_run_id=effective_bundle_run_id,
            expected_bundle_artifact_id=expected_bundle_artifact_id,
            expected_run_id=expected_run_id,
        )
    elif qualify_aggregate is not None:
        verify_qualify_aggregate(
            qualify_aggregate, tag, source, sums, bundle_digest, targets,
            expected_aggregate_digest=expected_aggregate_digest,
            expected_bundle_run_id=effective_bundle_run_id,
            expected_bundle_artifact_id=expected_bundle_artifact_id,
            expected_run_id=expected_run_id,
        )
    release = find_release(tag)
    if release is None:
        flags = ['--prerelease'] if is_prerelease else []
        gh('release', 'create', tag, '--verify-tag', '--target', source,
           '--title', tag, '--notes-file', notes, '--draft', *flags)
        # A lost reply returns failure; next invocation reads the durable draft.
        release = find_release(tag)
        if release is None:
            raise ValueError('created draft is not visible; rerun to reconcile')
    if release['target_commitish'] != source:
        raise ValueError('release target differs from exact publication source')
    existing = {asset['name'] for asset in release['assets']}
    expected = {path.name for path in files}
    if existing - expected:
        raise ValueError('foreign release assets; operator reconciliation required')
    for path in files:
        if path.name in existing:
            with tempfile.TemporaryDirectory() as temporary:
                gh('release', 'download', tag, '--pattern', path.name, '--dir', temporary)
                downloaded = Path(temporary) / path.name
                if downloaded.read_bytes() != path.read_bytes():
                    raise ValueError('conflicting published asset ' + path.name)
        else:
            if not release['draft']:
                raise ValueError('published release is incomplete; refuse mutation')
            gh('release', 'upload', tag, path)
    # Verify the entire remote inventory before the visibility effect.
    remote = json.loads(gh('api', 'repos/{owner}/{repo}/releases/' + str(release['id'])))
    if {a['name'] for a in remote['assets']} != expected:
        raise ValueError('remote assets incomplete; rerun to reconcile')
    if release['draft']:
        gh('release', 'edit', tag, '--draft=false')
    print('published %s; assets %s' % (tag, hashlib.sha256('\n'.join(sorted(expected)).encode()).hexdigest()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('tag')
    parser.add_argument('source')
    parser.add_argument('--qualify-aggregate', type=Path, default=None,
                        help='Verified Stable exact-payload qualification aggregate receipt')
    parser.add_argument('--expected-aggregate-digest', default=None,
                        help='Expected aggregate_digest from qualify-aggregate job output')
    parser.add_argument('--expected-bundle-run-id', default=None,
                        help='Expected bundle_run_id from sign-bundle job output')
    parser.add_argument('--expected-bundle-artifact-id', default=None,
                        help='Expected bundle_artifact_id from sign-bundle job output')
    parser.add_argument('--expected-bundle-digest', default=None,
                        help='Expected bundle_digest from sign-bundle job output')
    parser.add_argument('--expected-run-id', default=None,
                        help='Expected workflow run_id in qualify-aggregate receipt')
    args = parser.parse_args()
    try:
        publish(args.tag, args.source,
                [*sorted(Path('dist').glob('*.tar.gz')), Path('dist/release-provenance.json'), Path('SHA256SUMS'),
                 Path('SHA256SUMS.minisig'), Path('install.sh')], Path('notes.md'),
                qualify_aggregate=args.qualify_aggregate,
                expected_aggregate_digest=args.expected_aggregate_digest,
                expected_bundle_run_id=args.expected_bundle_run_id,
                expected_bundle_artifact_id=args.expected_bundle_artifact_id,
                expected_bundle_digest=args.expected_bundle_digest,
                expected_run_id=args.expected_run_id)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print('release-publish: ' + str(error), file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
