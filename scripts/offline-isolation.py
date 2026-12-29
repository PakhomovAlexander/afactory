#!/usr/bin/env python3
"""Enforce OS-level outbound network isolation while permitting loopback (127.0.0.1 / ::1).

    offline-isolation.py --check
    offline-isolation.py --print-command -- COMMAND [ARGS...]
    offline-isolation.py -- COMMAND [ARGS...]

AF_SELF_OFFLINE=1 alone cannot stop a test or subprocess that ignores the environment variable.
This wrapper enforces kernel-level outbound network isolation and fails closed if isolation
cannot be established:

- Linux: uses an existing kernel-verified loopback-only network namespace (such as Docker
  `--network=none`), or enters `CLONE_NEWUSER | CLONE_NEWNET` with an identity non-root
  UID/GID mapping (`<uid> <uid> 1`), brings up `lo` via ioctl before `execvpe()` so the
  kernel drops all capabilities on exec and preserves non-root UID/EACCES semantics.
- macOS: wraps execution in `sandbox-exec` with a narrow Seatbelt profile that denies remote
  outbound IP connections while permitting localhost loopback.
"""
import argparse
import ctypes
import errno
import fcntl
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import sys

sys.dont_write_bytecode = True

SCRIPT_PATH = Path(__file__).resolve()
MACOS_SBPL_PROFILE = (
    '(version 1)'
    '(allow default)'
    '(deny network-outbound (remote ip "*:*"))'
    '(allow network-outbound (remote ip "localhost:*"))'
)
# Linux namespace and netdevice ioctl constants for non-root isolation without iproute2.
_CLONE_NEWUSER = 0x10000000
_CLONE_NEWNET = 0x40000000
_SIOCGIFFLAGS = 0x8913
_SIOCSIFFLAGS = 0x8914
_IFF_UP = 0x1
_IFF_RUNNING = 0x40


class OfflineIsolationError(RuntimeError):
    """Raised when OS-level offline isolation cannot be verified or enforced."""


def parse_linux_proc_net(dev_text, route_text, ipv6_route_text=None):
    """Return `(is_isolated, detail)` from Linux `/proc/net/{dev,route,ipv6_route}` contents.

    Isolation holds only when `lo` is the sole network interface and no route uses any other
    interface. Any malformed table or unexpected interface fails closed.
    """
    dev_lines = [line.strip() for line in dev_text.splitlines()[2:] if line.strip()]
    interfaces = []
    for line in dev_lines:
        if ':' not in line:
            return False, f'malformed /proc/net/dev line: {line!r}'
        interfaces.append(line.split(':', 1)[0].strip())
    if interfaces != ['lo']:
        non_lo = [iface for iface in interfaces if iface != 'lo']
        return False, f'non-loopback interfaces present: {non_lo or interfaces}'

    route_lines = [line.strip() for line in route_text.splitlines()[1:] if line.strip()]
    for line in route_lines:
        fields = line.split()
        if not fields or fields[0] != 'lo':
            return False, f'non-loopback IPv4 route present: {line!r}'

    if ipv6_route_text is not None:
        v6_lines = [line.strip() for line in ipv6_route_text.splitlines() if line.strip()]
        for line in v6_lines:
            fields = line.split()
            if not fields or fields[-1] != 'lo':
                return False, f'non-loopback IPv6 route present: {line!r}'

    return True, 'verified loopback-only Linux network namespace'


def is_linux_loopback_only_netns(proc_net=Path('/proc/net')):
    """Check whether the current Linux process is already in a loopback-only network namespace."""
    proc_net = Path(proc_net)
    try:
        dev_text = (proc_net / 'dev').read_text(encoding='utf-8')
        route_text = (proc_net / 'route').read_text(encoding='utf-8')
    except OSError as error:
        return False, f'cannot read {proc_net}: {error}'
    v6_path = proc_net / 'ipv6_route'
    v6_text = None
    if v6_path.exists():
        try:
            v6_text = v6_path.read_text(encoding='utf-8')
        except OSError as error:
            return False, f'cannot read {v6_path}: {error}'
    return parse_linux_proc_net(dev_text, route_text, v6_text)


def check_loopback_bind():
    """Verify loopback (`127.0.0.1`) is usable in the current network namespace."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind(('127.0.0.1', 0))
        return True, f'loopback bind ok ({sock.getsockname()[0]}:{sock.getsockname()[1]})'
    except OSError as error:
        return False, f'loopback bind failed: {error}'
    finally:
        sock.close()


def _bring_up_loopback_ioctl():
    """Bring up `lo` in-process via ioctl while pre-exec CAP_NET_ADMIN is still held."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    try:
        ifreq = struct.pack('16sH14x', b'lo', 0)
        current = fcntl.ioctl(sock.fileno(), _SIOCGIFFLAGS, ifreq)
        flags = struct.unpack('16sH14x', current)[1]
        updated = struct.pack('16sH14x', b'lo', flags | _IFF_UP | _IFF_RUNNING)
        fcntl.ioctl(sock.fileno(), _SIOCSIFFLAGS, updated)
    except OSError as error:
        raise OfflineIsolationError(f'failed to bring up lo via ioctl: {error}') from error
    finally:
        sock.close()


