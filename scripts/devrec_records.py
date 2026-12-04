"""Project independent DevRec records into AF's existing policy readers."""
import copy
import fcntl
import functools
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
STATE = Path('.config/devrec/.devrec')
RECORDS = STATE / 'fragments'
BASELINE = STATE / 'baseline.json'
VENDOR = ROOT / 'scripts/vendor/devrec'


def build_inputs():
    descriptor = bounded_file(VENDOR / 'PIN.json')
    pin = json.loads(descriptor)
    files = {'PIN.json': descriptor}
    for name, expected in sorted(pin['git_blobs'].items()):
        if not relative(name):
            raise ValueError(f'invalid DevRec build input path: {name}')
        body = bounded_file(VENDOR / name)
        header = ('blob %d\0' % len(body)).encode('ascii')
        if hashlib.sha1(header + body).hexdigest() != expected:
            raise ValueError(f'vendored DevRec blob differs from its pin: {name}')
        files[name] = body
    # Give the pinned package its own workspace, independent of the caller's
    # (possibly unparseable) AF manifest and its release version and lock.
    files['Cargo.toml'] += b'\n[workspace]\nresolver = "3"\n'
    files['Cargo.lock'] = bounded_file(VENDOR / 'Cargo.lock')
    files['rust-toolchain.toml'] = bounded_file(ROOT / 'rust-toolchain.toml')
    return files


