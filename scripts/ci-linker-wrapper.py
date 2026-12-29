#!/usr/bin/env python3
"""Portable Linux + macOS linker semaphore wrapper using fcntl.flock (B6/B8).

Enforces the host-wide concurrent link ceiling:
  - Rejects any host with usable RAM < 4.5 GiB (`insufficient_ram`); never forces
    `max(1, ...)` below the 60% RAM ceiling (0.60 * 4.5 = 2.7 GiB > 2.5 GiB/link).
  - Admitted linker slots = floor(0.60 * usable_ram_gib / 2.5) (guaranteed >= 1).
  - Acquires an exclusive non-blocking `fcntl.flock` on one of
    `<AF_LINKER_SLOT_DIR>/link-slot-<N>.lock` (defaulting to root-verified
    `/tmp/af-worker-slots/linker-slots`), waiting fairly if all slots are busy.

Invocation modes:
  1. Cargo linker mode (via scripts/ci-linker-wrapper.sh):
       ci-linker-wrapper.py [linker-args...]
     Delegates to $AF_REAL_LINKER (default: `cc`).
  2. Command-wrap mode (for cargo-zigbuild musl cross-targets in release.yml):
       ci-linker-wrapper.py --exec -- COMMAND [ARGS...]
     Holds a linker slot around COMMAND without breaking cargo-zigbuild's internal shim.
"""
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import time

sys.dont_write_bytecode = True

GIB = 1024 ** 3
MIN_RAM_GIB = 4.5
LINK_RAM_FRACTION = 0.60
LINK_PER_SLOT_GIB = 2.5
DEFAULT_WAIT_TIMEOUT_SECONDS = 600.0
POLL_SECONDS = 0.05
LINKER_METRIC_SCHEMA = 'af.linker-metric/1'


class LinkerAdmissionError(Exception):
    def __init__(self, reason: str, detail: str):
        super().__init__(f'{reason}: {detail}')
        self.reason = reason
        self.detail = detail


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
    raise LinkerAdmissionError('ram_detection_failed', 'unable to determine host physical memory')


def _cgroup_v2_dirs() -> list[Path]:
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
    for cg_dir in _cgroup_v2_dirs():
        raw_v2 = _read_text_if_exists(cg_dir / 'memory.max')
        if raw_v2 and raw_v2 != 'max':
            try:
                val = int(raw_v2)
                if 0 < val < (1 << 60):
                    candidates.append(val)
            except ValueError:
                pass
    raw_v1 = _read_text_if_exists(Path('/sys/fs/cgroup/memory/memory.limit_in_bytes'))
    if raw_v1:
        try:
            val = int(raw_v1)
            if 0 < val < (1 << 60):
                candidates.append(val)
        except ValueError:
            pass
    if not candidates:
        return None
    limit = min(candidates)
    if host_ram_bytes is not None and limit > host_ram_bytes:
        return host_ram_bytes
    return limit


def detect_host_usable_ram_gib() -> float:
    host = detect_host_ram_bytes()
    cgroup = detect_cgroup_ram_bytes(host)
    usable = min(host, cgroup) if cgroup is not None else host
    return usable / GIB


def detect_usable_ram_gib(env: dict | None = None) -> float:
    """Return usable RAM in GiB; env hint may tighten but never raise above real host/cgroup RAM."""
    real_ram = detect_host_usable_ram_gib()
    mapping = env if env is not None else os.environ
    override = mapping.get('AF_WORKER_USABLE_RAM_GIB', '').strip()
    if override:
        try:
            val = float(override)
            if math.isfinite(val) and val > 0:
                return min(real_ram, val)
        except ValueError:
            pass
        raise LinkerAdmissionError('invalid_ram_value', f'invalid AF_WORKER_USABLE_RAM_GIB={override!r}')
    return real_ram


def compute_max_link_slots(usable_ram_gib: float, requested_max: int | None = None) -> int:
    """Return floor(0.60 * usable_ram_gib / 2.5); reject < 4.5 GiB unconditionally."""
    if usable_ram_gib < MIN_RAM_GIB:
        raise LinkerAdmissionError(
            'insufficient_ram',
            f'usable RAM {usable_ram_gib:.2f} GiB is below the {MIN_RAM_GIB:.1f} GiB admission floor',
        )
    ram_slots = math.floor(LINK_RAM_FRACTION * usable_ram_gib / LINK_PER_SLOT_GIB)
    if ram_slots < 1:
        raise LinkerAdmissionError(
            'insufficient_ram',
            f'usable RAM {usable_ram_gib:.2f} GiB yields 0 linker slots under the 60% ceiling',
        )
    if requested_max is not None:
        if requested_max < 1:
            raise LinkerAdmissionError(
                'invalid_linker_slots',
                f'AF_LINKER_MAX_SLOTS must be >= 1, got {requested_max}',
            )
        return min(requested_max, ram_slots)
    return ram_slots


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