def bring_up_loopback_linux(which=shutil.which):
    """Bring up `lo` inside a freshly created Linux network namespace."""
    ip_bin = which('ip')
    if ip_bin:
        result = subprocess.run([ip_bin, 'link', 'set', 'lo', 'up'],
                                capture_output=True, text=True, timeout=10)
        if result.returncode != 0:
            raise OfflineIsolationError(
                f'ip link set lo up failed (exit {result.returncode}): {result.stderr.strip()}')
        return
    _bring_up_loopback_ioctl()


def enter_linux_offline_netns():
    """Enter an isolated loopback-only Linux network namespace without elevating to UID 0.

    Maps the caller's real UID/GID identically (`<uid> <uid> 1`, `<gid> <gid> 1`) inside a
    fresh user + network namespace and brings up `lo` via ioctl BEFORE `execvpe()` so the
    kernel automatically drops all capabilities across exec and preserves non-root UID and
    filesystem permission-denial (`EACCES`) semantics for wrapped test suites.
    """
    uid = os.getuid()
    gid = os.getgid()
    libc = ctypes.CDLL(None, use_errno=True)

    used_userns = False
    if uid == 0:
        # Already real root: prefer CLONE_NEWNET alone so host UID mappings stay intact.
        if libc.unshare(_CLONE_NEWNET) != 0:
            err = ctypes.get_errno()
            if err in (errno.EPERM, errno.EACCES):
                if libc.unshare(_CLONE_NEWUSER | _CLONE_NEWNET) != 0:
                    err2 = ctypes.get_errno()
                    raise OfflineIsolationError(
                        f'unshare(CLONE_NEWUSER|CLONE_NEWNET) failed: {os.strerror(err2)}'
                    )
                used_userns = True
            else:
                raise OfflineIsolationError(f'unshare(CLONE_NEWNET) failed: {os.strerror(err)}')
    else:
        if libc.unshare(_CLONE_NEWUSER | _CLONE_NEWNET) != 0:
            err = ctypes.get_errno()
            raise OfflineIsolationError(
                f'unshare(CLONE_NEWUSER|CLONE_NEWNET) failed: {os.strerror(err)}'
            )
        used_userns = True

    if used_userns:
        try:
            Path('/proc/self/setgroups').write_bytes(b'deny')
        except FileNotFoundError:
            pass
        except OSError as error:
            raise OfflineIsolationError(f'failed writing /proc/self/setgroups: {error}') from error
        try:
            Path('/proc/self/uid_map').write_bytes(f'{uid} {uid} 1\n'.encode('ascii'))
            Path('/proc/self/gid_map').write_bytes(f'{gid} {gid} 1\n'.encode('ascii'))
        except OSError as error:
            raise OfflineIsolationError(
                f'failed writing identity uid/gid map in user namespace: {error}'
            ) from error

    _bring_up_loopback_ioctl()
    isolated, detail = is_linux_loopback_only_netns()
    if not isolated:
        raise OfflineIsolationError(f'network namespace isolation check failed after unshare: {detail}')


def probe_unshare(_unshare_bin=None):
    """Probe whether non-root `CLONE_NEWUSER | CLONE_NEWNET` isolation works on this host."""
    probe_cmd = ['/usr/bin/true'] if Path('/usr/bin/true').is_file() else [sys.executable, '-c', 'pass']
    try:
        result = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), '--_exec-in-netns', '--', *probe_cmd],
            capture_output=True, text=True, timeout=10,
        )
    except OSError as error:
        return False, str(error)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or f'exit {result.returncode}'
        return False, detail
    return True, 'ok'


def probe_sandbox_exec(sandbox_bin):
    """Probe whether macOS `sandbox-exec` accepts the offline SBPL profile."""
    probe_cmd = ['/usr/bin/true'] if Path('/usr/bin/true').is_file() else [sys.executable, '-c', 'pass']
    try:
        result = subprocess.run([sandbox_bin, '-p', MACOS_SBPL_PROFILE, '--', *probe_cmd],
                                capture_output=True, text=True, timeout=10)
    except OSError as error:
        return False, str(error)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or f'exit {result.returncode}'
        return False, detail
    return True, 'ok'


