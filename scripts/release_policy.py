"""Render reviewed release policy from DevRec and fingerprint the exact checkout."""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
import devrec_records

CATALOG_IDENTITY = 'devrec:test-catalog'
REQUIRED_VALIDATION_INPUTS = {
    '.github/workflows/ci.yml', '.github/workflows/validate.yml', 'scripts/test-classes.py',
    'scripts/devrec_records.py', CATALOG_IDENTITY,
}
RELEASE_VERSION = r'[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?'
RELEASE_HEADING = re.compile(rf'^## \[({RELEASE_VERSION})\]([^\n]*)$', re.M)
TARGET_MARKER = '<!-- af-release-targets:v1 '
TARGET = r'[a-z0-9_]+-(?:apple-darwin|unknown-linux-musl)'
# Rust triples supported by the pinned toolchain and their Ubuntu user-mode
# emulators. The Rust architecture prefix and QEMU name can differ.
QEMU = {
    'aarch64-unknown-linux-musl': 'qemu-aarch64-static',
    'i686-unknown-linux-musl': 'qemu-i386-static',
    'powerpc64le-unknown-linux-musl': 'qemu-ppc64le-static',
    'riscv64gc-unknown-linux-musl': 'qemu-riscv64-static',
}
# The archive hashes for rc.3 and rc.4 come from the published inventories.
# The adoption base already pins rc.8 to the exact reviewed hashes below.
PUBLISHED_DIGESTS = {
    '0.15.3-rc.3': {
        'aarch64-apple-darwin': '114844419a4166e016d9b5514bbebc4af450a3a3ca75bbb7fdca1bef1d2c4cb5',
        'aarch64-unknown-linux-musl': '941cd0fd73483f36c2fcf925197dc4367b5a42a084a8ebd6491316cfd5f13bd4',
        'x86_64-unknown-linux-musl': '706511bef8bd2ef5264a18d554c69029d7434e28613ea302be94d1de0295f770',
    },
    '0.15.3-rc.4': {
        'aarch64-apple-darwin': 'f09543b1d7f4629c8cb8a03cf816521b2a7ff860681c359140e9164e33d54746',
        'aarch64-unknown-linux-musl': 'b83e1a67747a83c2d8fa997f0b401451daf2e2172d6a6f13227d7d162ae47996',
        'x86_64-unknown-linux-musl': '4a1580904d73f59dcbfa9ab8625180134ddb767284641ef067d4dfe023eec269',
    },
    '0.15.3-rc.8': {
        'aarch64-apple-darwin': '0026667284f6e2e4ed9f262854a9de6af746b04224b4054756f02c5720e6211c',
        'aarch64-unknown-linux-musl': '18e4bcb881dceb9e12a1dafe74d002c077d4b33be6192596d596fe1226f3f191',
        'x86_64-unknown-linux-musl': 'a0b09c544b490b175bb8a8bf8f713348cb5794c94f7f53dcbde6fcdcee5979c4',
    },
}
# The adoption base prepared rc.9 with this target inventory before target
# snapshots were recorded. A pin for rc.9 still requires its signed checksums.
PRE_SNAPSHOT_TARGETS = {
    '0.15.3-rc.9': ('aarch64-apple-darwin', 'aarch64-unknown-linux-musl', 'x86_64-unknown-linux-musl'),
}


def release_sections(changelog):
    sections = {}
    for section in re.split(r'(?=^## )', changelog, flags=re.M):
        heading = RELEASE_HEADING.match(section)
        if not heading:
            continue
        version, status = heading.groups()
        if version in sections:
            raise ValueError(f'duplicate changelog release section for {version}')
        lines = [line for line in section.splitlines() if line.startswith('<!-- af-release-targets:')]
        targets = None
        if lines:
            if len(lines) != 1 or not lines[0].startswith(TARGET_MARKER) or not lines[0].endswith(' -->'):
                raise ValueError(f'invalid release target snapshot for {version}')
            targets = lines[0][len(TARGET_MARKER):-len(' -->')].split(' ')
            if targets != sorted(set(targets)) or any(not re.fullmatch(TARGET, target) for target in targets):
                raise ValueError(f'invalid release target snapshot for {version}')
        sections[version] = ('[YANKED]' in status, targets)
    return sections


