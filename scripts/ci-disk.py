#!/usr/bin/env python3
"""Reclaim unused SDKs on ephemeral GitHub-hosted Ubuntu runners and enforce storage guards.

Checks free bytes (>= 40 GiB, plus 4 GiB archive-extraction reserve in archive mode),
free inodes (>= 500,000 via os.statvfs().f_favail), and /tmp tmpfs headroom (>= 4 GiB).
Worker slot scratch cleanup tests non-blocking `fcntl.flock(LOCK_EX | LOCK_NB)` on the
exact unified `<slot_dir>/.af-slot.lock` held by `scripts/worker-admission.py`, skipping
any live locked slot.

No caller-supplied SDK deletion paths or local-gate hook. Keep Docker, Rust, Python, git,
the checkout, runner temporary files and tool caches. This is CI provisioning, not
a change to AF's production 10-GiB free-disk admission floor.
"""
import argparse
import errno
import fcntl
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import time


GIB = 1024 ** 3
# Reserve 30 GiB for the Rust build and test scratch, above the production floor.
REQUIRED_FREE = 40 * GIB
# Explicit archive-extraction reserve when nextest archive mode is active.
ARCHIVE_RESERVE = 4 * GIB
REQUIRED_FREE_INODES = 500_000
REQUIRED_TMPFS_FREE = 4 * GIB
SLOTS_DIR_NAME = 'af-worker-slots'
SLOT_LOCK_NAME = '.af-slot.lock'

# Fixed preinstalled payloads; never derive a removal path from environment variables.
UNUSED_SDKS = (
    Path('/usr/local/lib/android'),
    Path('/usr/share/dotnet'),
    Path('/usr/local/.ghcup'),
    Path('/opt/ghc'),
    Path('/usr/share/swift'),
    Path('/usr/lib/jvm'),
    Path('/opt/az'),
    Path('/opt/microsoft/powershell'),
)


def hosted_linux(env):
    return (platform.system() == 'Linux'
            and env.get('GITHUB_ACTIONS') == 'true'
            and env.get('RUNNER_OS') == 'Linux'
            and env.get('RUNNER_ENVIRONMENT') == 'github-hosted'
            and env.get('ImageOS') in ('ubuntu22', 'ubuntu24', 'ubuntu26'))


def env_archive_mode(env):
    return env is not None and env.get('AF_ARCHIVE_MODE') == '1'


def required_free_bytes(env=None, *, archive_mode=False):
    if archive_mode or env_archive_mode(env):
        return REQUIRED_FREE + ARCHIVE_RESERVE
    return REQUIRED_FREE


def free_inodes(path):
    return int(os.statvfs(path).f_favail)


def tmpfs_free_bytes(tmp_path=None):
    target = Path(tmp_path) if tmp_path is not None else Path(os.path.realpath('/tmp'))
    return shutil.disk_usage(target).free


def overlaps(left, right):
    return left == right or left in right.parents or right in left.parents


def protected_paths(env):
    protected = [Path.cwd().resolve(), Path(__file__).resolve().parent.parent]
    for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP', 'HOME', 'RUNNER_TOOL_CACHE'):
        value = env.get(name, '')
        path = Path(value)
        if not value or not path.is_absolute() or not path.is_dir():
            raise ValueError(f'{name} must name an existing absolute directory')
        protected.append(path.resolve())
    for name in ('CARGO_HOME', 'RUSTUP_HOME', 'XDG_CACHE_HOME', 'TMPDIR'):
        if env.get(name):
            path = Path(env[name])
            if not path.is_absolute():
                raise ValueError(f'{name} must be absolute')
            protected.append(path.resolve())
    return protected


def cleanup_paths(protected):
    # Validate the entire list before the first privileged command. Refuse even a
    # dangling symlink, including in ancestors, rather than following it into data.
    present = []
    for path in UNUSED_SDKS:
        if any(parent.is_symlink() for parent in (path, *path.parents)):
            raise ValueError(f'refusing symlink in SDK path: {path}')
        if any(overlaps(path.resolve(), root) for root in protected):
            raise ValueError(f'SDK path overlaps protected state: {path}')
        if path.exists():
            if not path.is_dir() or path.is_mount():
                raise ValueError(f'SDK path is not an ordinary directory: {path}')
            present.append(path)
    return present