def resolve_isolation(command, *, platform=None, which=shutil.which, proc_net=Path('/proc/net'),
                      probe_unshare_fn=None, probe_sandbox_fn=None):
    """Resolve the OS-level offline isolation wrapper for `command`, failing closed if unavailable."""
    if (not command or not isinstance(command[0], str) or not command[0]
            or not all(isinstance(arg, str) for arg in command)):
        raise OfflineIsolationError('offline-isolation requires a non-empty command')
    plat = platform or sys.platform
    env = {'AF_SELF_OFFLINE': '1', 'AF_OFFLINE_ISOLATION': '1'}

    if plat.startswith('linux'):
        isolated, netns_detail = is_linux_loopback_only_netns(proc_net)
        if isolated:
            return {
                'backend': 'linux-existing-loopback-netns',
                'platform': 'linux',
                'argv': list(command),
                'env': env,
                'detail': netns_detail,
            }
        probe = probe_unshare_fn or probe_unshare
        ok, probe_detail = probe(which('unshare') or 'libc.unshare')
        if not ok:
            raise OfflineIsolationError(
                f'offline isolation unavailable on Linux: unshare(CLONE_NEWUSER|CLONE_NEWNET) failed ({probe_detail}) '
                f'and {netns_detail}; enable unprivileged user namespaces or execute inside a '
                'Docker --network=none container')
        wrapped = [sys.executable, str(SCRIPT_PATH), '--_exec-in-netns', '--', *command]
        return {
            'backend': 'linux-unshare',
            'platform': 'linux',
            'argv': wrapped,
            'env': env,
            'detail': 'isolated via non-root CLONE_NEWUSER|CLONE_NEWNET with loopback enabled',
        }

    if plat == 'darwin':
        sandbox_bin = which('sandbox-exec')
        if not sandbox_bin and Path('/usr/bin/sandbox-exec').is_file():
            sandbox_bin = '/usr/bin/sandbox-exec'
        if not sandbox_bin:
            raise OfflineIsolationError(
                'offline isolation unavailable on macOS: /usr/bin/sandbox-exec not found')
        probe = probe_sandbox_fn or probe_sandbox_exec
        ok, probe_detail = probe(sandbox_bin)
        if not ok:
            raise OfflineIsolationError(
                f'offline isolation unavailable on macOS: sandbox-exec probe failed ({probe_detail})')
        return {
            'backend': 'darwin-sandbox-exec',
            'platform': 'darwin',
            'argv': [sandbox_bin, '-p', MACOS_SBPL_PROFILE, '--', *command],
            'env': env,
            'detail': 'isolated via macOS sandbox-exec outbound deny profile',
        }

    raise OfflineIsolationError(
        f'offline isolation unsupported on platform {plat!r}; Linux or macOS is required')


def run_isolated(command, **kwargs):
    """Execute `command` under OS-level offline isolation and return its exit code."""
    plan = resolve_isolation(command, **kwargs)
    env = dict(os.environ)
    env.update(plan['env'])
    result = subprocess.run(plan['argv'], env=env)
    return result.returncode if result.returncode >= 0 else 128 - result.returncode


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--check', action='store_true',
                      help='verify OS-level offline isolation works on this host and print JSON')
    mode.add_argument('--print-command', action='store_true',
                      help='print the resolved wrapped command as JSON without running it')
    mode.add_argument('--_exec-in-netns', action='store_true', help=argparse.SUPPRESS)
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    command = args.command[1:] if args.command[:1] == ['--'] else args.command

    try:
        if args._exec_in_netns:
            if not command:
                raise OfflineIsolationError('missing command for --_exec-in-netns')
            enter_linux_offline_netns()
            env = dict(os.environ, AF_SELF_OFFLINE='1', AF_OFFLINE_ISOLATION='1')
            os.execvpe(command[0], command, env)

        if args.check:
            if command:
                raise OfflineIsolationError('--check does not accept a command')
            loopback_probe = [
                sys.executable, '-c',
                'import socket; s = socket.socket(socket.AF_INET, socket.SOCK_STREAM); '
                's.bind(("127.0.0.1", 0)); s.close()',
            ]
            plan = resolve_isolation(loopback_probe)
            if plan['backend'] == 'linux-existing-loopback-netns':
                lo_ok, lo_detail = check_loopback_bind()
                if not lo_ok:
                    raise OfflineIsolationError(lo_detail)
            else:
                env = dict(os.environ)
                env.update(plan['env'])
                probe_res = subprocess.run(plan['argv'], env=env, capture_output=True, text=True,
                                           timeout=10)
                if probe_res.returncode != 0:
                    detail = (probe_res.stderr.strip() or probe_res.stdout.strip()
                              or f'exit {probe_res.returncode}')
                    raise OfflineIsolationError(f'loopback probe failed under {plan["backend"]}: {detail}')
            print(json.dumps({
                'ok': True,
                'backend': plan['backend'],
                'platform': plan['platform'],
                'detail': plan['detail'],
            }, sort_keys=True))
            return 0

        if args.print_command:
            plan = resolve_isolation(command)
            print(json.dumps(plan, sort_keys=True))
            return 0

        return run_isolated(command)
    except OfflineIsolationError as error:
        print(f'offline-isolation: {error}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
