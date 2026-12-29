#!/usr/bin/env python3
"""Long-lived portable worker admission supervisor and unified slot lease manager (B6/B8).

Runs as a long-lived supervisor wrapping a build/test/gate command:
  worker-admission.py supervise [options] -- COMMAND [ARGS...]

Before launching the child, it:
- Enforces `umask go-w` (preserving stricter masks such as `0077`).
- Validates `TMPDIR` is outside any Git ancestor worktree.
- Verifies usable RAM (>= 4.5 GiB; never forces max(1, ...) below the 60% RAM ceiling),
  disk headroom (>= 40 GiB, plus 4 GiB archive reserve when archive mode is active),
  free inodes (>= 500,000 via os.statvfs().f_favail), /tmp tmpfs headroom (>= 4 GiB),
  and host capability probes (git, minisign, cargo-nextest, loopback bind, ps, bwrap).
- Computes explicit `CARGO_BUILD_JOBS = min(vcpus, max(1, floor(ram_gib / 2.0)))` and
  `max_link_slots = floor(0.60 * ram_gib / 2.5)` (guaranteed >= 1 for admitted hosts).
- Acquires a single unified non-blocking `fcntl.flock(LOCK_EX | LOCK_NB)` on
  `<slots_root>/slot-<N>/.af-slot.lock` (inside `AF_SLOT_SCRATCH`), writes structured
  lease metadata, runs a 30s heartbeat thread (`lease_ttl = 120s`), and holds the lock
  descriptor for the entire child lifetime.
- On Linux, enables `PR_SET_CHILD_SUBREAPER`, binds `PR_SET_PDEATHSIG(SIGTERM)` on the
  direct child (wrapping through `gate-owner.py` when present), and reaps descendants on
  normal exit, signal cancellation, or supervisor death.
"""
import argparse
import ctypes
from datetime import datetime, timezone
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import platform
import shutil
import signal
import socket
import stat
import subprocess
import sys
import threading
import time

sys.dont_write_bytecode = True

GIB = 1024 ** 3
MIN_RAM_GIB = 4.5
LINK_RAM_FRACTION = 0.60
LINK_PER_SLOT_GIB = 2.5
CARGO_JOB_RAM_GIB = 2.0
REQUIRED_DISK_FREE_BYTES = 40 * GIB
ARCHIVE_RESERVE_BYTES = 4 * GIB
REQUIRED_FREE_INODES = 500_000
REQUIRED_TMPFS_FREE_BYTES = 4 * GIB
DEFAULT_HEARTBEAT_SECONDS = 30.0
DEFAULT_LEASE_TTL_SECONDS = 120.0

SLOTS_DIR_NAME = 'af-worker-slots'
SLOT_LOCK_NAME = '.af-slot.lock'
LINKER_SLOTS_NAME = 'linker-slots'
LEASE_SCHEMA = 'af.worker-slot-lease/1'
ADMISSION_SCHEMA = 'af.worker-admission/1'

POLL_SECONDS = 0.01
DRAIN_SECONDS = 10.0
TERM_SECONDS = 2.0
KILL_SECONDS = 2.0

DEFAULT_REQUIRED_CAPABILITIES = ('git', 'loopback', 'ps')
ALL_CAPABILITIES = ('git', 'minisign', 'cargo-nextest', 'loopback', 'ps', 'bwrap')


class AdmissionError(Exception):
    """Structured worker admission refusal with machine-readable reason code."""

    def __init__(self, reason: str, detail: str):
        super().__init__(f'{reason}: {detail}')
        self.reason = reason
        self.detail = detail


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ')


def _read_text_if_exists(path: Path) -> str | None:
    try:
        return path.read_text(encoding='utf-8').strip()
    except OSError:
        return None


def detect_host_ram_bytes() -> int:
    if sys.platform == 'linux':
        meminfo = _read_text_if_exists(Path('/proc/meminfo'))
        if meminfo:
            for line in meminfo.splitlines():
                if line.startswith('MemTotal:'):
                    parts = line.split()
                    if len(parts) >= 2:
                        return int(parts[1]) * 1024
    if sys.platform == 'darwin':
        try:
            out = subprocess.check_output(['sysctl', '-n', 'hw.memsize'], text=True, timeout=5)
            return int(out.strip())
        except (OSError, ValueError, subprocess.SubprocessError):
            pass
    try:
        pages = os.sysconf('SC_PHYS_PAGES')
        page_size = os.sysconf('SC_PAGE_SIZE')
        if pages > 0 and page_size > 0:
            return int(pages) * int(page_size)
    except (OSError, ValueError, AttributeError):
        pass
    raise AdmissionError('ram_detection_failed', 'unable to determine host physical memory')


def _cgroup_v2_dirs() -> list[Path]:
    """Return process cgroup v2 directory and its ancestors up to /sys/fs/cgroup."""
    root = Path('/sys/fs/cgroup')
    dirs: list[Path] = []
    proc_cg = _read_text_if_exists(Path('/proc/self/cgroup'))
    if proc_cg:
        for line in proc_cg.splitlines():
            parts = line.split(':', 2)
            if len(parts) == 3 and parts[0] == '0' and parts[1] == '':
                rel = parts[2].lstrip('/')
                cur = root / rel if rel else root
                while True:
                    if cur not in dirs:
                        dirs.append(cur)
                    if cur == root or cur.parent == cur:
                        break
                    cur = cur.parent
    if root not in dirs:
        dirs.append(root)
    return dirs


def detect_cgroup_ram_bytes(host_ram_bytes: int | None = None) -> int | None:
    if sys.platform != 'linux':
        return None
    candidates = []
    # cgroup v2: inspect process cgroup path and every ancestor up to /sys/fs/cgroup.
    for cg_dir in _cgroup_v2_dirs():
        raw_v2 = _read_text_if_exists(cg_dir / 'memory.max')
        if raw_v2 and raw_v2 != 'max':
            try:
                value = int(raw_v2)
                if 0 < value < (1 << 60):
                    candidates.append(value)
            except ValueError:
                pass
    # cgroup v1
    raw_v1 = _read_text_if_exists(Path('/sys/fs/cgroup/memory/memory.limit_in_bytes'))
    if raw_v1:
        try:
            value = int(raw_v1)
            if 0 < value < (1 << 60):
                candidates.append(value)
        except ValueError:
            pass
    if not candidates:
        return None
    limit = min(candidates)
    if host_ram_bytes is not None and limit > host_ram_bytes:
        return host_ram_bytes
    return limit


