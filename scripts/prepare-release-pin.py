#!/usr/bin/env python3
"""Prepare only the repository af pin from an explicitly selected signed published release."""
import argparse
from contextlib import contextmanager
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import selectors
import stat
import subprocess
import sys
import tempfile
import time

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts/performance'))
from perflab._vendor import tomli
spec = importlib.util.spec_from_file_location('af_pin', ROOT / 'scripts/af-pin.py')
pin = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pin)


def command(argv, limit=128 * 1024):
    """Bound transport time/output and discard potentially credential-bearing diagnostics."""
    with subprocess.Popen(argv, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          env={**os.environ, 'GH_HOST': 'github.com'}) as process:
        try:
            data = bytearray()
            deadline = time.monotonic() + 60
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while True:
                    seconds = deadline - time.monotonic()
                    if seconds <= 0 or not selector.select(seconds):
                        raise ValueError('release command timed out')
                    chunk = os.read(process.stdout.fileno(), min(8192, limit + 1 - len(data)))
                    if not chunk:
                        break
                    data.extend(chunk)
                    if len(data) > limit:
                        raise ValueError('release response exceeds byte budget')
            if process.wait(timeout=max(.01, deadline - time.monotonic())):
                raise ValueError('release transport/signature command failed')
            return bytes(data)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()


def owned(path, directory=False):
    for component in (*reversed(path.parents), path):
        if component.is_symlink():
            raise ValueError('symlink path refused')
    metadata = path.stat()
    if (metadata.st_uid != os.getuid() or metadata.st_mode & 0o022
            or (metadata.st_nlink != 1 and not directory)
            or not (stat.S_ISDIR(metadata.st_mode) if directory else stat.S_ISREG(metadata.st_mode))):
        raise ValueError('foreign or unsafe path refused')
    return metadata


LEASE = 'AF_PIN_LEASE_FD'