def _verify_dir_safety(directory: Path, *, require_root: bool) -> None:
    try:
        info = os.lstat(directory)
    except OSError as error:
        raise LinkerAdmissionError('coordination_unavailable', f'cannot stat {directory}: {error}') from error
    if not stat.S_ISDIR(info.st_mode):
        raise LinkerAdmissionError('coordination_unavailable', f'{directory} is not a directory')
    mode = stat.S_IMODE(info.st_mode)
    if require_root and info.st_uid != 0:
        overflow_uid = _linux_unmapped_root_overflow_uid()
        if overflow_uid is None or info.st_uid != overflow_uid:
            raise LinkerAdmissionError(
                'coordination_unavailable',
                f'system temp directory {directory} is owned by uid {info.st_uid}, expected root',
            )
    if (mode & stat.S_IWOTH) and not (mode & stat.S_ISVTX):
        raise LinkerAdmissionError(
            'coordination_unavailable',
            f'directory {directory} is world-writable without sticky bit',
        )


def _ensure_safe_dir_chain(target: Path, *, require_root_base: bool = False) -> Path:
    if target.is_symlink():
        raise LinkerAdmissionError('coordination_unavailable', f'linker slot dir cannot be a symlink: {target}')
    # Walk up to deepest existing ancestor, verify it, then create children with mode 0o700.
    missing: list[str] = []
    cur = target
    while not cur.exists():
        if cur.is_symlink():
            raise LinkerAdmissionError('coordination_unavailable', f'symlink in linker slot path: {cur}')
        missing.append(cur.name)
        parent = cur.parent
        if parent == cur:
            break
        cur = parent
    real_base = Path(os.path.realpath(cur))
    _verify_dir_safety(real_base, require_root=require_root_base)
    built = real_base
    for part in reversed(missing):
        built = built / part
        try:
            os.mkdir(built, 0o700)
        except FileExistsError:
            pass
        except OSError as error:
            raise LinkerAdmissionError('coordination_unavailable', f'cannot create {built}: {error}') from error
        _verify_dir_safety(built, require_root=False)
    return built


def resolve_linker_slot_dir(env: dict | None = None) -> Path:
    mapping = env if env is not None else os.environ
    explicit = mapping.get('AF_LINKER_SLOT_DIR', '').strip()
    if explicit:
        slot_dir = _ensure_safe_dir_chain(Path(explicit), require_root_base=False)
    else:
        tmp_real = Path(os.path.realpath('/tmp'))
        _verify_dir_safety(tmp_real, require_root=True)
        slots_root = tmp_real / 'af-worker-slots'
        try:
            os.mkdir(slots_root, 0o700)
        except FileExistsError:
            pass
        _verify_dir_safety(slots_root, require_root=False)
        root_info = os.lstat(slots_root)
        allowed_uids = {0, os.geteuid()}
        overflow_uid = _linux_unmapped_root_overflow_uid()
        if overflow_uid is not None and (stat.S_IMODE(root_info.st_mode) & stat.S_ISVTX):
            allowed_uids.add(overflow_uid)
        if root_info.st_uid not in allowed_uids:
            raise LinkerAdmissionError(
                'coordination_unavailable',
                f'slots root {slots_root} owned by unexpected uid {root_info.st_uid}',
            )
        slot_dir = slots_root / 'linker-slots'
        try:
            os.mkdir(slot_dir, 0o700)
        except FileExistsError:
            pass
        except OSError as error:
            raise LinkerAdmissionError('coordination_unavailable', f'cannot create {slot_dir}: {error}') from error

    _verify_dir_safety(slot_dir, require_root=False)
    info = os.lstat(slot_dir)
    if info.st_uid != os.geteuid():
        raise LinkerAdmissionError(
            'coordination_unavailable',
            f'linker slot dir {slot_dir} owned by unexpected uid {info.st_uid}',
        )
    mode = stat.S_IMODE(info.st_mode)
    if mode & 0o022:
        os.chmod(slot_dir, mode & ~0o022)
    return slot_dir