def detect_usable_ram_gib() -> float:
    host = detect_host_ram_bytes()
    cgroup = detect_cgroup_ram_bytes(host)
    usable = min(host, cgroup) if cgroup is not None else host
    return usable / GIB


def detect_vcpus() -> int:
    host_cpus = os.cpu_count() or 1
    if sys.platform == 'linux':
        try:
            affinity = len(os.sched_getaffinity(0))
            if affinity > 0:
                host_cpus = min(host_cpus, affinity)
        except (OSError, AttributeError):
            pass
        cgroup_limits: list[int] = []
        # cgroup v2 cpu.max: "<quota> <period>" along the process cgroup hierarchy.
        for cg_dir in _cgroup_v2_dirs():
            raw_v2 = _read_text_if_exists(cg_dir / 'cpu.max')
            if raw_v2:
                parts = raw_v2.split()
                if len(parts) == 2 and parts[0] != 'max':
                    try:
                        quota, period = int(parts[0]), int(parts[1])
                        if quota > 0 and period > 0:
                            cgroup_limits.append(max(1, math.floor(quota / period)))
                    except ValueError:
                        pass
        if not cgroup_limits:
            raw_q = _read_text_if_exists(Path('/sys/fs/cgroup/cpu/cpu.cfs_quota_us'))
            raw_p = _read_text_if_exists(Path('/sys/fs/cgroup/cpu/cpu.cfs_period_us'))
            if raw_q and raw_p:
                try:
                    quota, period = int(raw_q), int(raw_p)
                    if quota > 0 and period > 0:
                        cgroup_limits.append(max(1, math.floor(quota / period)))
                except ValueError:
                    pass
        if cgroup_limits:
            return max(1, min(host_cpus, min(cgroup_limits)))
    return max(1, host_cpus)


def compute_max_link_slots(usable_ram_gib: float, *, min_ram_gib: float = MIN_RAM_GIB) -> int:
    """Compute bounded linker slots: floor(0.60 * usable_ram_gib / 2.5).

    Never forces max(1, ...) on a host below min_ram_gib (4.5 GiB), which would violate
    the 60% RAM ceiling (0.60 * 4.5 = 2.7 GiB > 2.5 GiB per link).
    """
    if usable_ram_gib < min_ram_gib:
        raise AdmissionError(
            'insufficient_ram',
            f'usable RAM {usable_ram_gib:.2f} GiB is below the {min_ram_gib:.1f} GiB admission floor',
        )
    slots = math.floor(LINK_RAM_FRACTION * usable_ram_gib / LINK_PER_SLOT_GIB)
    if slots < 1:
        raise AdmissionError(
            'insufficient_ram',
            f'usable RAM {usable_ram_gib:.2f} GiB yields 0 linker slots under the 60% ceiling',
        )
    return slots


def compute_cargo_build_jobs(vcpus: int, usable_ram_gib: float) -> int:
    """CARGO_BUILD_JOBS = min(cgroup_vcpu, max(1, floor(cgroup_ram_gib / 2.0)))."""
    return min(max(1, int(vcpus)), max(1, math.floor(usable_ram_gib / CARGO_JOB_RAM_GIB)))


def compute_max_worker_slots(usable_ram_gib: float, *, min_ram_gib: float = MIN_RAM_GIB) -> int:
    if usable_ram_gib < min_ram_gib:
        raise AdmissionError(
            'insufficient_ram',
            f'usable RAM {usable_ram_gib:.2f} GiB is below the {min_ram_gib:.1f} GiB admission floor',
        )
    divisor = min_ram_gib if min_ram_gib > 0 else MIN_RAM_GIB
    return max(1, math.floor(usable_ram_gib / divisor))


def enforce_safe_umask() -> int:
    """Enforce `umask go-w` (mask |= 0o022), preserving stricter masks like 0o077."""
    current = os.umask(0o022)
    desired = current | 0o022
    os.umask(desired)
    return desired


def _deepest_existing_path(path: Path) -> Path:
    candidate = path
    while not candidate.exists():
        parent = candidate.parent
        if parent == candidate:
            break
        candidate = parent
    return candidate.resolve()


def validate_tmpdir_outside_git(tmpdir: Path) -> None:
    """Refuse TMPDIR located inside any Git ancestor worktree (#1083, #1023)."""
    if not str(tmpdir):
        return
    resolved = _deepest_existing_path(tmpdir)
    for ancestor in (resolved, *resolved.parents):
        git_marker = ancestor / '.git'
        if git_marker.exists() or git_marker.is_symlink():
            raise AdmissionError(
                'tmpdir_inside_git_worktree',
                f'TMPDIR {tmpdir} resolves inside Git worktree {ancestor}',
            )


def statvfs_metrics(path: Path) -> dict:
    resolved = _deepest_existing_path(path)
    st = os.statvfs(resolved)
    return {
        'path': str(resolved),
        'free_bytes': int(st.f_bavail * st.f_frsize),
        'free_inodes': int(st.f_favail),
        'total_inodes': int(st.f_files),
    }


def check_disk_inodes_and_tmpfs(
    disk_paths: list[Path],
    tmp_path: Path | None = None,
    *,
    archive_mode: bool = False,
    min_disk_bytes: int = REQUIRED_DISK_FREE_BYTES,
    archive_reserve_bytes: int = ARCHIVE_RESERVE_BYTES,
    min_inodes: int = REQUIRED_FREE_INODES,
    min_tmpfs_bytes: int = REQUIRED_TMPFS_FREE_BYTES,
) -> dict:
    required_disk = min_disk_bytes + (archive_reserve_bytes if archive_mode else 0)
    checked_roots = []
    seen = set()
    for path in disk_paths:
        resolved = _deepest_existing_path(path)
        if resolved in seen:
            continue
        seen.add(resolved)
        metrics = statvfs_metrics(resolved)
        checked_roots.append(metrics)
        if metrics['free_bytes'] < required_disk:
            raise AdmissionError(
                'insufficient_disk',
                f"{resolved}: free {metrics['free_bytes'] / GIB:.2f} GiB < required "
                f"{required_disk / GIB:.1f} GiB"
                + (' (includes 4.0 GiB archive reserve)' if archive_mode else ''),
            )
        if metrics['free_inodes'] < min_inodes:
            raise AdmissionError(
                'insufficient_inodes',
                f"{resolved}: free inodes {metrics['free_inodes']} < required {min_inodes}",
            )

    resolved_tmp = _deepest_existing_path(tmp_path or Path(os.path.realpath('/tmp')))
    tmp_metrics = statvfs_metrics(resolved_tmp)
    if tmp_metrics['free_bytes'] < min_tmpfs_bytes:
        raise AdmissionError(
            'insufficient_tmpfs',
            f"{resolved_tmp}: free {tmp_metrics['free_bytes'] / GIB:.2f} GiB < required "
            f"{min_tmpfs_bytes / GIB:.1f} GiB",
        )
    return {
        'required_disk_bytes': required_disk,
        'archive_mode': archive_mode,
        'required_inodes': min_inodes,
        'required_tmpfs_bytes': min_tmpfs_bytes,
        'roots': checked_roots,
        'tmp': tmp_metrics,
    }