@contextmanager
def checkout_lease(inherited=None):
    """Serialize refreshes across linked worktrees without creating a lock file."""
    if any(name in os.environ for name in ('GIT_DIR', 'GIT_WORK_TREE', 'GIT_INDEX_FILE',
                                           'GIT_COMMON_DIR')):
        raise ValueError('redirected Git checkout metadata')
    dot_git = ROOT / '.git'
    owned(dot_git, directory=dot_git.is_dir())
    git_dir, common_dir = map(Path, command([
        'git', 'rev-parse', '--path-format=absolute', '--git-dir', '--git-common-dir'
    ]).decode().splitlines())
    for path in (git_dir, common_dir):
        if not path.is_absolute() or (path.is_relative_to(ROOT) and not path.is_relative_to(dot_git)):
            raise ValueError('unexpected Git metadata directory')
        owned(path, directory=True)
    metadata = common_dir.stat()
    fd = inherited if inherited is not None else os.open(
        common_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        opened = os.fstat(fd)
        if (opened.st_dev, opened.st_ino) != (metadata.st_dev, metadata.st_ino):
            raise ValueError('Git metadata directory changed')
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        require_idle_git(git_dir)
        yield git_dir, fd
    finally:
        if inherited is None:
            os.close(fd)


def require_idle_git(git_dir):
    for name in ('index.lock', 'HEAD.lock', 'MERGE_HEAD', 'CHERRY_PICK_HEAD',
                 'REVERT_HEAD', 'rebase-apply', 'rebase-merge', 'sequencer'):
        if os.path.lexists(git_dir / name):
            raise ValueError('another Git operation is in progress')


def checkout_commit(git_dir, base, version, paths):
    """Build the pin commit without ever staging files in the checkout index."""
    with tempfile.TemporaryDirectory(prefix='af-pin-', dir=git_dir) as scratch:
        env = {**os.environ, 'GIT_INDEX_FILE': str(Path(scratch) / 'index')}

        def git(*args):
            return subprocess.check_output(['git', *args], env=env).decode().strip()

        git('read-tree', base)
        git('add', '--', *paths)
        expected = '\n'.join([f'M\t{paths[0]}', *(f'A\t{path}' for path in paths[1:])])
        if git('diff', '--cached', '--name-status', '--no-renames', base) != expected:
            raise ValueError('staged pin commit differs from reviewed paths')
        tree = git('write-tree')
        # Git attributes/filters must not change the bytes we just authenticated.
        for path in paths:
            staged = subprocess.check_output(['git', 'show', f'{tree}:{path}'])
            if staged != Path(path).read_bytes():
                raise ValueError('staged pin bytes differ from the checkout')
        return git('commit-tree', tree, '-p', base, '-m', f'Pin af {version} in .af/af.lock',
                   '-m', 'Signed release digests; only the af pin moved. CI and human merge are required.')


def prepare(version, repo, check=False, check_exact=False):
    inherited = os.environ.get(LEASE)
    with checkout_lease(int(inherited) if inherited is not None else None) as (git_dir, _):
        prepare_locked(version, repo, check, check_exact, git_dir)


def prepare_locked(version, repo, check, check_exact, git_dir):
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?', version):
        raise ValueError('expected exact release version')
    if not re.fullmatch(r'[A-Za-z0-9-]+/[A-Za-z0-9_.-]+', repo):
        raise ValueError('expected GitHub OWNER/REPO')
    origin = command(['git', 'config', '--get-all', 'remote.origin.url']).decode().strip()
    if origin not in ('https://github.com/' + repo, 'https://github.com/' + repo + '.git',
                      'git@github.com:' + repo + '.git'):
        raise ValueError('origin differs from selected GitHub repository')
    lock = ROOT / '.af/af.lock'
    owned(lock.parent, directory=True)
    metadata = owned(lock)
    with lock.open('rb') as stream:
        before = stream.read(1024 * 1024 + 1)
    if len(before) > 1024 * 1024:
        raise ValueError('lock exceeds byte budget')
    key_path = ROOT / pin.RELEASE_KEY
    owned(key_path)
    key = pin.read_release_file(key_path)
    policy = pin.release_policy
    sections = policy.release_sections((ROOT / pin.CHANGELOG).read_text())
    targets = policy.release_targets(sections, version)
    tag = 'v' + version
    archives = pin.release_archives(version, targets)
    release = json.loads(command(['gh', 'api', 'repos/' + repo + '/releases/tags/' + tag]))
    if (release['tag_name'] != tag or release['draft'] is not False
            or release['html_url'] != 'https://github.com/' + repo + '/releases/tag/' + tag):
        raise ValueError('release repository/tag/publication differs')
    assets = release['assets']
    names = [asset['name'] for asset in assets]
    expected = set(archives)
    # Published signed releases can have archive-only manifests. Provenance is optional,
    # but its asset and signed row must agree; a declared provenance is never ignored.
    if 'release-provenance.json' in names:
        expected.add('release-provenance.json')
    if (len(names) != len(set(names))
            or set(names) != expected | {'SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'}
            or any(type(asset['id']) is not int or asset['id'] <= 0 for asset in assets)
            or len({asset['id'] for asset in assets}) != len(assets)):
        raise ValueError('release asset inventory differs')
    with tempfile.TemporaryDirectory(prefix='af-pin-') as scratch:
        scratch = Path(scratch)
        for name in (*pin.CHECKSUM_FILES, *sorted(expected - set(archives))):
            asset = next(asset for asset in assets if asset['name'] == name)
            data = command(['gh', 'api', 'repos/' + repo + '/releases/assets/' + str(asset['id']),
                            '-H', 'Accept: application/octet-stream'], limit=pin.CHECKSUM_LIMIT)
            (scratch / name).write_bytes(data)
        evidence = tuple((scratch / name).read_bytes() for name in pin.CHECKSUM_FILES)
        sums = pin.signed_checksums(version, archives, evidence, key)
        if set(sums) != expected:
            raise ValueError('signed complete target inventory differs')
        if 'release-provenance.json' in expected:
            provenance_bytes = (scratch / 'release-provenance.json').read_bytes()
            if hashlib.sha256(provenance_bytes).hexdigest() != sums['release-provenance.json']:
                raise ValueError('signed provenance digest differs')
            provenance = json.loads(provenance_bytes)
            if (set(provenance) != {'schema', 'version', 'source', 'repository', 'run_id'}
                    or provenance['schema'] != 'af.release-provenance/1'
                    or provenance['version'] != version or provenance['repository'] != repo
                    or not re.fullmatch('[0-9a-f]{40}', provenance['source'])
                    or not re.fullmatch('[0-9]+', provenance['run_id'])):
                raise ValueError('signed release provenance identity differs')
    text = before.decode('utf-8')
    existing = tomli.loads(text)['af']
    digests = {target: sums[name] for name, target in archives.items()}
    historical = policy.PUBLISHED_DIGESTS.get(version)
    if historical is not None and digests != historical:
        raise ValueError('signed checksums differ from the historical release pin')
    directory = None if historical is not None else ROOT / pin.evidence_path(version)
    existing_evidence = False
    if directory is not None and (directory.exists() or directory.is_symlink()):
        owned(directory.parent, directory=True)
        owned(directory, directory=True)
        for name in pin.CHECKSUM_FILES:
            owned(directory / name)
        if pin.read_evidence(ROOT, version) != evidence:
            raise ValueError('retained checksum evidence differs from the published release')
        existing_evidence = True
    if directory is not None and (check or check_exact or existing['version'] == version) and not existing_evidence:
        raise ValueError('existing pin requires its original signed checksum evidence')
    signed_digests = {target: 'sha256:' + digest for target, digest in digests.items()}
    if check:
        if existing != {'version': version, 'digests': signed_digests}:
            raise ValueError('existing pin differs from signed release')
        if owned(lock).st_ino != metadata.st_ino or lock.read_bytes() != before:
            raise ValueError('lock changed during verification')
        return
    replacements = {('af',): '[af]\nversion = "' + version + '"\n\n',
                    ('af', 'digests'): '[af.digests]\n' + ''.join(
                        target + ' = "sha256:' + sums[name] + '"\n'
                        for name, target in sorted(archives.items())) + '\n'}
    spans = pin.table_spans(text)
    found = [name for name, _, _ in spans if name in replacements]
    if len(found) != 2 or set(found) != set(replacements):
        raise ValueError('missing or duplicate af tables')
    prepared = ''.join(replacements.get(name, text[start:end]) for name, start, end in spans)
    # The wrapper's post-write guard is additional evidence, never our write authority.
    pin.validate_pin_edit(text, prepared, version, signed_digests)
    after = prepared.encode('utf-8')
    if owned(lock).st_ino != metadata.st_ino or lock.read_bytes() != before:
        raise ValueError('lock changed during preparation')
    if after == before:
        return
    if check_exact:
        raise ValueError('existing pin differs from signed release')
    if git_dir.stat().st_dev != lock.parent.stat().st_dev:
        raise ValueError('pin staging and lock require the same filesystem')
    # An abrupt kill can strand private staging here. Each invocation atomically
    # claims a fresh directory and does not discover, reuse or delete stale names.
    with tempfile.TemporaryDirectory(prefix='af-pin-', dir=git_dir) as scratch:
        temporary = Path(scratch) / 'lock'
        with temporary.open('xb') as stream:
            os.fchmod(stream.fileno(), stat.S_IMODE(metadata.st_mode))
            stream.write(after)
            stream.flush()
            os.fsync(stream.fileno())
        require_idle_git(git_dir)
        if directory is not None and not existing_evidence:
            directory.parent.mkdir(mode=0o755, exist_ok=True)
            if owned(directory.parent, directory=True).st_dev != metadata.st_dev:
                raise ValueError('pin staging and evidence require the same filesystem')
            retain_evidence(directory, evidence, Path(scratch))
            sync_directory(lock.parent)
        if owned(lock).st_ino != metadata.st_ino or lock.read_bytes() != before:
            raise ValueError('lock changed before replacement')
        os.replace(temporary, lock)
        sync_directory(lock.parent)


def retain_evidence(directory, evidence, scratch):
    staged = scratch / 'evidence'
    staged.mkdir(mode=0o755)
    for name, body in zip(pin.CHECKSUM_FILES, evidence):
        fd = os.open(staged / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
        with os.fdopen(fd, 'wb') as stream:
            stream.write(body)
            stream.flush()
            os.fsync(stream.fileno())
    sync_directory(staged)
    if os.path.lexists(directory):
        raise ValueError('release evidence appeared during preparation')
    staged.rename(directory)
    sync_directory(directory.parent)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def main():
    if sys.argv[1:2] == ['--run-wrapper']:
        try:
            with checkout_lease() as (_, fd):
                os.set_inheritable(fd, True)
                os.environ[LEASE] = str(fd)
                os.execvp('bash', ['bash', '-c', 'source "$1" "${@:2}"', 'pin-release',
                                   str(ROOT / 'scripts/pin-release.sh'), *sys.argv[2:]])
        except (ValueError, OSError, subprocess.TimeoutExpired):
            print('pin-release: cannot acquire the private checkout lease; check ownership '
                  'and concurrent refreshes', file=sys.stderr)
            return 1
    if sys.argv[1:2] == ['--commit']:
        try:
            with checkout_lease(int(os.environ[LEASE])) as (git_dir, _):
                print(checkout_commit(git_dir, *sys.argv[2:4], sys.argv[4:]))
            return 0
        except (ValueError, OSError, KeyError, subprocess.SubprocessError):
            print('pin-release: could not build the pin-only commit', file=sys.stderr)
            return 1
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('version')
    parser.add_argument('--repo', required=True)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument('--check', action='store_true', help='verify existing pin values without writing')
    modes.add_argument('--check-exact', action='store_true', help='verify freshly generated pin bytes without writing')
    args = parser.parse_args()
    try:
        os.chdir(ROOT)
        prepare(args.version, args.repo, args.check, args.check_exact)
    except (ValueError, OSError, KeyError, TypeError, subprocess.TimeoutExpired):
        print('pin-release: signed release pin preparation refused; verify version, repository, '
              'complete assets, trusted signature and owned checkout paths; no pin adoption', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