def acquire_linker_slot(
    slot_dir: Path,
    max_slots: int,
    *,
    timeout_seconds: float = DEFAULT_WAIT_TIMEOUT_SECONDS,
) -> tuple[int, int, Path, float]:
    """Acquire an exclusive flock on one of `link-slot-0.lock .. link-slot-(N-1).lock`."""
    start = time.monotonic()
    deadline = start + max(0.0, timeout_seconds)
    flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | getattr(os, 'O_CLOEXEC', 0)
    while True:
        for slot_id in range(max_slots):
            lock_path = slot_dir / f'link-slot-{slot_id}.lock'
            fd = None
            try:
                fd = os.open(lock_path, flags, 0o600)
                held = os.fstat(fd)
                if not stat.S_ISREG(held.st_mode) or held.st_nlink != 1:
                    raise LinkerAdmissionError('coordination_unavailable', f'unsafe linker lock {lock_path}')
                if held.st_uid != os.geteuid():
                    raise LinkerAdmissionError(
                        'coordination_unavailable',
                        f'linker lock {lock_path} owned by unexpected uid {held.st_uid}',
                    )
                if stat.S_IMODE(held.st_mode) & 0o022:
                    os.fchmod(fd, 0o600)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError as error:
                    if error.errno in (errno.EWOULDBLOCK, errno.EAGAIN):
                        os.close(fd)
                        fd = None
                        continue
                    raise LinkerAdmissionError('coordination_unavailable', f'cannot flock {lock_path}: {error}') from error
                try:
                    named = os.lstat(lock_path)
                except FileNotFoundError:
                    os.close(fd)
                    fd = None
                    continue
                if (named.st_dev, named.st_ino) != (held.st_dev, held.st_ino):
                    os.close(fd)
                    fd = None
                    continue
                waited = time.monotonic() - start
                payload = (json.dumps({'pid': os.getpid(), 'slot_id': slot_id, 'max_slots': max_slots}) + '\n').encode('utf-8')
                os.lseek(fd, 0, os.SEEK_SET)
                os.ftruncate(fd, 0)
                view = memoryview(payload)
                written = 0
                while written < len(view):
                    n = os.write(fd, view[written:])
                    if n <= 0:
                        raise OSError('short write while updating linker slot metadata')
                    written += n
                return slot_id, fd, lock_path, waited
            except Exception:
                if fd is not None:
                    os.close(fd)
                raise
        if time.monotonic() >= deadline:
            raise LinkerAdmissionError(
                'linker_slot_timeout',
                f'timed out after {timeout_seconds:.1f}s waiting for one of {max_slots} linker slots in {slot_dir}',
            )
        time.sleep(POLL_SECONDS)