def _probe_loopback() -> bool:
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(('127.0.0.1', 0))
        return True
    except OSError:
        return False
    finally:
        sock.close()


def _probe_ps_visibility() -> bool:
    pid = str(os.getpid())
    try:
        res = subprocess.run(
            ['ps', '-p', pid, '-o', 'pid='],
            capture_output=True, text=True, timeout=5, check=False,
        )
        return res.returncode == 0 and pid in res.stdout.split()
    except (OSError, subprocess.SubprocessError):
        return False


def _probe_bwrap() -> bool | None:
    if sys.platform != 'linux':
        return None
    bwrap = shutil.which('bwrap')
    if not bwrap:
        return False
    try:
        res = subprocess.run(
            [bwrap, '--ro-bind', '/', '/', '--unshare-user', '--', 'true'],
            capture_output=True, text=True, timeout=5, check=False,
        )
        return res.returncode == 0
    except (OSError, subprocess.SubprocessError):
        return False


def probe_capabilities(required: tuple[str, ...] = DEFAULT_REQUIRED_CAPABILITIES) -> dict:
    results = {
        'git': shutil.which('git') is not None,
        'minisign': shutil.which('minisign') is not None,
        'cargo-nextest': shutil.which('cargo-nextest') is not None,
        'loopback': _probe_loopback(),
        'ps': _probe_ps_visibility(),
        'bwrap': _probe_bwrap(),
    }
    missing = []
    for cap in required:
        if cap not in results:
            raise AdmissionError('unknown_capability', f'unknown capability probe: {cap}')
        if cap == 'bwrap' and sys.platform != 'linux':
            continue
        if results[cap] is not True:
            missing.append(cap)
    if missing:
        raise AdmissionError(
            'missing_capability',
            f"required worker capabilities unavailable: {', '.join(missing)}",
        )
    return results


def _linux_unmapped_root_overflow_uid() -> int | None:
    """Return kernel overflowuid when inside a Linux user namespace without a UID-0 mapping."""
    if sys.platform != 'linux':
        return None
    try:
        uid_map = Path('/proc/self/uid_map').read_text(encoding='utf-8')
    except OSError:
        return None
    for line in uid_map.splitlines():
        parts = line.split()
        if len(parts) != 3:
            continue
        try:
            inside, _outside, length = int(parts[0]), int(parts[1]), int(parts[2])
        except ValueError:
            continue
        if inside <= 0 < inside + length:
            return None
    try:
        return int(Path('/proc/sys/kernel/overflowuid').read_text(encoding='utf-8').strip())
    except (OSError, ValueError):
        return 65534


def _verify_directory_safety(directory: Path, *, require_root: bool) -> None:
    try:
        info = os.lstat(directory)
    except OSError as error:
        raise AdmissionError(
            'coordination_unavailable',
            f'cannot inspect lock directory {directory}: {error}',
        ) from error
    if not stat.S_ISDIR(info.st_mode):
        raise AdmissionError('coordination_unavailable', f'{directory} is not a real directory')
    mode = stat.S_IMODE(info.st_mode)
    if require_root and info.st_uid != 0:
        overflow_uid = _linux_unmapped_root_overflow_uid()
        if overflow_uid is None or info.st_uid != overflow_uid:
            raise AdmissionError(
                'coordination_unavailable',
                f'system temp directory {directory} is owned by uid {info.st_uid}, expected root',
            )
    if (mode & stat.S_IWOTH) and not (mode & stat.S_ISVTX):
        raise AdmissionError(
            'coordination_unavailable',
            f'lock directory {directory} is world-writable without the sticky bit',
        )


def verified_slots_root(slots_dir: Path | None = None) -> Path:
    """Resolve and verify the worker slots root directory (portable Linux/macOS)."""
    if slots_dir is None:
        tmp_real = Path(os.path.realpath('/tmp'))
        _verify_directory_safety(tmp_real, require_root=True)
        root = tmp_real / SLOTS_DIR_NAME
    else:
        raw = Path(slots_dir)
        if raw.is_symlink():
            raise AdmissionError('coordination_unavailable', f'slots dir cannot be a symlink: {raw}')
        parent = Path(os.path.realpath(raw.parent))
        _verify_directory_safety(parent, require_root=False)
        root = parent / raw.name
    try:
        os.mkdir(root, 0o700)
    except FileExistsError:
        pass
    except OSError as error:
        raise AdmissionError(
            'coordination_unavailable',
            f'cannot create slots root {root}: {error}',
        ) from error
    _verify_directory_safety(root, require_root=False)
    info = os.lstat(root)
    allowed_uids = {0, os.geteuid()}
    overflow_uid = _linux_unmapped_root_overflow_uid()
    if overflow_uid is not None and (stat.S_IMODE(info.st_mode) & stat.S_ISVTX):
        allowed_uids.add(overflow_uid)
    if info.st_uid not in allowed_uids:
        raise AdmissionError(
            'coordination_unavailable',
            f'slots root {root} is owned by unexpected uid {info.st_uid}',
        )
    return root


def _ensure_private_subdir(parent: Path, name: str) -> Path:
    sub = parent / name
    try:
        os.mkdir(sub, 0o700)
    except FileExistsError:
        pass
    except OSError as error:
        raise AdmissionError('coordination_unavailable', f'cannot create {sub}: {error}') from error
    info = os.lstat(sub)
    if not stat.S_ISDIR(info.st_mode):
        raise AdmissionError('coordination_unavailable', f'{sub} is not a real directory')
    if info.st_uid != os.geteuid():
        raise PermissionError(f'{sub} is owned by another user (uid {info.st_uid})')
    mode = stat.S_IMODE(info.st_mode)
    if mode & 0o022:
        os.chmod(sub, mode & ~0o022)
    return sub


