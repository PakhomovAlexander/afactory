#!/usr/bin/env python3
"""Fail-closed scope classifier for `.github/workflows/afl-native-reference.yml`."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

sys.dont_write_bytecode = True

SHA_PATTERN = re.compile(r'^[0-9a-f]{40}$')
AFL_PATH_PREFIXES = (
    '.cargo/',
    'crates/af-connector/',
    'crates/af-extension/',
    'crates/af-process/',
    'crates/af-redact/',
    'crates/afl-',
    'crates/af/src/lang/',
    'docs/design/afl-v1/',
)
AFL_EXACT_PATHS = frozenset({
    '.cargo',
    'scripts/issue-sync-ref.py',
    'scripts/test-issue-sync-ref.py',
    'scripts/afl-reference-scope.py',
    '.github/workflows/afl-native-reference.yml',
    '.github/workflows/ci.yml',
    'Cargo.toml',
    'Cargo.lock',
    'crates/af/src/lang.rs',
    'rust-toolchain',
    'rust-toolchain.toml',
})
_AFL_PATH_PREFIXES_LOWER = tuple(prefix.lower() for prefix in AFL_PATH_PREFIXES)
_AFL_EXACT_PATHS_LOWER = frozenset(path.lower() for path in AFL_EXACT_PATHS)
PIN_ONLY_EXACT = frozenset({'.af/af.lock'})
PIN_CHECKSUM_PATTERN = re.compile(
    r'^\.af/release-checksums/v[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?/(?:SHA256SUMS|SHA256SUMS\.minisig)$'
)


def is_afl_path(path):
    lowered = path.lower()
    return (
        path in AFL_EXACT_PATHS
        or lowered in _AFL_EXACT_PATHS_LOWER
        or any(path.startswith(prefix) for prefix in AFL_PATH_PREFIXES)
        or any(lowered.startswith(prefix) for prefix in _AFL_PATH_PREFIXES_LOWER)
    )


def _is_pin_path(path):
    return path in PIN_ONLY_EXACT or bool(PIN_CHECKSUM_PATTERN.fullmatch(path))


def _git_env():
    return {
        **os.environ,
        'GIT_NO_REPLACE_OBJECTS': '1',
        'GIT_NO_LAZY_FETCH': '1',
        'GIT_ALLOW_PROTOCOL': '',
    }


def _resolve_diff_range(repo_root, base_sha, head_sha):
    """Resolve exact PR diff range without false positives when main advances.

    On GitHub Actions `pull_request` checkouts (`fetch-depth: 2`), HEAD is the
    synthesized merge commit `refs/pull/<N>/merge` whose parents are `(main, head_sha)`.
    Comparing `HEAD^1` to `HEAD` works with depth 2 and reflects only the PR's changes.
    Otherwise, prefer `merge-base(base_sha, head_sha)..head_sha` when available.
    """
    env = _git_env()
    parents_proc = subprocess.run(
        ['git', 'rev-list', '--parents', '-n', '1', 'HEAD'],
        cwd=repo_root, capture_output=True, text=True, timeout=30, env=env,
    )
    if parents_proc.returncode == 0:
        tokens = parents_proc.stdout.strip().split()
        if len(tokens) == 3 and tokens[2] == head_sha:
            return tokens[1], tokens[0]

    mb_proc = subprocess.run(
        ['git', 'merge-base', base_sha, head_sha],
        cwd=repo_root, capture_output=True, text=True, timeout=30, env=env,
    )
    if mb_proc.returncode == 0:
        mb = mb_proc.stdout.strip()
        if SHA_PATTERN.fullmatch(mb):
            return mb, head_sha
    return base_sha, head_sha


def diff_entries(repo_root, base_sha, head_sha):
    """Return [(old_mode, new_mode, status, path), ...] from `git diff --raw --no-renames -z`."""
    if not SHA_PATTERN.fullmatch(base_sha or '') or not SHA_PATTERN.fullmatch(head_sha or ''):
        raise ValueError('missing or invalid base/head commit SHA')
    left_sha, right_sha = _resolve_diff_range(repo_root, base_sha, head_sha)
    result = subprocess.run(
        ['git', 'diff', '--raw', '--no-renames', '-z', left_sha, right_sha],
        cwd=repo_root, capture_output=True, check=True, timeout=30,
        env=_git_env(),
    )
    tokens = result.stdout.split(b'\0')
    entries = []
    index = 0
    while index < len(tokens) and tokens[index]:
        header = tokens[index].decode('utf-8')
        if not header.startswith(':') or index + 1 >= len(tokens):
            raise ValueError('malformed raw git diff header')
        parts = header[1:].split()
        if len(parts) < 5:
            raise ValueError('incomplete raw git diff header')
        old_mode, new_mode = parts[0], parts[1]
        status = parts[4]
        path = tokens[index + 1].decode('utf-8')
        entries.append((old_mode, new_mode, status, path))
        index += 2
    return entries


def classify_scope(*, event_name, head_ref='', base_sha='', head_sha='',
                   repo_root=None, entries=None):
    """Decide whether `afl-native-reference.yml` must run; fails closed on diff error."""
    if event_name == 'merge_group':
        return {'run': True, 'reason': 'merge_group', 'matched_paths': []}
    if event_name != 'pull_request':
        return {'run': True, 'reason': 'unsupported_event_fail_closed', 'matched_paths': []}

    if entries is None:
        root = Path(repo_root) if repo_root is not None else Path.cwd()
        try:
            entries = diff_entries(root, base_sha, head_sha)
        except (ValueError, OSError, subprocess.SubprocessError):
            return {'run': True, 'reason': 'diff_unavailable_fail_closed', 'matched_paths': []}

    paths = [path for _, _, _, path in entries]
    matched = sorted({path for path in paths if is_afl_path(path)})
    if matched:
        return {'run': True, 'reason': 'afl_paths_changed', 'matched_paths': matched}

    if head_ref.startswith('release/pin-'):
        pin_only = bool(entries) and all(
            _is_pin_path(path) and new_mode in ('100644', '000000') and old_mode in ('100644', '000000')
            for old_mode, new_mode, _, path in entries
        )
        if pin_only:
            return {'run': False, 'reason': 'pin_only_pr', 'matched_paths': []}
        return {'run': True, 'reason': 'mixed_release_pin_pr', 'matched_paths': []}

    if head_ref.startswith('release/'):
        return {'run': True, 'reason': 'release_pr', 'matched_paths': []}

    return {'run': False, 'reason': 'no_afl_paths_changed', 'matched_paths': []}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--event-name', default='')
    parser.add_argument('--head-ref', default='')
    parser.add_argument('--base-sha', default='')
    parser.add_argument('--head-sha', default='')
    parser.add_argument('--repo', type=Path, default=Path('.'))
    parser.add_argument('--github-output', type=Path, default=None)
    args = parser.parse_args()

    decision = classify_scope(
        event_name=args.event_name,
        head_ref=args.head_ref,
        base_sha=args.base_sha,
        head_sha=args.head_sha,
        repo_root=args.repo,
    )
    if args.github_output is not None:
        with args.github_output.open('a', encoding='utf-8') as out:
            out.write('run=' + ('true' if decision['run'] else 'false') + '\n')
            out.write('reason=' + decision['reason'] + '\n')
    else:
        print(json.dumps(decision, sort_keys=True))


if __name__ == '__main__':
    main()