def cli_workspace(target):
    files = build_inputs()
    identity = hashlib.sha256(json.dumps({
        name: hashlib.sha256(body).hexdigest() for name, body in files.items()
    }, sort_keys=True).encode()).hexdigest()
    workspaces = target / 'workspaces'
    workspaces.mkdir(parents=True, exist_ok=True)
    workspace = workspaces / identity
    fd = os.open(workspaces, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        if not os.path.lexists(workspace):
            with tempfile.TemporaryDirectory(prefix='stage-', dir=workspaces) as temporary:
                stage = Path(temporary) / 'source'
                for name, body in files.items():
                    path = stage / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(body)
                stage.rename(workspace)
        if workspace.is_symlink() or not workspace.is_dir():
            raise ValueError('invalid DevRec build workspace')
        remaining = files.copy()
        for path in workspace.rglob('*'):
            if path.is_symlink():
                raise ValueError(f'invalid DevRec build workspace path: {path}')
            if not path.is_dir():
                name = path.relative_to(workspace).as_posix()
                if name not in remaining or bounded_file(path) != remaining.pop(name):
                    raise ValueError(f'invalid DevRec build workspace file: {path}')
        if remaining:
            raise ValueError('incomplete DevRec build workspace')
    finally:
        os.close(fd)
    return workspace


def target_base():
    return Path(os.environ.get('AF_DEVREC_TARGET_DIR') or os.environ.get('AF_GATE_TARGET_DIR')
                or os.environ.get('CARGO_TARGET_DIR') or os.environ.get('AF_CHECK_SCRATCH')
                or ROOT / 'target').resolve()


@functools.lru_cache(maxsize=1)
def executable():
    """Build the pinned host CLI from the same registry cache as the AF build."""
    target = target_base() / 'devrec'
    workspace = cli_workspace(target)
    cargo = os.environ.get('CARGO', 'cargo')
    version = subprocess.run([cargo, '-vV'], cwd=workspace, capture_output=True, text=True, timeout=30)
    hosts = [line.removeprefix('host: ') for line in version.stdout.splitlines()
             if line.startswith('host: ')]
    if version.returncode or len(hosts) != 1:
        raise ValueError('could not identify the DevRec Cargo host: ' + version.stderr.strip())
    build_target = target / 'build' / workspace.name
    command = [cargo, 'build', '--locked', '--bin', 'devrec', '--target', hosts[0],
               '--message-format=json', '--target-dir', str(build_target)]
    result = subprocess.run(command, cwd=workspace, capture_output=True, text=True, timeout=300)
    if result.returncode:
        raise ValueError('could not build the pinned DevRec CLI: '
                         + (result.stderr.strip() or result.stdout.strip()))
    for line in result.stdout.splitlines():
        message = json.loads(line)
        if (message.get('reason') == 'compiler-artifact'
                and message.get('manifest_path') == str(workspace / 'Cargo.toml')
                and message.get('target', {}).get('name') == 'devrec'
                and message.get('executable')):
            path = Path(message['executable'])
            if (path.is_absolute() and build_target in path.resolve().parents
                    and not path.is_symlink() and path.is_file()):
                return path
    raise ValueError('Cargo did not build the pinned DevRec host executable')


def run(root, *args):
    result = subprocess.run([str(executable()), '--root', str(root), *args],
                            capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise ValueError('DevRec refused records: ' + result.stderr.strip())
    return json.loads(result.stdout)


def capture(root):
    """Read the baseline and pending bytes under DevRec's shared repository lock."""
    source = root / RECORDS
    repository = source.parent.parent
    for directory in (root / '.config', repository, source.parent):
        if directory.is_symlink() or not directory.is_dir():
            raise ValueError(f'invalid DevRec source directory: {directory}')
    fd = os.open(repository, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise ValueError('DevRec repository writer holds the lock') from error
        return capture_locked(root, source)
    finally:
        os.close(fd)


def bounded_file(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as stream:
        if not stat.S_ISREG(os.fstat(stream.fileno()).st_mode):
            raise ValueError(f'invalid AF record file: {path}')
        body = stream.read(8 * 1024 * 1024 + 1)
    if len(body) > 8 * 1024 * 1024:
        raise ValueError('DevRec record byte limit')
    return body


def capture_locked(root, source):
    if os.path.lexists(source.parent / 'transaction.json'):
        raise ValueError('unfinished release; rerun DevRec release finalize for the journal release ID')
    if os.path.lexists(source.parent / 'config.json'):
        raise ValueError('AF record source contains unsupported DevRec state: config.json')
    baseline = bounded_file(root / BASELINE) if os.path.lexists(root / BASELINE) else None
    if not os.path.lexists(source) and baseline is not None:
        return baseline, ()
    if source.is_symlink() or not source.is_dir():
        raise ValueError(f'invalid DevRec source directory: {source}')
    captured = []
    total = 0
    for path in source.iterdir():
        if len(captured) == 10000 or not path.name.endswith('.json') or path.is_symlink() or not path.is_file():
            raise ValueError(f'invalid AF record file: {path}')
        body = bounded_file(path)
        total += len(body)
        if total > 32 * 1024 * 1024:
            raise ValueError('DevRec record byte limit')
        captured.append((path.name, body))
    return baseline, tuple(sorted(captured))


def project(root, groups=None, *, captured=None):
    """Project the records DevRec admitted from an exact, read-only capture."""
    active = copy.deepcopy(checked_projection(*(capture(root) if captured is None else captured)))
    if groups is None:
        return active
    return {group: active.get(group, {}) for group in groups}


@functools.lru_cache(maxsize=2)
def checked_projection(baseline, captured):
    with tempfile.TemporaryDirectory(prefix='af-devrec-') as temporary:
        stage = Path(temporary).resolve()
        destination = stage / RECORDS
        destination.mkdir(parents=True)
        if baseline is not None:
            (stage / BASELINE).write_bytes(baseline)
        for name, body in captured:
            (destination / name).write_bytes(body)
        receipt = run(stage / '.config/devrec', 'check')
    # Both consumers use DevRec's current view. The CLI validates record identities,
    # limits, revision graph and complete composition before we interpret AF metadata.
    records = source_records(baseline, captured)
    if receipt != {'schema': 'devrec/check@1', 'records': len(records)}:
        raise ValueError('unexpected DevRec check receipt')
    return active_records(records)


def source_records(baseline, fragments):
    records = json.loads(baseline).get('records', {}) if baseline is not None else {}
    records.update((name.removesuffix('.json'), json.loads(body)) for name, body in fragments)
    return records


def active_records(records):
    """Resolve AF logical keys in records already admitted by DevRec."""
    replaced = set()
    for id_, record in records.items():
        key = record.get('metadata', {})
        if set(key) != {'family', 'key'} or not all(key.values()):
            raise ValueError(f'{id_}: missing AF record family or key')
        predecessors = record.get('supersedes', []) + ([record['revises']] if record.get('revises') else [])
        for prior in predecessors:
            if records[prior].get('metadata') != key:
                raise ValueError(f'{id_}: revision changes the AF record family or key')
        replaced.update(predecessors)
    active = {}
    for id_, record in records.items():
        if id_ in replaced or record.get('retired', False):
            continue
        family = record['metadata']['family']
        key = record['metadata']['key']
        bucket = active.setdefault(family, {})
        if key in bucket:
            raise ValueError(f'{family}/{key}: competing AF records require an explicit successor')
        bucket[key] = record
    return active


def values(root, family):
    return bodies(project(root, [family]), family)


def bodies(projected, family):
    return {key: json.loads(record['body']) for key, record in projected.get(family, {}).items()}


def json_bytes(value):
    return (json.dumps(value, indent=2, sort_keys=True, ensure_ascii=False) + '\n').encode('utf-8')


def relative(path):
    return (bool(path) and not any(char in path for char in ('\\', '\0', '\n', '\r'))
            and not any(part in ('', '.', '..') for part in path.split('/')))


if __name__ == '__main__':
    if len(sys.argv) != 1:
        sys.exit('usage: python3 -I scripts/devrec_records.py')
    try:
        print(executable())
    except (OSError, ValueError, subprocess.SubprocessError) as error:
        sys.exit(f'DevRec bootstrap: {error}')