def reclaim_unlocked_worker_slots(slots_root=None, *, uninitialized_grace_seconds=5.0):
    """Test non-blocking fcntl.flock on `<slot_dir>/.af-slot.lock` before deleting scratch.

    Never deletes a live-locked slot. Reclaims crashed/exited slots atomically while
    still holding the flock descriptor so concurrent admissions cannot race removal.
    """
    report = {'reclaimed': [], 'skipped_live': [], 'skipped_recent': [], 'errors': []}
    root = Path(slots_root) if slots_root is not None else Path(os.path.realpath('/tmp')) / SLOTS_DIR_NAME
    if not root.exists():
        return report
    try:
        root_info = os.lstat(root)
    except OSError as error:
        report['errors'].append(f'{root}: {error}')
        return report
    if not stat.S_ISDIR(root_info.st_mode):
        raise ValueError(f'refusing non-directory or symlink slots root: {root}')

    now = time.time()
    for entry in sorted(root.iterdir()):
        name = entry.name
        try:
            info = os.lstat(entry)
        except FileNotFoundError:
            continue
        except OSError as error:
            report['errors'].append(f'{entry}: {error}')
            continue
        if not stat.S_ISDIR(info.st_mode):
            continue
        if name.startswith('.reclaim-'):
            if now - info.st_mtime < uninitialized_grace_seconds:
                continue
            try:
                shutil.rmtree(entry)
                report['reclaimed'].append(str(entry))
            except FileNotFoundError:
                continue
            except OSError as error:
                report['errors'].append(f'{entry}: {error}')
            continue
        if not name.startswith('slot-'):
            continue
        if os.geteuid() != 0 and info.st_uid != os.geteuid():
            continue

        lock_path = entry / SLOT_LOCK_NAME
        if not os.path.lexists(lock_path):
            if now - info.st_mtime < uninitialized_grace_seconds:
                report['skipped_recent'].append(str(entry))
                continue
            try:
                reclaim_dir = root / f'.reclaim-{name}-{os.getpid()}-{time.time_ns()}'
                os.rename(entry, reclaim_dir)
                shutil.rmtree(reclaim_dir)
                report['reclaimed'].append(str(entry))
            except OSError as error:
                report['errors'].append(f'{entry}: {error}')
            continue

        fd = None
        try:
            flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | getattr(os, 'O_CLOEXEC', 0)
            fd = os.open(lock_path, flags)
            held = os.fstat(fd)
            if not stat.S_ISREG(held.st_mode):
                report['errors'].append(f'refusing non-regular lock file: {lock_path}')
                continue
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as error:
                if error.errno in (errno.EWOULDBLOCK, errno.EAGAIN):
                    report['skipped_live'].append(str(entry))
                    continue
                report['errors'].append(f'{lock_path}: {error}')
                continue
            try:
                named = os.lstat(lock_path)
            except FileNotFoundError:
                continue
            if (named.st_dev, named.st_ino) != (held.st_dev, held.st_ino):
                continue
            reclaim_dir = root / f'.reclaim-{name}-{os.getpid()}-{time.time_ns()}'
            os.rename(entry, reclaim_dir)
            shutil.rmtree(reclaim_dir)
            report['reclaimed'].append(str(entry))
        except FileNotFoundError:
            continue
        except OSError as error:
            report['errors'].append(f'{entry}: {error}')
        finally:
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
    return report


def diagnostics(label, roots):
    print(f'CI disk {label}', flush=True)
    subprocess.run(['df', '-h', '--', *map(str, roots)], check=True)
    return {root: shutil.disk_usage(root).free for root in roots}


def _headroom_satisfied(free_by_root, roots, required_bytes):
    return (all(free >= required_bytes for free in free_by_root.values())
            and all(free_inodes(root) >= REQUIRED_FREE_INODES for root in roots))


def check_storage_headroom(free_by_root, roots, *, required_bytes, tmp_path=None):
    if any(free < required_bytes for free in free_by_root.values()):
        if required_bytes > REQUIRED_FREE:
            raise ValueError(
                f'insufficient_disk: CI needs at least {required_bytes / GIB:.0f} GiB free before build '
                f'(40 GiB base headroom plus {ARCHIVE_RESERVE / GIB:.0f} GiB archive reserve)'
            )
        raise ValueError('CI needs at least 40 GiB free before build: '
                         '30 GiB build/test headroom plus the unchanged 10 GiB production floor')
    for root in roots:
        avail_inodes = free_inodes(root)
        if avail_inodes < REQUIRED_FREE_INODES:
            raise ValueError(
                f'insufficient_inodes: {root} has {avail_inodes} free inodes; '
                f'CI needs at least {REQUIRED_FREE_INODES} free inodes'
            )
    tmp_free = tmpfs_free_bytes(tmp_path)
    if tmp_free < REQUIRED_TMPFS_FREE:
        raise ValueError(
            f'insufficient_tmpfs: /tmp has {tmp_free / GIB:.2f} GiB free; '
            f'CI needs at least {REQUIRED_TMPFS_FREE / GIB:.0f} GiB free'
        )


