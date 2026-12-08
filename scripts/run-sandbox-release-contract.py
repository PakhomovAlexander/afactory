#!/usr/bin/env python3
"""Run `scripts/test-release-contract.py` under AF-sandbox conditions (`umask 077`, no `.git`).

Materializes a copy of the repository tree without `.git` or build outputs under a private
(`0700`) temporary directory with `umask 077` so CI catches sandbox/umask regressions before merge.
"""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parent.parent
IGNORE = shutil.ignore_patterns('.git', 'target', '__pycache__', '.pytest_cache')


def run_sandboxed(repo_root: Path, extra_args: list[str]) -> int:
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
            # Preserve caller's AF_DEVREC_TARGET_DIR if set so devrec binary reuse works.
            if 'AF_DEVREC_TARGET_DIR' not in env and (repo_root / 'target').is_dir():
                env['AF_DEVREC_TARGET_DIR'] = str(repo_root / 'target')
            cmd = [sys.executable, '-I', str(tree / 'scripts' / 'test-release-contract.py'), *extra_args]
            return subprocess.run(cmd, cwd=tree, env=env).returncode
    finally:
        os.umask(previous_umask)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--root', type=Path, default=ROOT, help='repository root to copy')
    args, extra = parser.parse_known_args(argv)
    return run_sandboxed(args.root.resolve(), extra)


if __name__ == '__main__':
    sys.exit(main())