class SlotLease:
    """Long-lived exclusive flock lease on `<slots_root>/slot-<N>/.af-slot.lock`."""

    def __init__(
        self,
        slot_id: int,
        slot_dir: Path,
        lock_path: Path,
        fd: int,
        metadata: dict,
    ):
        self.slot_id = slot_id
        self.slot_dir = slot_dir
        self.lock_path = lock_path
        self.fd: int | None = fd
        self.metadata = dict(metadata)
        self._io_lock = threading.Lock()
        self._stop_event = threading.Event()
        self._heartbeat_thread: threading.Thread | None = None

    @classmethod
    def acquire(
        cls,
        slots_root: Path,
        max_slots: int,
        *,
        job_id: str,
        ram_reserved_gib: float,
        usable_ram_gib: float,
        vcpus: int,
        cargo_build_jobs: int,
        max_link_slots: int,
        capabilities: dict,
        lease_ttl_seconds: float = DEFAULT_LEASE_TTL_SECONDS,
        wait_seconds: float = 0.0,
    ) -> 'SlotLease':
        deadline = time.monotonic() + max(0.0, wait_seconds)
        while True:
            for slot_id in range(max(1, max_slots)):
                lease = cls._try_acquire_slot(
                    slots_root,
                    slot_id,
                    job_id=job_id,
                    ram_reserved_gib=ram_reserved_gib,
                    usable_ram_gib=usable_ram_gib,
                    vcpus=vcpus,
                    cargo_build_jobs=cargo_build_jobs,
                    max_link_slots=max_link_slots,
                    capabilities=capabilities,
                    lease_ttl_seconds=lease_ttl_seconds,
                )
                if lease is not None:
                    return lease
            if time.monotonic() >= deadline:
                raise AdmissionError(
                    'slot_unavailable',
                    f'all {max_slots} worker slots in {slots_root} are currently locked',
                )
            time.sleep(0.05)

    @classmethod
    def _try_acquire_slot(
        cls,
        slots_root: Path,
        slot_id: int,
        *,
        job_id: str,
        ram_reserved_gib: float,
        usable_ram_gib: float,
        vcpus: int,
        cargo_build_jobs: int,
        max_link_slots: int,
        capabilities: dict,
        lease_ttl_seconds: float,
    ) -> 'SlotLease | None':
        for _attempt in range(2):
            try:
                slot_dir = _ensure_private_subdir(slots_root, f'slot-{slot_id}')
            except PermissionError:
                return None
            lock_path = slot_dir / SLOT_LOCK_NAME
            fd = None
            try:
                flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | getattr(os, 'O_CLOEXEC', 0)
                fd = os.open(lock_path, flags, 0o600)
                held = os.fstat(fd)
                if not stat.S_ISREG(held.st_mode) or held.st_nlink > 1:
                    raise AdmissionError(
                        'coordination_unavailable',
                        f'unsafe slot lock file {lock_path}',
                    )
                if held.st_nlink == 0:
                    # Lock file was concurrently unlinked by reclaim; retry cleanly.
                    continue
                if held.st_uid != os.geteuid():
                    return None
                if stat.S_IMODE(held.st_mode) & 0o022:
                    os.fchmod(fd, 0o600)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError as error:
                    if error.errno in (errno.EWOULDBLOCK, errno.EAGAIN):
                        return None
                    raise AdmissionError(
                        'coordination_unavailable',
                        f'cannot flock {lock_path}: {error}',
                    ) from error
                # Verify the locked inode is still the named path (guards concurrent reclaim).
                try:
                    named = os.lstat(lock_path)
                    dir_stat = os.lstat(slot_dir)
                except FileNotFoundError:
                    # Reclaim moved this slot while we were acquiring; retry once cleanly.
                    os.close(fd)
                    fd = None
                    continue
                if (named.st_dev, named.st_ino) != (held.st_dev, held.st_ino) or not stat.S_ISDIR(dir_stat.st_mode):
                    os.close(fd)
                    fd = None
                    continue
                now = utc_now_iso()
                metadata = {
                    'schema': LEASE_SCHEMA,
                    'slot_id': slot_id,
                    'pid': os.getpid(),
                    'pgid': os.getpgrp(),
                    'child_pid': None,
                    'job_id': job_id,
                    'started_at': now,
                    'heartbeat_at': now,
                    'lease_ttl_seconds': lease_ttl_seconds,
                    'scratch_dir': str(slot_dir),
                    'lock_path': str(lock_path),
                    'ram_reserved_gib': round(ram_reserved_gib, 3),
                    'usable_ram_gib': round(usable_ram_gib, 3),
                    'vcpus': vcpus,
                    'cargo_build_jobs': cargo_build_jobs,
                    'max_link_slots': max_link_slots,
                    'capabilities': capabilities,
                }
                lease = cls(slot_id, slot_dir, lock_path, fd, metadata)
                fd = None  # ownership transferred to SlotLease
                lease._write_metadata_locked()
                return lease
            except FileNotFoundError:
                continue
            finally:
                if fd is not None:
                    os.close(fd)
        return None

    def _write_metadata_locked(self) -> None:
        if self.fd is None:
            return
        payload = (json.dumps(self.metadata, sort_keys=True) + '\n').encode('utf-8')
        os.lseek(self.fd, 0, os.SEEK_SET)
        os.ftruncate(self.fd, 0)
        view = memoryview(payload)
        written = 0
        while written < len(view):
            n = os.write(self.fd, view[written:])
            if n <= 0:
                raise OSError('short write while updating slot lease metadata')
            written += n
        os.fsync(self.fd)

    def update(self, *, child_pid: int | None = None) -> None:
        with self._io_lock:
            if self.fd is None:
                return
            self.metadata['heartbeat_at'] = utc_now_iso()
            if child_pid is not None:
                self.metadata['child_pid'] = child_pid
            self._write_metadata_locked()

    def start_heartbeat(self, interval_seconds: float = DEFAULT_HEARTBEAT_SECONDS) -> None:
        if interval_seconds <= 0:
            return
        self._stop_event.clear()

        def _beat():
            while not self._stop_event.wait(interval_seconds):
                try:
                    self.update()
                except OSError:
                    break

        self._heartbeat_thread = threading.Thread(
            target=_beat, name=f'af-slot-{self.slot_id}-heartbeat', daemon=True,
        )
        self._heartbeat_thread.start()

    def stop_heartbeat(self) -> None:
        self._stop_event.set()
        if self._heartbeat_thread is not None:
            self._heartbeat_thread.join(timeout=2.0)
            self._heartbeat_thread = None

    def release(self) -> None:
        self.stop_heartbeat()
        with self._io_lock:
            if self.fd is not None:
                fd, self.fd = self.fd, None
                try:
                    os.close(fd)
                except OSError:
                    pass