def prepare(env, *, archive_mode=False, check_only=False, slots_root=None, tmp_path=None):
    required_bytes = required_free_bytes(env, archive_mode=archive_mode)
    if check_only:
        candidate_roots = [Path('/'), Path.cwd()]
        for name in ('GITHUB_WORKSPACE', 'RUNNER_TEMP'):
            val = env.get(name, '')
            if val and Path(val).is_dir():
                candidate_roots.append(Path(val))
        roots = list(dict.fromkeys(candidate_roots))
        free_by_root = {root: shutil.disk_usage(root).free for root in roots}
        check_storage_headroom(free_by_root, roots, required_bytes=required_bytes, tmp_path=tmp_path)
        return

    if not hosted_linux(env):
        print('CI disk preparation skipped: requires an ephemeral GitHub-hosted Ubuntu Linux runner')
        return
    protected = protected_paths(env)
    paths = cleanup_paths(protected)
    # Reclaim only unlocked/crashed worker slots before checking headroom; live-locked slots stay untouched.
    reclaim_report = reclaim_unlocked_worker_slots(slots_root=slots_root)
    if reclaim_report['reclaimed'] or reclaim_report['skipped_live']:
        print(
            f"Worker slot scratch sweep: reclaimed={len(reclaim_report['reclaimed'])} "
            f"skipped_live={len(reclaim_report['skipped_live'])}",
            flush=True,
        )
    roots = list(dict.fromkeys((Path('/'), Path(env['GITHUB_WORKSPACE']), Path(env['RUNNER_TEMP']))))
    before = diagnostics('before SDK cleanup', roots)
    try:
        if _headroom_satisfied(before, roots, required_bytes):
            print(
                f'CI disk headroom already satisfied (>= {required_bytes / GIB:.0f} GiB free, '
                f'>= {REQUIRED_FREE_INODES} inodes); skipping SDK cleanup',
                flush=True,
            )
        else:
            for path in paths:
                print(f'Removing unused preinstalled SDK: {path}', flush=True)
                subprocess.run(['sudo', '-n', 'rm', '-rf', '--one-file-system', '--', str(path)],
                               check=True)
                current = {root: shutil.disk_usage(root).free for root in roots}
                if _headroom_satisfied(current, roots, required_bytes):
                    print(
                        f'CI disk headroom satisfied (>= {required_bytes / GIB:.0f} GiB free, '
                        f'>= {REQUIRED_FREE_INODES} inodes); stopping SDK cleanup',
                        flush=True,
                    )
                    break
    finally:
        after = diagnostics('after SDK cleanup', roots)
        for root in roots:
            print(f'{root}: free={after[root] / GIB:.1f} GiB; '
                  f'reclaimed={(after[root] - before[root]) / GIB:.1f} GiB; '
                  f'free_inodes={free_inodes(root)}', flush=True)
    check_storage_headroom(after, roots, required_bytes=required_bytes, tmp_path=tmp_path)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--archive-mode', action='store_true', default=False,
                        help='require +4 GiB archive extraction reserve (44 GiB total)')
    parser.add_argument('--check-only', action='store_true', default=False,
                        help='verify bytes, inodes, /tmp tmpfs and archive reserve without SDK cleanup')
    parser.add_argument('--reclaim-slots', nargs='?', const='', default=None,
                        help='reclaim unlocked worker slots in DIR (default: /tmp/af-worker-slots)')
    parser.add_argument('--tmp-path', type=Path, default=None,
                        help='override /tmp path for tmpfs check')
    args = parser.parse_args(argv)
    try:
        if args.reclaim_slots is not None:
            slots_root = Path(args.reclaim_slots) if args.reclaim_slots else None
            report = reclaim_unlocked_worker_slots(slots_root=slots_root)
            print(json.dumps(report, sort_keys=True))
            return 1 if report['errors'] else 0
        prepare(os.environ, archive_mode=args.archive_mode, check_only=args.check_only,
                tmp_path=args.tmp_path)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f'CI disk preparation failed: {error}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