def release_targets(sections, version):
    if not isinstance(version, str) or not re.fullmatch(RELEASE_VERSION, version):
        raise ValueError('invalid pinned release version')
    yanked, targets = sections.get(version, (False, None))
    if yanked:
        raise ValueError(f'yanked release {version} has no published targets')
    historical = PUBLISHED_DIGESTS.get(version) or PRE_SNAPSHOT_TARGETS.get(version)
    if historical:
        historical = sorted(historical)
        if targets is not None and targets != historical:
            raise ValueError(f'release target snapshot differs from the published targets for {version}')
        return historical
    if targets is not None:
        return targets
    core, _, rc = version.partition('-rc.')
    # Earlier supported archive-only pins used the original three-target policy.
    if tuple(map(int, core.split('.'))) < (0, 15, 3) or (core == '0.15.3' and rc in ('1', '2')):
        return sorted(PUBLISHED_DIGESTS['0.15.3-rc.3'])
    raise ValueError(f'missing release target snapshot for {version}')


def verify_release_history(before, after):
    for version, (_, targets) in before.items():
        if after.get(version, (False, None))[1] != targets:
            raise ValueError(f'release target history changed for {version}')


def verify_release_targets(sections, version, selected):
    if version not in sections or release_targets(sections, version) != selected:
        raise ValueError(f'release target snapshot differs from the reviewed matrix for {version}')


def normalized_sha(text):
    return hashlib.sha256(text.strip().encode()).hexdigest()


def package_emulator(target, runner, cross):
    if (target, runner, cross) in (
            ('aarch64-apple-darwin', 'macos-latest', 'none'),
            ('x86_64-unknown-linux-musl', 'ubuntu-24.04', 'zig')):
        return None
    if runner == 'ubuntu-24.04' and cross == 'zig-qemu' and target in QEMU:
        return QEMU[target]
    raise ValueError(f'policy_version: invalid release build target {target} '
                     f'for {runner} with {cross}')


def write_package_runner(path, target, runner, cross):
    emulator = package_emulator(target, runner, cross)
    binary = Path.cwd() / 'target' / target / 'release' / 'af'
    command = [emulator, str(binary)] if emulator else [str(binary)]
    path.write_text(f'#!/bin/sh\nexec {shlex.join(command)} "$@"\n', encoding='utf-8')
    path.chmod(0o755)


def build_matrix(root, *, projected=None):
    if projected is None:
        projected = devrec_records.project(root)
    targets = devrec_records.bodies(projected, 'release-target')
    matrix = []
    for target, platform in targets.items():
        if (not isinstance(platform, dict) or set(platform) != {'os', 'cross', 'order'}
                or not isinstance(platform['os'], str)
                or not isinstance(platform['cross'], str)
                or type(platform['order']) is not int or platform['order'] < 0):
            raise ValueError(f'policy_version: invalid release build platform for {target}')
        runner, cross = platform['os'], platform['cross']
        package_emulator(target, runner, cross)
        matrix.append((platform['order'], target, {'target': target, 'os': runner, 'cross': cross}))
    if not matrix:
        raise ValueError('policy_version: missing release build targets')
    return {'include': [row for _, _, row in sorted(matrix)]}


def reviewed_pin_projection(root, base):
    """Reuse DevRec admission at the PR base only for a byte-identical record set."""
    require_base_sha(base)
    baseline, fragments = devrec_records.capture(root)
    files = {devrec_records.RECORDS / name: body for name, body in fragments}
    if baseline is not None:
        files[devrec_records.BASELINE] = baseline
    paths = (devrec_records.BASELINE, devrec_records.RECORDS,
             devrec_records.STATE / 'config.json', devrec_records.STATE / 'transaction.json')
    entries = {}
    tree = reviewed_git(root, 'ls-tree', '-rz', '--full-tree', base + '^{commit}', '--', *paths)
    for entry in tree.split(b'\0')[:-1]:
        metadata, name = entry.split(b'\t', 1)
        mode, kind, oid = metadata.split()
        if mode in (b'100644', b'100755') and kind == b'blob':
            entries[name] = oid
        else:
            raise ValueError('invalid DevRec record path at the reviewed PR base')
    algorithm = 'sha1' if len(base) == 40 else 'sha256'
    captured = {os.fsencode(path): hashlib.new(
        algorithm, f'blob {len(body)}\0'.encode() + body).hexdigest().encode()
        for path, body in files.items()}
    if entries != captured:
        raise ValueError('DevRec record inputs differ from the reviewed PR base')
    return devrec_records.active_records(devrec_records.source_records(baseline, fragments))


