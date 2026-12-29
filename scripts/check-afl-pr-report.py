#!/usr/bin/env python3
"""Verify signed AFL publication evidence using GitHub metadata and the checked-out base."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

PUBLICATION = 'af-publication/'
# The Rust verifier owns the wire format. Match the comment boundary here to
# pass it the original bytes, leaving the independently checked AF blocks out.
MARKER = '<!-- afl-run-report@1'
AF_BLOCKS = {
    '<!-- af-task-report:v1 -->': '<!-- /af-task-report -->',
    '<!-- af-pr-lines:v1 -->': '<!-- /af-pr-lines -->',
    '<!-- af-pr-quarantine:v1 -->': '<!-- /af-pr-quarantine -->',
}
POLICY = '.af/afl-pr-report'
INPUTS = {
    'source': 'workflow.afl',
    'ir': 'workflow.ir.json',
    'trust': 'trust.toml',
    'trust-anchor': 'trust-anchor.json',
    'revoked': 'revoked.json',
    'publisher-key': 'publisher.pub',
}
MAX_BYTES = 4 * 1024 * 1024


class Refused(Exception):
    pass


def signed_body(body):
    if body.count(MARKER) != 1:
        raise Refused('expected one signed AFL envelope')
    marker = body.index(MARKER)
    end = body.find(' -->\n', marker)
    if end == -1:
        raise Refused('expected a complete signed AFL envelope')

    # What and Why prose can follow the signed envelope before the native report blocks.
    # The native checker validates visible prose and block contents and handles refresh.
    end += len(' -->\n')
    lines = body[end:].splitlines()
    start = next((i for i, line in enumerate(lines) if line.strip()), len(lines))
    if start < len(lines) and lines[start] == '## What':
        first_block = next((i for i, line in enumerate(lines) if line in AF_BLOCKS), len(lines))
        headings = [line for line in lines[start:first_block] if re.match(r'^#{1,2}[ \t]', line)]
        if headings != ['## What', '## Why']:
            raise Refused('expected What and Why sections after the signed AFL report')
        lines = lines[first_block:]
    closing = None
    seen = set()
    for line in lines:
        if closing:
            if line == closing:
                closing = None
        elif line in AF_BLOCKS and line not in seen:
            closing = AF_BLOCKS[line]
            seen.add(line)
        elif line.strip():
            raise Refused('unexpected text after the signed AFL report')
    if closing:
        raise Refused('incomplete native report block after the signed AFL report')
    return body[:end]


def base_input(repo, base, name, *, optional=False):
    path = f'{POLICY}/{name}'
    entry = subprocess.check_output(
        ['git', '-C', repo, 'ls-tree', base, '--', path])
    if not entry and optional:
        return None
    if not entry.startswith((b'100644 blob ', b'100755 blob ')):
        raise Refused(f'trusted setup requires a regular base file {path}')
    with subprocess.Popen(
        ['git', '-C', repo, 'cat-file', 'blob', f'{base}:{path}'],
        stdout=subprocess.PIPE,
    ) as git:
        data = git.stdout.read(MAX_BYTES + 1)
        if len(data) > MAX_BYTES:
            git.kill()
            raise Refused(f'trusted base file exceeds the input limit: {path}')
        if git.wait() != 0:
            raise Refused(f'could not read trusted base file {path}')
    return data


def repository_of(side):
    return (side.get('repo') or {}).get('full_name')


def check(args):
    pull = json.loads(args.event.read_bytes())['pull_request']
    event_claim = MARKER in (pull['body'] or '')
    if args.live:
        live = json.loads(args.live.read_bytes())
        if live['number'] != pull['number'] or any(
            (live[side]['sha'], live[side]['ref'], repository_of(live[side]))
            != (pull[side]['sha'], pull[side]['ref'], repository_of(pull[side]))
            for side in ('base', 'head')
        ):
            raise Refused('the pull request commits or refs changed since this event')
        pull = live
    base, head = pull['base'], pull['head']
    repository = base['repo']['full_name']
    if repository != args.repository:
        raise Refused('event repository differs from the hosting repository')
    for oid in (base['sha'], head['sha']):
        if not re.fullmatch(r'[a-f0-9]{40}', oid):
            raise Refused('GitHub did not supply full commit identities')
    checkout = subprocess.check_output(['git', '-C', args.repo, 'rev-parse', 'HEAD'])
    if checkout != (base['sha'] + '\n').encode():
        raise Refused('the checkout must be the event base commit')

    same_repo = repository_of(head) == repository
    publication_branch = same_repo and head['ref'].startswith(PUBLICATION)
    publisher = base_input(args.repo, base['sha'], 'publisher-login', optional=True)
    publisher = publisher.decode('ascii').strip() if publisher is not None else None
    if publisher is not None and not re.fullmatch(r'[A-Za-z0-9_-]+(?:\[bot\])?', publisher):
        raise Refused('trusted setup has an invalid publisher login')
    mode_raw = base_input(args.repo, base['sha'], 'publisher-mode', optional=True)
    publisher_mode = mode_raw.decode('ascii').strip() if mode_raw is not None else 'dedicated'
    if publisher_mode not in ('dedicated', 'shared-maintainer'):
        raise Refused('trusted setup has an invalid publisher mode')
    author = (pull.get('user') or {}).get('login') or ''
    body = pull['body'] or ''
    author_requires_afl = (
        publisher_mode == 'dedicated'
        and bool(publisher)
        and author.casefold() == publisher.casefold()
    )
    if not (publication_branch or author_requires_afl or event_claim or MARKER in body):
        print('AFL run report: not required for this pull request')
        return False

    if not publisher:
        raise Refused('AFL evidence required but the trusted base setup is missing')
    if not publication_branch or author != publisher:
        raise Refused('AFL evidence requires the configured publisher and a base-repository publication ref')
    body = signed_body(body)
    if args.classify:
        print('AFL run report: signed evidence required')
        return True

    pin = base_input(args.repo, base['sha'], 'pin-digest').decode('ascii').strip()
    if not re.fullmatch(r'sha256:[a-f0-9]{64}', pin):
        raise Refused('trusted setup has an invalid Pin digest')
    with tempfile.TemporaryDirectory(prefix='afl-pr-report-') as directory:
        scratch = Path(directory)
        report = scratch / 'body.md'
        report.write_bytes(body.encode('utf-8'))
        command = [
            args.af.resolve(), 'lang', 'run-report', 'verify', report,
            '--repo', args.repo.resolve(), '--repository', repository,
            '--base-branch', base['ref'], '--base-sha', base['sha'],
            '--head-sha', head['sha'], '--head-ref', f"refs/heads/{head['ref']}",
            '--publisher-login', publisher, '--pin-digest', pin,
        ]
        for option, name in INPUTS.items():
            path = scratch / name
            path.write_bytes(base_input(args.repo, base['sha'], name))
            command.extend([f'--{option}', path])
        # The verifier reads only files and Git objects. Keep hosted credentials
        # out of its environment even if the caller has them.
        env = {'PATH': os.defpath}
        if subprocess.run(command, env=env).returncode:
            raise Refused('signed AFL envelope did not verify against the base policy and PR')
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--event', type=Path, required=True)
    parser.add_argument('--repo', type=Path, default=Path('.'))
    parser.add_argument('--repository', required=True)
    parser.add_argument('--live', type=Path, help='current pull request from the hosting API')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--classify', type=Path, metavar='GITHUB_OUTPUT')
    mode.add_argument('--af', type=Path)
    parser.add_argument('--verdict', type=Path, metavar='GITHUB_OUTPUT',
                        help='record the live verification verdict after a successful check')
    args = parser.parse_args()
    if args.verdict and not (args.af and args.live):
        parser.error('--verdict requires --af and --live')
    try:
        required = check(args)
        if args.classify:
            with args.classify.open('a', encoding='utf-8') as output:
                output.write(f'required={str(required).lower()}\n')
        if args.verdict:
            with args.verdict.open('a', encoding='utf-8') as output:
                verdict = 'verified' if required else 'not-required'
                output.write(f'verdict={verdict}\n')
    except Refused as error:
        print(f'AFL run report: {error}', file=sys.stderr)
        return 1
    except (KeyError, TypeError, ValueError, OSError, subprocess.CalledProcessError):
        print('AFL run report: could not read the event, base policy or verifier', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