def _inherited_held_slot(env: dict, slot_dir: Path) -> int | None:
    """Return the inherited slot_id if an active ancestor already holds a flock in `slot_dir`.

    Prevents `--exec` (e.g. `cargo zigbuild`) from deadlocking when a child build script
    or proc-macro invokes `ci-linker-wrapper.sh` while `max_slots == 1` or slots are full.
    Verifies the lock file is genuinely held by the live recorded PID so stale or forged
    environment variables cannot bypass admission.
    """
    held_dir = env.get('AF_LINKER_SLOT_HELD_DIR', '').strip()
    held_id_raw = env.get('AF_LINKER_SLOT_HELD_ID', '').strip()
    held_pid_raw = env.get('AF_LINKER_SLOT_HELD_PID', '').strip()
    if not (held_dir and held_id_raw and held_pid_raw):
        return None
    try:
        resolved = str(slot_dir.resolve())
        if held_dir != resolved:
            return None
        held_id = int(held_id_raw)
        held_pid = int(held_pid_raw)
        if held_id < 0 or held_pid <= 0 or held_pid == os.getpid():
            return None
        os.kill(held_pid, 0)
    except (OSError, ValueError):
        return None

    lock_path = slot_dir / f'link-slot-{held_id}.lock'
    flags = os.O_RDWR | os.O_NOFOLLOW | getattr(os, 'O_CLOEXEC', 0)
    probe_fd = None
    try:
        probe_fd = os.open(lock_path, flags)
        info = os.fstat(probe_fd)
        if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.geteuid():
            return None
        try:
            fcntl.flock(probe_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            # Lock was NOT held by the ancestor; do not treat as re-entrant.
            return None
        except OSError as error:
            if error.errno not in (errno.EWOULDBLOCK, errno.EAGAIN):
                return None
        raw = os.pread(probe_fd, 4096, 0).decode('utf-8', errors='replace')
        meta = json.loads(raw)
        if meta.get('pid') == held_pid and meta.get('slot_id') == held_id:
            return held_id
    except (OSError, ValueError, json.JSONDecodeError):
        return None
    finally:
        if probe_fd is not None:
            try:
                os.close(probe_fd)
            except OSError:
                pass
    return None


def _record_linker_metrics(env: dict, record: dict) -> None:
    metrics_path = env.get('AF_LINKER_METRICS', '').strip()
    if not metrics_path:
        return
    try:
        path = Path(metrics_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open('a', encoding='utf-8') as stream:
            stream.write(json.dumps(record, sort_keys=True) + '\n')
    except OSError:
        pass


def run_wrapped(argv: list[str], env: dict | None = None) -> int:
    mapping = dict(os.environ if env is None else env)
    # Enforce safe umask go-w (preserving stricter 0077) for any lock/link outputs.
    current_umask = os.umask(0o022)
    os.umask(current_umask | 0o022)

    if argv and argv[0] == '--exec':
        cmd = argv[1:]
        if cmd and cmd[0] == '--':
            cmd = cmd[1:]
        if not cmd:
            print('usage: ci-linker-wrapper.py --exec -- COMMAND [ARGS...]', file=sys.stderr)
            return 2
        mode = 'exec'
    else:
        real_linker = mapping.get('AF_REAL_LINKER', '').strip() or 'cc'
        cmd = [real_linker, *argv]
        mode = 'linker'

    usable_ram = detect_usable_ram_gib(mapping)
    requested_raw = mapping.get('AF_LINKER_MAX_SLOTS', '').strip()
    requested_max = None
    if requested_raw:
        try:
            requested_max = int(requested_raw)
        except ValueError as error:
            raise LinkerAdmissionError(
                'invalid_linker_slots',
                f'AF_LINKER_MAX_SLOTS must be an integer, got {requested_raw!r}',
            ) from error
    max_slots = compute_max_link_slots(usable_ram, requested_max=requested_max)
    slot_dir = resolve_linker_slot_dir(mapping)

    timeout_raw = mapping.get('AF_LINKER_WAIT_TIMEOUT', '').strip()
    timeout_seconds = DEFAULT_WAIT_TIMEOUT_SECONDS
    if timeout_raw:
        try:
            timeout_seconds = float(timeout_raw)
        except ValueError:
            timeout_seconds = DEFAULT_WAIT_TIMEOUT_SECONDS

    inherited_slot = _inherited_held_slot(mapping, slot_dir)
    fd: int | None = None
    reentrant = inherited_slot is not None
    child_env = dict(mapping)
    if reentrant:
        slot_id = inherited_slot
        waited = 0.0
    else:
        slot_id, fd, _lock_path, waited = acquire_linker_slot(
            slot_dir, max_slots, timeout_seconds=timeout_seconds,
        )
        child_env['AF_LINKER_SLOT_HELD_DIR'] = str(slot_dir.resolve())
        child_env['AF_LINKER_SLOT_HELD_ID'] = str(slot_id)
        child_env['AF_LINKER_SLOT_HELD_PID'] = str(os.getpid())
    link_start = time.monotonic()
    exit_code = 1
    try:
        completed = subprocess.run(cmd, env=child_env, check=False)
        exit_code = completed.returncode
    except FileNotFoundError as error:
        print(f'ci-linker-wrapper: cannot execute {cmd[0]}: {error}', file=sys.stderr)
        exit_code = 127
    except OSError as error:
        print(f'ci-linker-wrapper: cannot execute {cmd[0]}: {error}', file=sys.stderr)
        exit_code = 126
    finally:
        link_seconds = round(time.monotonic() - link_start, 4)
        wait_seconds = round(waited, 4)
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass
        metric = {
            'schema': LINKER_METRIC_SCHEMA,
            'label': Path(cmd[0]).name,
            'stage': 'link',
            'mode': mode,
            'slot_id': slot_id,
            'max_slots': max_slots,
            'wait_seconds': wait_seconds,
            'link_seconds': link_seconds,
            'elapsed_seconds': link_seconds,
            'exit_code': exit_code,
        }
        if reentrant:
            metric['reentrant'] = True
        _record_linker_metrics(mapping, metric)

    if exit_code < 0:
        sig = -exit_code
        if sig not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(sig, signal.SIG_DFL)
        os.kill(os.getpid(), sig)
    return exit_code


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else list(argv)
    try:
        return run_wrapped(args)
    except LinkerAdmissionError as error:
        print(f'ci-linker-wrapper refused ({error.reason}): {error.detail}', file=sys.stderr)
        return 75
    except OSError as error:
        print(f'ci-linker-wrapper: {error}', file=sys.stderr)
        return 125


if __name__ == '__main__':
    sys.exit(main())
