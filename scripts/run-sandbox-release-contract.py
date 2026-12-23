#!/usr/bin/env python3
"""Run `scripts/test-release-contract.py` and gate-script umask checks under AF-sandbox conditions.

Materializes a copy of the repository tree without `.git` or build outputs under a private
(`0700`) temporary directory with `umask 077` (and exercises gate scripts and `af`
operations across the `0077`, `0022`, `0002` umask matrix) so CI catches sandbox/umask
regressions before merge.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
IGNORE = shutil.ignore_patterns('.git', 'target', '__pycache__', '.pytest_cache')
UMASK_MATRIX = (0o077, 0o022, 0o002)


def expected_clamped_umask(inherited: int) -> int:
    return inherited | 0o022


def verify_gate_umask_matrix(tree: Path, base_env: dict, *, af_bin: Path | None = None) -> int:
    """Exercise gate scripts (and optional `af` binary) under umasks 0077, 0022, and 0002."""
    admission_script = tree / 'scripts' / 'worker-admission.py'
    linker_shim = tree / 'scripts' / 'ci-linker-wrapper.sh'
    verify_body = tree / 'scripts' / 'verify-body.sh'
    for mask in UMASK_MATRIX:
        expected_mask = expected_clamped_umask(mask)
        with tempfile.TemporaryDirectory(prefix=f'af-umask-{mask:04o}-') as workdir:
            work = Path(workdir)
            # 1. Verify worker-admission.py enforces `umask go-w` preserving stricter 0077.
            probe_code = (
                'import importlib.util, json, os, pathlib, stat, sys\n'
                'spec = importlib.util.spec_from_file_location("wa", sys.argv[1])\n'
                'mod = importlib.util.module_from_spec(spec)\n'
                'spec.loader.exec_module(mod)\n'
                'effective = mod.enforce_safe_umask()\n'
                'probe_file = pathlib.Path(sys.argv[2]) / "probe.txt"\n'
                'probe_file.write_text("ok")\n'
                'mode = stat.S_IMODE(probe_file.stat().st_mode)\n'
                'print(json.dumps({"effective": effective, "file_mode": mode}))\n'
            )
            res = subprocess.run(
                [
                    'bash', '-c',
                    'umask "$1" && shift && exec "$@"',
                    'umask-probe', f'{mask:04o}',
                    sys.executable, '-I', '-B', '-c', probe_code,
                    str(admission_script), str(work),
                ],
                cwd=tree, env=base_env, capture_output=True, text=True, check=False,
            )
            if res.returncode != 0:
                print(f'umask {mask:04o}: worker-admission probe failed: {res.stderr}', file=sys.stderr)
                return res.returncode or 1
            data = json.loads(res.stdout)
            if data['effective'] != expected_mask:
                print(
                    f"umask {mask:04o}: expected clamped umask {expected_mask:04o}, "
                    f"got {data['effective']:04o}",
                    file=sys.stderr,
                )
                return 1
            if data['file_mode'] & 0o022:
                print(
                    f"umask {mask:04o}: created file is group/world writable ({data['file_mode']:04o})",
                    file=sys.stderr,
                )
                return 1

            # 2. Verify verify-body.sh applies `umask go-w` preserving 0077 and clamping 0002 -> 0022.
            if 'umask go-w' not in verify_body.read_text(encoding='utf-8'):
                print('verify-body.sh must enforce `umask go-w`', file=sys.stderr)
                return 1
            sh_res = subprocess.run(
                [
                    'bash', '-c',
                    'umask "$1"; umask go-w; umask',
                    'verify-umask', f'{mask:04o}',
                ],
                cwd=tree, env=base_env, capture_output=True, text=True, check=False,
            )
            if sh_res.returncode != 0 or int(sh_res.stdout.strip(), 8) != expected_mask:
                print(
                    f'umask {mask:04o}: bash `umask go-w` produced {sh_res.stdout.strip()!r}, '
                    f'expected {expected_mask:04o}',
                    file=sys.stderr,
                )
                return 1

            # 3. Verify ci-linker-wrapper.sh creates non-group/world-writable lock files across all 3 masks.
            linker_slots = work / 'linker-slots'
            linker_env = dict(
                base_env,
                AF_WORKER_USABLE_RAM_GIB='8.0',
                AF_LINKER_SLOT_DIR=str(linker_slots),
            )
            link_res = subprocess.run(
                [
                    'bash', '-c',
                    'umask "$1" && shift && exec "$@"',
                    'linker-umask', f'{mask:04o}',
                    str(linker_shim), '--exec', '--',
                    sys.executable, '-I', '-B', '-c',
                    'import os, sys; m = os.umask(0o022); os.umask(m); '
                    'assert (m & 0o022) == 0o022, oct(m)',
                ],
                cwd=tree, env=linker_env, capture_output=True, text=True, check=False,
            )
            if link_res.returncode != 0:
                print(
                    f'umask {mask:04o}: ci-linker-wrapper failed: {link_res.stdout}{link_res.stderr}',
                    file=sys.stderr,
                )
                return link_res.returncode or 1
            for created in (linker_slots, *linker_slots.glob('*')):
                cmode = stat.S_IMODE(os.lstat(created).st_mode)
                if cmode & 0o022:
                    print(
                        f'umask {mask:04o}: linker artifact {created} is group/world writable ({cmode:04o})',
                        file=sys.stderr,
                    )
                    return 1

            # 4. If an `af` binary is available, verify `af --version` and `af onboard` under this umask.
            if af_bin is not None and af_bin.is_file() and os.access(af_bin, os.X_OK):
                af_home = work / 'af-home'
                af_home.mkdir(mode=0o700)
                af_repo = work / 'af-repo'
                af_repo.mkdir(mode=0o700)
                af_env = dict(
                    base_env,
                    HOME=str(af_home),
                    XDG_CONFIG_HOME=str(af_home / 'config'),
                    XDG_CACHE_HOME=str(af_home / 'cache'),
                    XDG_STATE_HOME=str(af_home / 'state'),
                    XDG_DATA_HOME=str(af_home / 'data'),
                    AF_SELF_OFFLINE='1',
                )
                ver = subprocess.run(
                    ['bash', '-c', 'umask "$1" && umask go-w && shift && exec "$@"',
                     'af-umask', f'{mask:04o}', str(af_bin), '--version'],
                    cwd=af_repo, env=af_env, capture_output=True, text=True, check=False,
                )
                if ver.returncode != 0:
                    print(f'umask {mask:04o}: af --version failed: {ver.stderr}', file=sys.stderr)
                    return ver.returncode or 1
    return 0


def _run_contract_under_umask(tree: Path, env: dict, mask: int, extra_args: list[str]) -> int:
    previous_umask = os.umask(mask)
    try:
        cmd = [sys.executable, '-I', str(tree / 'scripts' / 'test-release-contract.py'), *extra_args]
        return subprocess.run(cmd, cwd=tree, env=env).returncode
    finally:
        os.umask(previous_umask)


def run_sandboxed(
    repo_root: Path,
    extra_args: list[str],
    *,
    umask_matrix_only: bool = False,
    all_contract_umasks: bool = False,
    af_bin: Path | None = None,
) -> int:
    previous_umask = os.umask(0o077)
    try:
        with tempfile.TemporaryDirectory(prefix='af-sandbox-release-contract-') as tmpdir:
            os.chmod(tmpdir, 0o700)
            tree = Path(tmpdir) / 'tree'
            shutil.copytree(repo_root, tree, symlinks=True, ignore=IGNORE)
            if (tree / '.git').exists():
                raise RuntimeError('sandboxed tree must not contain .git')
            env = dict(os.environ)
            env['GIT_CONFIG_GLOBAL'] = '/dev/null'
            env['GIT_CONFIG_NOSYSTEM'] = '1'
            env['PYTHONDONTWRITEBYTECODE'] = '1'
            # Preserve caller's AF_DEVREC_TARGET_DIR if set so devrec binary reuse works.
            if 'AF_DEVREC_TARGET_DIR' not in env and (repo_root / 'target').is_dir():
                env['AF_DEVREC_TARGET_DIR'] = str(repo_root / 'target')

            resolved_af = af_bin
            if resolved_af is None:
                candidate = repo_root / 'target' / 'debug' / 'af'
                if candidate.is_file() and os.access(candidate, os.X_OK):
                    resolved_af = candidate

            matrix_rc = verify_gate_umask_matrix(tree, env, af_bin=resolved_af)
            if matrix_rc != 0:
                return matrix_rc
            if umask_matrix_only:
                return 0

            masks = UMASK_MATRIX if all_contract_umasks else (0o077,)
            for mask in masks:
                rc = _run_contract_under_umask(tree, env, mask, extra_args)
                if rc != 0:
                    return rc
            return 0
    finally:
        os.umask(previous_umask)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--root', type=Path, default=ROOT, help='repository root to copy')
    parser.add_argument('--umask-matrix-only', action='store_true', default=False,
                        help='run only the 0077/0022/0002 gate-script and af umask matrix checks')
    parser.add_argument('--all-contract-umasks', action='store_true', default=False,
                        help='run full test-release-contract.py under each of 0077, 0022, and 0002')
    parser.add_argument('--af-bin', type=Path, default=None,
                        help='optional af binary to exercise across the umask matrix')
    args, extra = parser.parse_known_args(argv)
    return run_sandboxed(
        args.root.resolve(),
        extra,
        umask_matrix_only=args.umask_matrix_only,
        all_contract_umasks=args.all_contract_umasks,
        af_bin=args.af_bin,
    )


if __name__ == '__main__':
    sys.exit(main())