def reclaim_stale_slots(
    slots_root: Path,
    *,
    max_age_seconds: float = 0.0,
    uninitialized_grace_seconds: float = 5.0,
) -> dict:
    """Safely reclaim unlocked worker slot directories using the exact unified `.af-slot.lock`.

    Tests non-blocking `fcntl.flock(LOCK_EX | LOCK_NB)` on `<slot_dir>/.af-slot.lock`:
    - Any slot whose `.af-slot.lock` is held by a live supervisor is NEVER deleted.
    - Any slot whose lock succeeds (supervisor exited or crashed) is atomically renamed
      out of the active slot namespace while holding the lock, then removed cleanly.
    """
    result = {'reclaimed': [], 'skipped_live': [], 'skipped_recent': [], 'errors': []}
    if not slots_root.exists() or slots_root.is_symlink():
        return result
    now = time.time()
    for entry in sorted(slots_root.iterdir()):
        name = entry.name
        try:
            info = os.lstat(entry)
        except FileNotFoundError:
            continue
        except OSError as error:
            result['errors'].append(f'{entry}: {error}')
            continue
        if not stat.S_ISDIR(info.st_mode):
            continue
        if name.startswith('.reclaim-'):
            if now - info.st_mtime < uninitialized_grace_seconds:
                continue
            try:
                shutil.rmtree(entry)
                result['reclaimed'].append(str(entry))
            except FileNotFoundError:
                continue
            except OSError as error:
                result['errors'].append(f'{entry}: {error}')
            continue
        if not name.startswith('slot-'):
            continue
        if os.geteuid() != 0 and info.st_uid != os.geteuid():
            continue

        lock_path = entry / SLOT_LOCK_NAME
        created_for_reclaim = False
        if not os.path.lexists(lock_path):
            min_age = max(uninitialized_grace_seconds, max_age_seconds)
            if now - info.st_mtime < min_age:
                result['skipped_recent'].append(str(entry))
                continue
            # Never rename+rmtree an unlocked slot directory. Remove provably empty
            # directories atomically via rmdir; if non-empty (stale files or a concurrent
            # worker creating .af-slot.lock), acquire flock on .af-slot.lock before renaming.
            try:
                os.rmdir(entry)
                result['reclaimed'].append(str(entry))
                continue
            except FileNotFoundError:
                continue
            except OSError as error:
                if error.errno not in (errno.ENOTEMPTY, errno.EEXIST):
                    result['errors'].append(f'{entry}: {error}')
                    continue
                created_for_reclaim = True

        fd = None
        try:
            cloexec = getattr(os, 'O_CLOEXEC', 0)
            if created_for_reclaim:
                try:
                    fd = os.open(
                        lock_path,
                        os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | cloexec,
                        0o600,
                    )
                except FileExistsError:
                    created_for_reclaim = False
                    fd = os.open(lock_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | cloexec)
            else:
                fd = os.open(lock_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | cloexec)
            held = os.fstat(fd)
            if not stat.S_ISREG(held.st_mode):
                result['errors'].append(f'{lock_path}: not a regular file')
                continue
            if held.st_nlink == 0:
                continue
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as error:
                if error.errno in (errno.EWOULDBLOCK, errno.EAGAIN):
                    result['skipped_live'].append(str(entry))
                    continue
                result['errors'].append(f'{lock_path}: {error}')
                continue
            # Confirm the lock path and slot directory still name our locked inodes before moving.
            try:
                named = os.lstat(lock_path)
                cur_dir = os.lstat(entry)
            except FileNotFoundError:
                continue
            if ((named.st_dev, named.st_ino) != (held.st_dev, held.st_ino)
                    or (cur_dir.st_dev, cur_dir.st_ino) != (info.st_dev, info.st_ino)):
                continue
            if not created_for_reclaim and max_age_seconds > 0 and (now - held.st_mtime) < max_age_seconds:
                result['skipped_recent'].append(str(entry))
                continue
            # Atomically move out of active namespace while STILL holding flock.
            reclaim_dir = slots_root / f'.reclaim-{name}-{os.getpid()}-{time.time_ns()}'
            os.rename(entry, reclaim_dir)
            shutil.rmtree(reclaim_dir)
            result['reclaimed'].append(str(entry))
        except FileNotFoundError:
            continue
        except OSError as error:
            result['errors'].append(f'{entry}: {error}')
        finally:
            if fd is not None:
                try:
                    os.close(fd)
                except OSError:
                    pass
    return result


def _same_device(left: Path, right: Path) -> bool:
    try:
        return os.stat(_deepest_existing_path(left)).st_dev == os.stat(_deepest_existing_path(right)).st_dev
    except OSError:
        return False


def resolve_gate_disk_paths(env: dict, extra_paths: list[Path] | None = None) -> list[Path]:
    """Compute disk roots preserving AF_GATE_TARGET_DIR > CARGO_TARGET_DIR > XDG_CACHE_HOME.

    TMPDIR / RUNNER_TEMP are added to the 40 GiB disk check only when they reside on a
    different filesystem than `/tmp`, because `/tmp` tmpfs has its own explicit 4 GiB check.
    """
    paths: list[Path] = []
    if env.get('AF_GATE_TARGET_DIR'):
        paths.append(Path(env['AF_GATE_TARGET_DIR']))
    elif env.get('CARGO_TARGET_DIR'):
        paths.append(Path(env['CARGO_TARGET_DIR']))
    else:
        cache_home = env.get('XDG_CACHE_HOME') or str(Path(env.get('HOME') or '/tmp') / '.cache')
        paths.append(Path(cache_home) / 'af' / 'gate-target')
    paths.append(Path.cwd())
    real_tmp = Path(os.path.realpath('/tmp'))
    for var_name in ('TMPDIR', 'RUNNER_TEMP'):
        val = env.get(var_name, '').strip()
        if val:
            candidate = Path(val)
            if not _same_device(candidate, real_tmp):
                paths.append(candidate)
    if extra_paths:
        paths.extend(extra_paths)
    return paths


def _has_lld(env: dict) -> bool:
    return shutil.which('ld.lld', path=env.get('PATH')) is not None