def require_base_sha(base):
    if not re.fullmatch(r'(?:[0-9a-f]{40}|[0-9a-f]{64})', base):
        raise ValueError('pin validation requires the reviewed PR base commit SHA')


def reviewed_git(root, *args):
    return subprocess.run(
        ['git', *args], cwd=root, capture_output=True, check=True, timeout=30,
        env={**os.environ, 'GIT_NO_REPLACE_OBJECTS': '1',
             'GIT_NO_LAZY_FETCH': '1', 'GIT_ALLOW_PROTOCOL': ''}).stdout


def validation(projected):
    commands = devrec_records.bodies(projected, 'release-validation')
    if not commands or any(
            not re.fullmatch(r'[0-9]{3}', key) or not isinstance(argv, list) or not argv
            or any(not isinstance(arg, str) or not arg for arg in argv)
            for key, argv in commands.items()):
        raise ValueError('policy_version: expected nonempty ordered validation commands')
    return [commands[key] for key in sorted(commands)]


def pr_validation(root, catalog_bytes, projected):
    workflow = devrec_records.bodies(projected, 'release-pr-workflow')
    membership = devrec_records.bodies(projected, 'release-pr-input')
    if workflow != {'workflow': 'ci.yml'} or not REQUIRED_VALIDATION_INPUTS <= membership.keys():
        raise ValueError('policy_version: reviewed release PR workflow policy missing')
    fingerprints = {}
    for path, kind in sorted(membership.items()):
        if path == CATALOG_IDENTITY and kind == 'catalog':
            text = catalog_bytes(root, projected=projected).decode()
        elif kind == 'file' and devrec_records.relative(path) and ':' not in path:
            text = (root / path).read_text()
        else:
            raise ValueError(f'policy_version: invalid reviewed validation input {path}')
        fingerprints[path] = normalized_sha(text)
    return {'workflow': workflow['workflow'], 'source_files': fingerprints}


def declaration(root, catalog_bytes, *, projected=None):
    if projected is None:
        projected = devrec_records.project(root)
    statements = []
    for key, statement in sorted(devrec_records.bodies(projected, 'release-compatibility').items()):
        if not isinstance(statement, str) or not statement.strip():
            raise ValueError(f'{key}: empty compatibility statement')
        statements.append(statement.strip())
    if not statements:
        raise ValueError('missing release compatibility statement')
    features = []
    for path, row in devrec_records.bodies(projected, 'release-feature').items():
        if (not isinstance(row, dict) or set(row) != {'order', 'tokens'}
                or type(row['order']) is not int or row['order'] < 0):
            raise ValueError(f'{path}: invalid reviewed release capability order')
        tokens = row['tokens']
        if (not devrec_records.relative(path) or not isinstance(tokens, list) or not tokens
                or any(not isinstance(token, str) or not token for token in tokens)):
            raise ValueError(f'{path}: invalid reviewed release capability')
        features.append((row['order'], path, tokens))
    return {'schema': 'af.dev-release-policy/3',
            'targets': [entry['target'] for entry in build_matrix(root, projected=projected)['include']],
            'validation': validation(projected),
            'pr_validation': pr_validation(root, catalog_bytes, projected),
            'compatibility': '\n\n'.join(statements),
            'required_features': {path: tokens for _, path, tokens in sorted(features)}}


if __name__ == '__main__':
    root = Path(__file__).resolve().parents[1]
    try:
        if sys.argv[1:] == ['--matrix']:
            print(json.dumps(build_matrix(root), separators=(',', ':')))
        elif len(sys.argv) == 6 and sys.argv[1] == '--write-package-runner':
            write_package_runner(Path(sys.argv[2]), *sys.argv[3:])
        elif len(sys.argv) == 3 and sys.argv[1] == '--verify-release-targets':
            version = sys.argv[2]
            sections = release_sections((root / 'CHANGELOG.md').read_text())
            selected = sorted(row['target'] for row in build_matrix(root)['include'])
            verify_release_targets(sections, version, selected)
        else:
            sys.exit('usage: release_policy.py --matrix | --verify-release-targets VERSION'
                     ' | --write-package-runner PATH TARGET RUNNER CROSS')
    except (OSError, ValueError) as error:
        sys.exit('release policy: ' + str(error))