def build_supervised_env(
    base_env: dict,
    *,
    lease: SlotLease,
    slots_root: Path,
    usable_ram_gib: float,
    cargo_build_jobs: int,
    max_link_slots: int,
    configure_linker: bool = True,
) -> dict:
    """Build child environment without disturbing AF_GATE_TARGET_DIR / CARGO_TARGET_DIR."""
    env = dict(base_env)
    env['PYTHONDONTWRITEBYTECODE'] = '1'
    env['CARGO_BUILD_JOBS'] = str(cargo_build_jobs)
    env['AF_WORKER_ADMITTED'] = '1'
    env['AF_WORKER_SLOT_ID'] = str(lease.slot_id)
    env['AF_SLOT_SCRATCH'] = str(lease.slot_dir)
    env['AF_SLOT_LOCK_PATH'] = str(lease.lock_path)
    env['AF_WORKER_SLOTS_DIR'] = str(slots_root)
    env['AF_WORKER_USABLE_RAM_GIB'] = f'{usable_ram_gib:.4f}'
    env['AF_LINKER_MAX_SLOTS'] = str(max_link_slots)

    linker_slots_dir = _ensure_private_subdir(slots_root, LINKER_SLOTS_NAME)
    env['AF_LINKER_SLOT_DIR'] = str(linker_slots_dir)

    if configure_linker:
        wrapper = Path(__file__).resolve().with_name('ci-linker-wrapper.sh')
        if wrapper.is_file() and os.access(wrapper, os.X_OK):
            machine = platform.machine().lower()
            if sys.platform == 'linux' and machine in ('x86_64', 'amd64'):
                env.setdefault('CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER', str(wrapper))
                if _has_lld(env):
                    key = 'CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS'
                    existing = env.get(key, '')
                    parts = existing.split() if existing else []
                    if '-fuse-ld=lld' not in existing:
                        parts.extend(['-C', 'link-arg=-fuse-ld=lld'])
                    if '--threads=' not in existing:
                        parts.extend(['-C', 'link-arg=-Wl,--threads=2'])
                    env[key] = ' '.join(parts)
            elif sys.platform == 'darwin' and machine in ('arm64', 'aarch64'):
                env.setdefault('CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER', str(wrapper))
    return env


def _linux_children() -> list[int]:
    return [
        int(pid)
        for pid in Path(f'/proc/self/task/{os.getpid()}/children').read_text().split()
    ]


def _linux_exited(pid: int) -> bool:
    return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None


def _linux_sweep(leader_pid: int) -> list[int]:
    remaining = []
    for pid in _linux_children():
        if pid == leader_pid:
            continue
        if os.waitpid(pid, os.WNOHANG)[0] == 0:
            remaining.append(pid)
    return remaining


def _linux_send_child(pid: int, sig: int) -> None:
    os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    os.kill(pid, sig)


def _finish(code: int) -> int:
    if code < 0:
        sig = -code
        if sig not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(sig, signal.SIG_DFL)
        os.kill(os.getpid(), sig)
    return code


def _launch_failure(error: OSError) -> int:
    print(f'worker-admission: cannot start command: {error}', file=sys.stderr)
    return 127 if isinstance(error, FileNotFoundError) else 126


def _resolve_exec_argv(command: list[str], gate_owner: Path | None, use_gate_owner: bool) -> list[str]:
    if not use_gate_owner or sys.platform != 'linux':
        return command
    if gate_owner is None:
        candidate = Path(__file__).resolve().with_name('gate-owner.py')
        if candidate.is_file():
            gate_owner = candidate
    if gate_owner is None or not gate_owner.is_file():
        return command
    # Avoid double-wrapping if the command already launches gate-owner.py directly.
    if any(Path(arg).name == 'gate-owner.py' for arg in command[:2]):
        return command
    return [sys.executable, str(gate_owner), *command]


def _pgroup_alive(pgid: int) -> bool:
    try:
        os.killpg(pgid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _supervise_process_group(
    leader: subprocess.Popen,
    cancelled: list[int],
    *,
    drain_seconds: float = DRAIN_SECONDS,
    term_seconds: float = TERM_SECONDS,
    kill_seconds: float = KILL_SECONDS,
    poll_seconds: float = POLL_SECONDS,
) -> int:
    """Supervise `leader` and every member of its process group `leader.pid`.

    Used on non-Linux platforms (macOS/BSD) where PR_SET_CHILD_SUBREAPER is unavailable.
    Never returns — and thus never releases the slot lease — while any member of process
    group `leader.pid` survives, enforcing the same drain -> SIGTERM -> SIGKILL teardown
    lifecycle as Linux.
    """
    pgid = leader.pid

    def _signal_group(sig: int) -> None:
        try:
            os.killpg(pgid, sig)
        except ProcessLookupError:
            pass
        except PermissionError:
            if leader.poll() is None:
                try:
                    leader.send_signal(sig)
                except ProcessLookupError:
                    pass

    leader_code: int | None = None
    drain_until: float | None = None
    stopping: int | None = None
    kill_at: float | None = None
    stop_until: float | None = None
    failed = False

    try:
        while True:
            if leader_code is None:
                polled = leader.poll()
                if polled is not None:
                    leader_code = polled
            done = leader_code is not None
            group_alive = _pgroup_alive(pgid)
            now = time.monotonic()

            if cancelled and stopping is None:
                stopping = cancelled[0]
            if done and drain_until is None:
                drain_until = now + drain_seconds
            if done and not group_alive:
                break
            if stopping is None and drain_until is not None and now >= drain_until:
                print(
                    'worker-admission: live descendants exceeded the normal drain bound',
                    file=sys.stderr, flush=True,
                )
                failed = True
                stopping = signal.SIGTERM
            if stopping is not None:
                if kill_at is None:
                    _signal_group(stopping)
                    kill_at = now + term_seconds
                    stop_until = kill_at + kill_seconds
                if now >= kill_at:
                    _signal_group(signal.SIGKILL)
                if stop_until is not None and now >= stop_until:
                    raise TimeoutError('supervised children did not exit after termination')
            time.sleep(poll_seconds)

        if cancelled:
            return -cancelled[0]
        return 125 if failed and leader_code == 0 else leader_code
    finally:
        if leader.poll() is None or _pgroup_alive(pgid):
            print('worker-admission: emergency teardown after supervision failure', file=sys.stderr)
            until = stop_until if stop_until is not None else time.monotonic() + kill_seconds
            while True:
                _signal_group(signal.SIGKILL)
                if leader.poll() is not None and not _pgroup_alive(pgid):
                    break
                if time.monotonic() >= until:
                    print('worker-admission: child cleanup unconfirmed', file=sys.stderr)
                    break
                time.sleep(poll_seconds)


def supervise_command(
    command: list[str],
    *,
    lease: SlotLease,
    child_env: dict,
    gate_owner: Path | None = None,
    use_gate_owner: bool = True,
    heartbeat_seconds: float = DEFAULT_HEARTBEAT_SECONDS,
) -> int:
    """Spawn and supervise child while holding `lease` for its entire lifetime."""
    exec_argv = _resolve_exec_argv(command, gate_owner, use_gate_owner)

    cancelled: list[int] = []

    def _cancel(sig, _frame):
        if not cancelled:
            cancelled.append(sig)

    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
        signal.signal(sig, _cancel)
    signal.signal(signal.SIGCHLD, signal.SIG_DFL)

    preexec = None
    popen_kwargs: dict = {}
    if sys.platform == 'linux':
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
            raise OSError(ctypes.get_errno(), 'PR_SET_CHILD_SUBREAPER')
        supervisor_pid = os.getpid()

        def _bind_pdeathsig():
            # Runs single-threaded before heartbeat thread starts; closes owner-death window.
            child_libc = ctypes.CDLL(None, use_errno=True)
            child_libc.prctl(1, signal.SIGTERM, 0, 0, 0)  # PR_SET_PDEATHSIG
            if os.getppid() != supervisor_pid:
                os.kill(os.getpid(), signal.SIGTERM)

        preexec = _bind_pdeathsig
    else:
        # On macOS/BSD without PR_SET_CHILD_SUBREAPER, isolate child in its own process group
        # so cancellation reaps child toolchains (cargo/rustc/nextest) cleanly.
        popen_kwargs['process_group'] = 0

    try:
        leader = subprocess.Popen(exec_argv, env=child_env, preexec_fn=preexec, **popen_kwargs)
    except OSError as error:
        return _launch_failure(error)

    lease.update(child_pid=leader.pid)
    lease.start_heartbeat(heartbeat_seconds)

    if sys.platform != 'linux':
        return _supervise_process_group(leader, cancelled)

    drain_until = None
    stopping = None
    kill_at = None
    stop_until = None
    failed = False
    term_sent: set[int] = set()
    try:
        while True:
            done = _linux_exited(leader.pid)
            remaining = _linux_sweep(leader.pid)
            now = time.monotonic()
            if cancelled and stopping is None:
                stopping = cancelled[0]
            if done and drain_until is None:
                drain_until = now + DRAIN_SECONDS
            if done and not remaining and _linux_children() == [leader.pid]:
                break
            if stopping is None and drain_until is not None and now >= drain_until:
                print(
                    'worker-admission: live descendants exceeded the normal drain bound',
                    file=sys.stderr, flush=True,
                )
                failed = True
                stopping = signal.SIGTERM
            if stopping is not None:
                if kill_at is None:
                    _linux_send_child(leader.pid, stopping)
                    kill_at = now + TERM_SECONDS
                    stop_until = kill_at + KILL_SECONDS
                for pid in remaining:
                    if now >= kill_at:
                        _linux_send_child(pid, signal.SIGKILL)
                    elif pid not in term_sent:
                        _linux_send_child(pid, stopping)
                        term_sent.add(pid)
                term_sent.intersection_update(remaining)
                if now >= kill_at:
                    _linux_send_child(leader.pid, signal.SIGKILL)
                if now >= stop_until:
                    raise TimeoutError('supervised children did not exit after termination')
            time.sleep(POLL_SECONDS)
        code = leader.wait()
        if cancelled:
            return -cancelled[0]
        return 125 if failed and code == 0 else code
    finally:
        if leader.returncode is None:
            print('worker-admission: emergency teardown after supervision failure', file=sys.stderr)
            until = stop_until if stop_until is not None else time.monotonic() + KILL_SECONDS
            try:
                while True:
                    _linux_send_child(leader.pid, signal.SIGKILL)
                    for pid in _linux_sweep(leader.pid):
                        _linux_send_child(pid, signal.SIGKILL)
                    if (_linux_exited(leader.pid) and not _linux_sweep(leader.pid)
                            and _linux_children() == [leader.pid]):
                        leader.wait()
                        break
                    if time.monotonic() >= until:
                        print('worker-admission: child cleanup unconfirmed', file=sys.stderr)
                        break
                    time.sleep(POLL_SECONDS)
            except OSError as error:
                print(f'worker-admission: child cleanup unconfirmed: {error}', file=sys.stderr)


def run_admission_checks(
    env: dict,
    *,
    disk_paths: list[Path] | None = None,
    tmp_path: Path | None = None,
    archive_mode: bool = False,
    min_ram_gib: float = MIN_RAM_GIB,
    min_disk_bytes: int = REQUIRED_DISK_FREE_BYTES,
    min_inodes: int = REQUIRED_FREE_INODES,
    min_tmpfs_bytes: int = REQUIRED_TMPFS_FREE_BYTES,
    required_capabilities: tuple[str, ...] = DEFAULT_REQUIRED_CAPABILITIES,
) -> dict:
    effective_umask = enforce_safe_umask()
    if env.get('TMPDIR'):
        validate_tmpdir_outside_git(Path(env['TMPDIR']))

    usable_ram_gib = detect_usable_ram_gib()
    vcpus = detect_vcpus()
    max_link_slots = compute_max_link_slots(usable_ram_gib, min_ram_gib=min_ram_gib)
    cargo_build_jobs = compute_cargo_build_jobs(vcpus, usable_ram_gib)
    max_worker_slots = compute_max_worker_slots(usable_ram_gib, min_ram_gib=min_ram_gib)

    roots = disk_paths if disk_paths is not None else resolve_gate_disk_paths(env)
    storage = check_disk_inodes_and_tmpfs(
        roots,
        tmp_path=tmp_path,
        archive_mode=archive_mode,
        min_disk_bytes=min_disk_bytes,
        min_inodes=min_inodes,
        min_tmpfs_bytes=min_tmpfs_bytes,
    )
    capabilities = probe_capabilities(required=required_capabilities)
    return {
        'schema': ADMISSION_SCHEMA,
        'admitted': True,
        'umask': f'{effective_umask:04o}',
        'usable_ram_gib': round(usable_ram_gib, 3),
        'vcpus': vcpus,
        'cargo_build_jobs': cargo_build_jobs,
        'max_link_slots': max_link_slots,
        'max_worker_slots': max_worker_slots,
        'storage': storage,
        'capabilities': capabilities,
    }


def _parse_capabilities(raw: str | None) -> tuple[str, ...]:
    if raw is None:
        return DEFAULT_REQUIRED_CAPABILITIES
    if not raw.strip():
        return ()
    return tuple(item.strip() for item in raw.split(',') if item.strip())


def _add_admission_flags(parser: argparse.ArgumentParser) -> None:
    parser.add_argument('--slots-dir', type=Path, default=None,
                        help='override worker slots root (tests only; defaults to real /tmp/af-worker-slots)')
    parser.add_argument('--disk-path', type=Path, action='append', default=None,
                        help='explicit disk path(s) to check for free bytes and inodes')
    parser.add_argument('--tmp-path', type=Path, default=None,
                        help='override /tmp path for tmpfs check (tests only)')
    parser.add_argument('--archive-mode', action='store_true', default=False,
                        help='require +4 GiB archive extraction reserve (44 GiB total)')
    parser.add_argument('--require-capabilities', default=None,
                        help='comma-separated required capability probes (default: git,loopback,ps)')


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest='command', required=True)

    p_supervise = sub.add_parser('supervise', help='admit, hold unified slot lock, and supervise command')
    _add_admission_flags(p_supervise)
    p_supervise.add_argument('--job-id', default=None)
    p_supervise.add_argument('--max-slots', type=int, default=None)
    p_supervise.add_argument('--wait-seconds', type=float, default=0.0)
    p_supervise.add_argument('--heartbeat-seconds', type=float, default=DEFAULT_HEARTBEAT_SECONDS)
    p_supervise.add_argument('--lease-ttl-seconds', type=float, default=DEFAULT_LEASE_TTL_SECONDS)
    p_supervise.add_argument('--gate-owner', type=Path, default=None)
    p_supervise.add_argument('--no-gate-owner', action='store_true', default=False)
    p_supervise.add_argument('--no-configure-linker', action='store_true', default=False)
    p_supervise.add_argument('--json-report', type=Path, default=None)
    p_supervise.add_argument('cmd', nargs=argparse.REMAINDER)

    p_probe = sub.add_parser('probe', help='check worker admission thresholds and print JSON')
    _add_admission_flags(p_probe)
    p_probe.add_argument('--json', action='store_true', default=False)

    p_reclaim = sub.add_parser('reclaim', help='safely reclaim unlocked stale slot directories')
    p_reclaim.add_argument('--slots-dir', type=Path, default=None)
    p_reclaim.add_argument('--max-age', type=float, default=0.0)
    p_reclaim.add_argument('--grace-seconds', type=float, default=5.0)
    p_reclaim.add_argument('--json', action='store_true', default=False)

    args = parser.parse_args(argv)

    try:
        if args.command == 'reclaim':
            slots_root = verified_slots_root(args.slots_dir)
            report = reclaim_stale_slots(
                slots_root,
                max_age_seconds=args.max_age,
                uninitialized_grace_seconds=args.grace_seconds,
            )
            if args.json:
                print(json.dumps(report, sort_keys=True))
            else:
                print(
                    f"reclaimed={len(report['reclaimed'])} "
                    f"skipped_live={len(report['skipped_live'])} "
                    f"errors={len(report['errors'])}",
                )
            return 1 if report['errors'] else 0

        archive_mode = bool(args.archive_mode or os.environ.get('AF_ARCHIVE_MODE') == '1')
        required_caps = _parse_capabilities(args.require_capabilities)
        admission = run_admission_checks(
            os.environ,
            disk_paths=args.disk_path,
            tmp_path=args.tmp_path,
            archive_mode=archive_mode,
            required_capabilities=required_caps,
        )

        if args.command == 'probe':
            if args.json:
                print(json.dumps(admission, sort_keys=True))
            else:
                print(
                    f"admitted: ram={admission['usable_ram_gib']}GiB vcpus={admission['vcpus']} "
                    f"cargo_jobs={admission['cargo_build_jobs']} link_slots={admission['max_link_slots']} "
                    f"umask={admission['umask']}",
                )
            return 0

        cmd = list(args.cmd)
        if cmd and cmd[0] == '--':
            cmd = cmd[1:]
        if not cmd:
            print('usage: worker-admission.py supervise [options] -- COMMAND [ARGS...]', file=sys.stderr)
            return 2

        slots_root = verified_slots_root(args.slots_dir)
        max_slots = args.max_slots if args.max_slots is not None else admission['max_worker_slots']
        job_id = args.job_id or os.environ.get('GITHUB_JOB') or os.environ.get('AF_TASK_ID') or f'pid-{os.getpid()}'
        lease = SlotLease.acquire(
            slots_root,
            max_slots,
            job_id=job_id,
            ram_reserved_gib=MIN_RAM_GIB,
            usable_ram_gib=admission['usable_ram_gib'],
            vcpus=admission['vcpus'],
            cargo_build_jobs=admission['cargo_build_jobs'],
            max_link_slots=admission['max_link_slots'],
            capabilities=admission['capabilities'],
            lease_ttl_seconds=args.lease_ttl_seconds,
            wait_seconds=args.wait_seconds,
        )
        try:
            child_env = build_supervised_env(
                os.environ,
                lease=lease,
                slots_root=slots_root,
                usable_ram_gib=admission['usable_ram_gib'],
                cargo_build_jobs=admission['cargo_build_jobs'],
                max_link_slots=admission['max_link_slots'],
                configure_linker=not args.no_configure_linker,
            )
            if args.json_report is not None:
                args.json_report.parent.mkdir(parents=True, exist_ok=True)
                args.json_report.write_text(
                    json.dumps({**admission, 'lease': lease.metadata}, sort_keys=True) + '\n',
                    encoding='utf-8',
                )
            code = supervise_command(
                cmd,
                lease=lease,
                child_env=child_env,
                gate_owner=args.gate_owner,
                use_gate_owner=not args.no_gate_owner,
                heartbeat_seconds=args.heartbeat_seconds,
            )
        finally:
            lease.release()
        return _finish(code)
    except AdmissionError as error:
        print(f'worker-admission refused ({error.reason}): {error.detail}', file=sys.stderr)
        return 75
    except (OSError, TimeoutError) as error:
        print(f'worker-admission: {error}', file=sys.stderr)
        return 125


if __name__ == '__main__':
    sys.exit(main())
