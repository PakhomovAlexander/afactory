#!/usr/bin/env python3
"""Durable repository release controller. No model, installer, or product CLI calls."""
import argparse
import contextlib
import fcntl
import hashlib
import importlib.util
import io
import json
import os
import platform
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import time
import tempfile
import zipfile

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
SCHEMA = 'af.dev-release-run/4'
AUTHORIZATION = 'normal-release-pr-check-merge-and-signed-publication-v1'
DRIVER_DEADLINE = None

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_policy  # noqa: E402

_classes_spec = importlib.util.spec_from_file_location('release_test_classes', ROOT / 'scripts/test-classes.py')
test_classes = importlib.util.module_from_spec(_classes_spec)
_classes_spec.loader.exec_module(test_classes)

_observation_spec = importlib.util.spec_from_file_location(
    'release_observation', Path(__file__).resolve().with_name('release-observation.py'))
observation = importlib.util.module_from_spec(_observation_spec)
_observation_spec.loader.exec_module(observation)

ALLOWED = ('Cargo.toml', 'Cargo.lock', 'CHANGELOG.md', 'scripts/release-contract.json')
RELEASE_VERSION = re.compile(r'(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-rc\.([1-9][0-9]*))?')

RUN_REQUIRED = ('schema', 'plan', 'identity', 'authorization', 'created', 'updated',
                'receipts', 'stage', 'status')
RUN_OPTIONAL = ('candidate', 'candidate_tree', 'merged', 'commit_identities', 'published', 'pin', 'failure')
COMMIT_IDENTITY_FIELDS = (
    'pr_head_sha',
    'synthetic_merge_sha',
    'merge_group_sha',
    'landed_sha',
    'peeled_tag_sha',
)
MERGE_METHODS = ('squash', 'merge-queue', 'ff-only')
PLAN_FIELDS = ('repo', 'remote', 'source', 'version', 'branch', 'policy', 'profile',
               'executor', 'date', 'signing_readiness', 'main_policy')
STAGES = ('preflight', 'preparation', 'validation', 'branch', 'pr', 'checks', 'merge', 'publication')
RECEIPT_FIELDS = ('status', 'at', 'source', 'checks', 'planned_paths', 'paths', 'key',
                  'commit', 'url', 'number', 'next', 'checksums', 'features', 'commands',
                  'creation', 'merge_method', 'sha_preserved')


PIN_JOB_NAMES = frozenset({'pin the release in .af/af.lock', 'pin'})
SIGN_BUNDLE_JOB_NAMES = frozenset({'sign release bundle', 'sign-bundle'})
QUALIFY_AGGREGATE_JOB_NAMES = frozenset({'aggregate exact-payload qualification', 'qualify-aggregate'})
PUBLISH_JOB_NAMES = frozenset({'publish', 'sign and publish'})
CANONICAL_VERDICT_CHECK = 'ci / gate-verdict'
_SHARDED_CLASS_RE = re.compile(
    r'^validation / class ([a-z0-9_-]+) shard ([1-9][0-9]*)/([1-9][0-9]*) \((ubuntu-latest|macos-latest)\)$'
)
_UNSHARDED_CLASS_RE = re.compile(
    r'^validation / class ([a-z0-9_-]+) \((ubuntu-latest|macos-latest)\)$'
)
_VALIDATION_PLACEHOLDER_NAMES = frozenset({
    'validation / base',
    'validation / base-smoke',
    'validation / build-test-archive',
    'validation / classes',
    'validation / classes-sharded',
    'validation / check',
})


def _resolve_release_pr_validation_topology(observed_names, selected_classes, hosted):
    """Verify exact job roster for Linux-only (#1439), legacy/shadow, Linux-only-check, or split-base cutover."""
    hosted_names = {'validation / ' + job for job in hosted}
    linux_check = {'validation / check (ubuntu-latest)'}
    linux_base = {'validation / base (ubuntu-latest)'}
    linux_classes = {'validation / class %s (ubuntu-latest)' % c for c in selected_classes}
    linux_only_unsharded = (
        {'validation / resolve', 'validation / lint'}
        | linux_base | linux_check | linux_classes | hosted_names
    )
    if observed_names == linux_only_unsharded:
        upstream_of_gates = tuple(sorted({'validation / resolve'} | linux_base | linux_classes | hosted_names))
        causal_dependencies = {
            name: ('validation / resolve',)
            for name in linux_base | linux_classes | hosted_names
        }
        for name in {'validation / lint'} | linux_check:
            causal_dependencies[name] = upstream_of_gates
        placeholder_expansions = {
            'validation / base': linux_base,
            'validation / classes': linux_classes,
            'validation / check': linux_check,
        }
        return observed_names, causal_dependencies, placeholder_expansions

    expected_pairs = {(os_name, c) for os_name in ('ubuntu-latest', 'macos-latest') for c in selected_classes}
    unsharded_classes = {'validation / class %s (%s)' % (c, os_name) for os_name, c in expected_pairs}
    base_jobs = {
        'validation / base (ubuntu-latest)',
        'validation / base (macos-latest)',
    }
    legacy_checks = {
        'validation / check (ubuntu-latest)',
        'validation / check (macos-latest)',
    }
    legacy = {'validation / resolve', 'validation / lint'} | base_jobs | legacy_checks | unsharded_classes | hosted_names
    linux_only_check = legacy - {'validation / check (macos-latest)'}
    if observed_names == legacy or observed_names == linux_only_check:
        check_jobs = legacy_checks if observed_names == legacy else linux_check
        upstream_of_gates = tuple(sorted({'validation / resolve'} | base_jobs | unsharded_classes | hosted_names))
        causal_dependencies = {
            name: ('validation / resolve',)
            for name in base_jobs | unsharded_classes | hosted_names
        }
        for name in {'validation / lint'} | check_jobs:
            causal_dependencies[name] = upstream_of_gates
        placeholder_expansions = {
            'validation / base': base_jobs,
            'validation / classes': unsharded_classes,
            'validation / check': check_jobs,
        }
        return observed_names, causal_dependencies, placeholder_expansions

    base_lint_jobs = {'validation / base-lint-policy (ubuntu-latest)'}
    macos_split_markers = {
        'validation / base-smoke (macos-latest)',
        'validation / build-test-archive (macos-latest)',
    }
    has_macos_split = bool(observed_names & macos_split_markers)
    split_oses = ('ubuntu-latest', 'macos-latest') if has_macos_split else ('ubuntu-latest',)
    expected_pairs = {(os_name, c) for os_name in split_oses for c in selected_classes}
    unsharded_classes = {'validation / class %s (%s)' % (c, os_name) for os_name, c in expected_pairs}
    base_smoke_jobs = {'validation / base-smoke (%s)' % os_name for os_name in split_oses}
    archive_jobs = {'validation / build-test-archive (%s)' % os_name for os_name in split_oses}
    split_base_fixed = (
        {'validation / resolve', 'validation / lint'}
        | linux_check
        | base_lint_jobs
        | base_smoke_jobs
        | archive_jobs
        | hosted_names
    )
    if not split_base_fixed <= observed_names:
        return None
    remainder = observed_names - split_base_fixed
    class_os_by_name = {}
    if remainder == unsharded_classes:
        for os_name, c in expected_pairs:
            class_os_by_name['validation / class %s (%s)' % (c, os_name)] = os_name
    else:
        sharded = {}
        unsharded_seen = set()
        for name in remainder:
            m = _SHARDED_CLASS_RE.fullmatch(name)
            if m:
                cls, shard_id, shard_count, os_name = m.group(1), int(m.group(2)), int(m.group(3)), m.group(4)
                pair = (os_name, cls)
                if pair not in expected_pairs or shard_id > shard_count:
                    return None
                entry = sharded.setdefault(pair, (shard_count, set()))
                if entry[0] != shard_count or shard_id in entry[1]:
                    return None
                entry[1].add(shard_id)
                class_os_by_name[name] = os_name
                continue
            u = _UNSHARDED_CLASS_RE.fullmatch(name)
            if u:
                pair = (u.group(2), u.group(1))
                if pair not in expected_pairs or pair in unsharded_seen:
                    return None
                unsharded_seen.add(pair)
                class_os_by_name[name] = u.group(2)
                continue
            return None
        if set(sharded) & unsharded_seen:
            return None
        if set(sharded) | unsharded_seen != expected_pairs:
            return None
        if not all(seen == set(range(1, count + 1)) for count, seen in sharded.values()):
            return None
    class_jobs = set(remainder)
    upstream_of_gates = tuple(sorted(
        {'validation / resolve'} | base_lint_jobs | archive_jobs | base_smoke_jobs | class_jobs | hosted_names
    ))
    causal_dependencies = {
        name: ('validation / resolve',)
        for name in base_lint_jobs | archive_jobs | hosted_names
    }
    for os_name in split_oses:
        causal_dependencies['validation / base-smoke (%s)' % os_name] = (
            'validation / resolve',
            'validation / build-test-archive (%s)' % os_name,
        )
    for name, os_name in class_os_by_name.items():
        causal_dependencies[name] = (
            'validation / resolve',
            'validation / build-test-archive (%s)' % os_name,
        )
    for name in {'validation / lint'} | linux_check:
        causal_dependencies[name] = upstream_of_gates
    placeholder_expansions = {
        'validation / base-smoke': base_smoke_jobs,
        'validation / build-test-archive': archive_jobs,
        'validation / classes': class_jobs,
        'validation / classes-sharded': class_jobs,
        'validation / check': linux_check,
    }
    return observed_names, causal_dependencies, placeholder_expansions


def _matches_release_pr_validation_roster(observed_names, selected_classes, hosted):
    """Verify exact job roster for legacy/shadow, Linux-only-check, or split-base cutover."""
    return _resolve_release_pr_validation_topology(observed_names, selected_classes, hosted) is not None


def _required_verdict_mode(checks):
    names = {c.get('name') for c in checks if isinstance(c, dict) and c.get('name')}
    if CANONICAL_VERDICT_CHECK in names:
        return 'canonical' if names == {CANONICAL_VERDICT_CHECK} else 'shadow'
    return 'legacy'


def _is_qualify_job_name(name):
    text = str(name or '')
    return text in QUALIFY_AGGREGATE_JOB_NAMES or text.startswith(('qualify ', 'qualify-'))


def _publication_topology_passed(release_jobs, *, is_prerelease):
    """Accept legacy single-job publication or separated sign-bundle/qualify/publish topology."""
    separated = any(
        j.get('name') in SIGN_BUNDLE_JOB_NAMES
        or _is_qualify_job_name(j.get('name'))
        or j.get('name') == 'publish'
        for j in release_jobs
    )
    if not separated:
        return any(j.get('name') == 'sign and publish' and j.get('conclusion') == 'success'
                   for j in release_jobs)
    sign_ok = any(j.get('name') in SIGN_BUNDLE_JOB_NAMES and j.get('conclusion') == 'success'
                  for j in release_jobs)
    publish_ok = any(j.get('name') in PUBLISH_JOB_NAMES and j.get('conclusion') == 'success'
                     for j in release_jobs)
    if not is_prerelease:
        skipped_qualify = [
            j.get('name') for j in release_jobs
            if _is_qualify_job_name(j.get('name')) and j.get('conclusion') == 'skipped'
        ]
        if skipped_qualify:
            raise Refusal('release_workflow_failed: stable release cannot skip exact-payload qualification: '
                          + ', '.join(skipped_qualify))
        qualify_ok = any(j.get('name') in QUALIFY_AGGREGATE_JOB_NAMES and j.get('conclusion') == 'success'
                         for j in release_jobs)
        return bool(sign_ok and qualify_ok and publish_ok)
    return bool(sign_ok and publish_ok)


def canonical_workflow(path, expected):
    if not isinstance(path, str):
        return False
    canonical, separator, ref = path.partition('@')
    return canonical == expected and (not separator or bool(ref.strip()))


def state_schema():
    def receipt_schema(stage):
        fields = {
            key: {} for key in RECEIPT_FIELDS
            if key not in ('creation', 'merge_method', 'sha_preserved')
        }
        schema = {'type': 'object', 'additionalProperties': False,
                  'required': ['status', 'at'], 'properties': fields}
        if stage == 'branch':
            fields['creation'] = {'type': 'string', 'pattern': '^[0-9a-f]{64}$'}
            schema.update({'if': {'properties': {'status': {'const': 'complete'}}},
                           'then': {'required': ['commit', 'creation']},
                           'else': {'not': {'required': ['creation']}}})
        elif stage == 'merge':
            fields['merge_method'] = {'enum': list(MERGE_METHODS)}
            fields['sha_preserved'] = {'type': 'boolean'}
        return schema

    properties = {key: {'type': 'string'} for key in (*RUN_REQUIRED, *RUN_OPTIONAL)}
    properties.update({
        'schema': {'const': SCHEMA}, 'authorization': {'enum': [None, AUTHORIZATION]},
        'created': {'type': 'integer'}, 'updated': {'type': 'integer'},
        'commit_identities': {
            'type': 'object',
            'additionalProperties': False,
            'required': list(COMMIT_IDENTITY_FIELDS),
            'properties': {
                field: {'anyOf': [{'type': 'null'}, {'type': 'string', 'pattern': '^[0-9a-f]{40}$'}]}
                for field in COMMIT_IDENTITY_FIELDS
            },
        },
        'published': {'type': 'boolean'}, 'pin': {'type': 'object'},
        'plan': {'type': 'object', 'additionalProperties': False, 'required': list(PLAN_FIELDS),
                 'properties': {key: {'type': 'object' if key == 'policy' else 'string'}
                                for key in PLAN_FIELDS}},
        'receipts': {'type': 'object', 'additionalProperties': False,
                     'properties': {stage: receipt_schema(stage) for stage in STAGES}},
    })
    return {'$schema': 'https://json-schema.org/draft/2020-12/schema',
            'title': SCHEMA, 'type': 'object', 'additionalProperties': False,
            'required': list(RUN_REQUIRED), 'properties': properties}


def validate_state(state):
    if (not isinstance(state, dict) or set(state) - set((*RUN_REQUIRED, *RUN_OPTIONAL))
            or set(RUN_REQUIRED) - set(state)):
        raise Refusal('foreign_state: unknown or missing run fields')
    if (not isinstance(state['plan'], dict) or set(state['plan']) != set(PLAN_FIELDS)
            or not isinstance(state['receipts'], dict) or set(state['receipts']) - set(STAGES)):
        raise Refusal('foreign_state: unknown plan or stage fields')
    policy = state['plan']['policy']
    if not isinstance(policy, dict) or policy.get('schema') != 'af.dev-release-policy/3':
        raise Refusal('foreign_state: unsupported release policy version')
    if 'commit_identities' in state:
        identities = state['commit_identities']
        if (not isinstance(identities, dict)
                or set(identities) != set(COMMIT_IDENTITY_FIELDS)
                or any(v is not None and (not isinstance(v, str) or not re.fullmatch('[0-9a-f]{40}', v))
                       for v in identities.values())):
            raise Refusal('foreign_state: invalid commit_identities')
    for stage, receipt in state['receipts'].items():
        if (not isinstance(receipt, dict) or set(receipt) - set(RECEIPT_FIELDS)
                or not {'status', 'at'} <= set(receipt)):
            raise Refusal('foreign_state: invalid receipt fields')
        if stage == 'branch' and receipt['status'] == 'complete':
            candidate = state.get('candidate')
            if (not isinstance(candidate, str) or not re.fullmatch('[0-9a-f]{40}', candidate)
                    or not isinstance(state['plan']['branch'], str)
                    or not isinstance(state['plan']['remote'], str)
                    or receipt.get('commit') != state['candidate']
                    or receipt.get('creation') != branch_creation_key(state)):
                raise Refusal('foreign_state: invalid branch creation receipt')
        elif 'creation' in receipt:
            raise Refusal('foreign_state: unexpected branch creation evidence')
        if stage == 'merge':
            if 'merge_method' in receipt and receipt['merge_method'] not in MERGE_METHODS:
                raise Refusal('foreign_state: invalid merge_method receipt field')
            if 'sha_preserved' in receipt and type(receipt['sha_preserved']) is not bool:
                raise Refusal('foreign_state: invalid sha_preserved receipt field')
        elif 'merge_method' in receipt or 'sha_preserved' in receipt:
            raise Refusal('foreign_state: unexpected merge receipt evidence')
    if (state['authorization'] not in (None, AUTHORIZATION)
            or not isinstance(state['created'], int) or not isinstance(state['updated'], int)
            or state['stage'] not in STAGES):
        raise Refusal('foreign_state: invalid authority/time/stage')
    if state['schema'] != SCHEMA or state['identity'] != digest(state['plan']):
        raise Refusal('foreign_state: unsupported or inconsistent identity')



class Refusal(Exception):
    pass


class DriverTimeout(Exception):
    pass


def remaining():
    if DRIVER_DEADLINE is None:
        return 14400
    seconds = DRIVER_DEADLINE - time.monotonic()
    if seconds <= 0:
        raise DriverTimeout()
    return min(14400, seconds)


def run_bounded(argv, *, max_timeout=None, **kwargs):
    limit = remaining()
    timeout = min(max_timeout, limit) if max_timeout is not None else limit
    try:
        return subprocess.run(argv, timeout=timeout, **kwargs)
    except subprocess.TimeoutExpired:
        if DRIVER_DEADLINE is not None and (
                time.monotonic() >= DRIVER_DEADLINE
                or (max_timeout is None and timeout < 14400)
                or (max_timeout is not None and limit <= max_timeout)):
            raise DriverTimeout() from None
        raise


def run(argv, cwd=None, accepted=(0,), git_env=None, stdout=None, binary_input=None):
    result = run_bounded(
        [str(x) for x in argv], cwd=cwd,
        stdout=subprocess.PIPE if stdout is None else stdout,
        stderr=subprocess.PIPE, input=binary_input, text=binary_input is None,
        env={**{k: v for k, v in os.environ.items() if not k.startswith('GIT_')},
             **(git_env or {}), 'GIT_TERMINAL_PROMPT': '0',
             'GIT_CONFIG_GLOBAL': '/dev/null', 'GIT_CONFIG_NOSYSTEM': '1'})
    if result.returncode not in accepted:
        # Never retain transport diagnostics: credential-bearing URLs can appear there.
        operation = next((str(x) for x in argv[1:] if str(x) in
                          {'fetch', 'push', 'add', 'worktree', 'update-ref', 'commit-tree', 'api'}), str(argv[1]))
        raise Refusal('command_failed: %s %s (exit %s); inspect credentials/checks independently' %
                      (argv[0], operation, result.returncode))
    if stdout is None:
        return result.stdout.strip() if binary_input is None else result.stdout


def check_gh_capabilities():
    diagnostic = ('gh_capability: upgrade GitHub CLI (gh) to a version supporting '
                  '`gh pr checks --required --json name,bucket,link`, then retry; '
                  'release checks cannot be bypassed')
    # Help is local: no PR lookup, credentials, or network request. Check the
    # advertised fields as well as flags; accepting --json alone is insufficient.
    try:
        result = run_bounded(['gh', 'pr', 'checks', '--required', '--json',
                              'name,bucket,link', '--help'],
                             max_timeout=10, capture_output=True, text=True,
                             env={**os.environ, 'GH_PROMPT_DISABLED': '1', 'GH_PAGER': 'cat'})
    except (OSError, subprocess.TimeoutExpired):
        raise Refusal(diagnostic) from None
    fields = re.search(r'(?ms)^JSON FIELDS\n(.*?)(?=^\S|\Z)', result.stdout)
    if (result.returncode != 0
            or not all(re.search(r'(?m)^\s+--' + flag + r'\b', result.stdout)
                       for flag in ('required', 'json'))
            or fields is None
            or not {'name', 'bucket', 'link'} <= set(re.findall(r'\w+', fields[1]))):
        # Do not echo CLI diagnostics, which can contain credential-bearing text.
        raise Refusal(diagnostic)


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def branch_creation_key(state):
    plan = state['plan']
    return digest(['af.dev-release-branch-creation/1', state['identity'], plan['remote'],
                   'refs/heads/' + plan['branch'], state['candidate']])


def save(path, state):
    data = (json.dumps(state, indent=2, sort_keys=True) + '\n').encode()
    if len(data) > 256 * 1024:
        raise Refusal('state_budget: run exceeds 256 KiB')
    temporary = path.with_suffix('.tmp')
    fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, 'wb') as stream:
        stream.write(data)
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def validation_commands(policy, tree):
    """The exact local argv sequence, shared by receipt production and recovery."""
    commands = policy.get('validation')
    if (not isinstance(commands, list) or not commands
            or any(not isinstance(command, list) or not command
                   or not all(isinstance(arg, str) and arg for arg in command)
                   for command in commands)):
        raise Refusal('validation_policy: expected nonempty ordered commands')
    return [(['env', 'AF_GATE_TARGET_DIR=' + str(tree / 'target'), *command]
             if command[0] == 'scripts/verify.sh' else command.copy())
            for command in commands]


def safe_prepublication_failure(state, tree):
    """Only positively recognized local receipts authorize explicit archival recovery."""
    plan = state['plan']
    if (any(not isinstance(plan[key], str) for key in PLAN_FIELDS if key != 'policy')
            or not re.fullmatch('[0-9a-f]{40}', plan['source'])
            or not re.fullmatch('[0-9a-f]{64}', plan['executor'])
            or plan['branch'] != 'release/v' + plan['version']
            or plan['profile'] not in ('fast', 'full')):
        return False
    if (state['status'] != 'failed' or not isinstance(state.get('failure'), str)
            or not state['failure'] or state['stage'] not in STAGES[:3]
            or any(key in state for key in ('merged', 'published'))
            or set(state['receipts']) != set(STAGES[:STAGES.index(state['stage']) + 1])
            or not RELEASE_VERSION.fullmatch(plan['version'])):
        return False
    shapes = {
        ('preflight', 'planned'): {'status', 'at', 'source', 'checks', 'features', 'planned_paths'},
        ('preparation', 'intent'): {'status', 'at', 'source'},
        ('preparation', 'complete'): {'status', 'at', 'paths'},
        ('validation', 'intent'): {'status', 'at', 'key'},
        ('validation', 'complete'): {'status', 'at', 'key', 'commands'},
    }
    for stage, receipt in state['receipts'].items():
        if (not isinstance(receipt['status'], str)
                or set(receipt) != shapes.get((stage, receipt['status']))
                or type(receipt['at']) is not int):
            return False
        if 'source' in receipt and receipt['source'] != plan['source']:
            return False
        if 'key' in receipt and (not isinstance(receipt['key'], str)
                                 or not re.fullmatch('[0-9a-f]{64}', receipt['key'])):
            return False
    receipts = state['receipts']
    prepared = receipts.get('preparation', {}).get('status') == 'complete'
    fields = {'candidate', 'candidate_tree'} & set(state)
    if (bool(fields) != prepared or (fields and fields != {'candidate', 'candidate_tree'})
            or (prepared and any(not isinstance(state[key], str) or not re.fullmatch('[0-9a-f]{40}', state[key])
                                 for key in fields))
            or (state['stage'] == 'validation' and not prepared)):
        return False
    preflight = receipts['preflight']
    if (preflight['checks'] != ['release-contract', 'harness-digest']
            or not isinstance(preflight['features'], dict)
            or any(not isinstance(value, str) or not re.fullmatch('[0-9a-f]{64}', value)
                   for value in preflight['features'].values())
            or preflight['planned_paths'] != list(ALLOWED) + ['changelog.d/*', 'fixtures/performance/kernel-measure/*']):
        return False
    if prepared:
        paths = receipts['preparation']['paths']
        if (not isinstance(paths, list) or any(not isinstance(path, str)
                or (path not in ALLOWED and not path.startswith(('changelog.d/', 'fixtures/performance/kernel-measure/')))
                for path in paths)):
            return False
    validation = receipts.get('validation', {})
    if validation.get('status') == 'complete':
        commands = validation['commands']
        try:
            expected = validation_commands(plan['policy'], tree)
        except Refusal:
            return False
        if not isinstance(commands, list) or len(commands) != len(expected):
            return False
        for command, argv in zip(commands, expected):
            if (not isinstance(command, dict) or set(command) != {'argv', 'exit', 'stdout_sha256'}
                    or type(command['exit']) is not int or command['exit'] != 0
                    or command['argv'] != argv
                    or not isinstance(command['argv'], list)
                    or not all(isinstance(arg, str) for arg in command['argv'])
                    or not isinstance(command['stdout_sha256'], str)
                    or not re.fullmatch('[0-9a-f]{64}', command['stdout_sha256'])):
                return False
    if ('pin' in state and (not isinstance(state['pin'], dict)
            or set(state['pin']) != {'state', 'url'} or state['pin']['url'] is not None
            or state['pin']['state'] not in ('PENDING', 'CREDENTIAL_MISSING'))):
        return False
    return True


def load(path):
    if path.is_symlink() or path.stat().st_size > 256 * 1024:
        raise Refusal('foreign_state: symlink or oversized state')
    state = json.loads(path.read_text())
    validate_state(state)
    return state


@contextlib.contextmanager
def lease(directory):
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    if directory.is_symlink() or directory.stat().st_uid != os.getuid():
        raise Refusal('state_permissions: require owned non-symlink directory')
    if directory.stat().st_mode & 0o077:
        raise Refusal('state_permissions: chmod 700 the state directory')
    if (directory / 'lock').is_symlink():
        raise Refusal('foreign_state: lock symlink refused')
    with (directory / 'lock').open('a') as stream:
        try:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as error:
            raise Refusal('concurrent_release: another controller holds the repository lease') from error
        yield


def cache_path(path, directory=False):
    """Admit an owned ordinary path, refusing symlinks in every component."""
    remaining()
    path = Path(os.path.abspath(path))
    for component in (*reversed(path.parents), path):
        metadata = component.lstat()
        if stat.S_ISLNK(metadata.st_mode):
            raise ValueError('symlink')
    metadata = path.stat()
    if (metadata.st_uid != os.getuid() or metadata.st_mode & 0o022
            or not (stat.S_ISDIR(metadata.st_mode) if directory else stat.S_ISREG(metadata.st_mode))):
        raise ValueError('unsupported ownership or file type')
    return path


def cache_text(path, limit=256 * 1024):
    path = cache_path(path)
    with path.open('rb') as stream:
        data = stream.read(limit + 1)
    if len(data) > limit:
        raise ValueError('oversized cache metadata')
    return data.decode('utf-8')


def cache_bundle(checkout, repository, temporary):
    """Read cache metadata as data; execute Git only against our empty isolated repository."""
    checkout = cache_path(checkout, directory=True)
    marker = checkout / '.git'
    if marker.is_dir():
        gitdir = cache_path(marker, directory=True)
    else:
        text = cache_text(marker).strip()
        if not text.startswith('gitdir: '):
            raise ValueError('unsupported gitdir')
        gitdir = cache_path(checkout / text[8:], directory=True)
    common = gitdir
    if (gitdir / 'commondir').exists():
        common = cache_path(gitdir / cache_text(gitdir / 'commondir').strip(), directory=True)
    config = cache_path(common / 'config')
    if config.stat().st_size > 256 * 1024:
        raise ValueError('oversized cache configuration')
    isolated = temporary / 'reader.git'
    run(['git', '-c', 'init.templateDir=', 'init', '--bare', isolated])
    def git(*args, **kwargs):
        return run(['git', '--git-dir', isolated, '-c', 'core.hooksPath=/dev/null', *args], **kwargs)
    origins = git('config', '--file', config, '--no-includes', '--get-all', 'remote.origin.url')
    allowed = {'https://github.com/' + repository + '.git', 'https://github.com/' + repository,
               'git@github.com:' + repository + '.git', 'git@github.com:' + repository}
    if origins not in allowed:
        raise ValueError('foreign origin')
    # No extensions, partial clones, replace refs, grafts or alternate object providers.
    configuration = git('config', '--file', config, '--no-includes', '--name-only', '--list').lower()
    if any(key.startswith(('extensions.', 'include.', 'includeif.')) for key in configuration.splitlines()):
        raise ValueError('unsupported repository')
    objects = cache_path(common / 'objects', directory=True)
    for base, dirs, files in os.walk(objects, followlinks=False):
        remaining()
        for name in dirs:
            cache_path(Path(base) / name, directory=True)
        for name in files:
            cache_path(Path(base) / name)
    if (objects / 'info/alternates').exists() or (objects / 'info/http-alternates').exists():
        raise ValueError('alternates')
    head = cache_text(gitdir / 'HEAD').strip()
    if head.startswith('ref: '):
        ref = head[5:]
        if not re.fullmatch(r'refs/heads/[A-Za-z0-9_./-]+', ref) or '..' in ref:
            raise ValueError('unsupported HEAD')
        loose = common / ref
        if loose.exists():
            head = cache_text(loose).strip()
        else:
            rows = cache_text(common / 'packed-refs', 16 * 1024 * 1024).splitlines()
            head = next((row.split()[0] for row in rows if row.endswith(' ' + ref)), '')
    if not re.fullmatch('[0-9a-f]{40}', head):
        raise ValueError('unsupported object identity')
    # This environment is used only by the reader; no caller config, refs or hooks are loaded.
    environment = {'GIT_OBJECT_DIRECTORY': str(objects), 'GIT_NO_REPLACE_OBJECTS': '1'}
    git('update-ref', 'refs/cache/caller-head', head, git_env=environment)
    bundle = temporary / 'objects.bundle'
    git('bundle', 'create', bundle, 'refs/cache/caller-head', git_env=environment)
    return bundle


def initial_status(directory):
    """Observe the existing lease without creating a lock or another state ledger."""
    lock = directory / 'lock'
    if lock.is_symlink():
        raise Refusal('foreign_state: lock symlink refused')
    try:
        with os.fdopen(os.open(lock, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)) as stream:
            metadata = os.fstat(stream.fileno())
            if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid():
                raise Refusal('foreign_state: require owned regular lock')
            try:
                fcntl.flock(stream, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                return {'status': 'initializing', 'next': 'acquiring source and checking prerequisites; no plan yet'}
    except FileNotFoundError:
        pass
    return {'status': 'missing_run', 'next': 'plan or cut first; no active initialization'}


class Controller:
    def __init__(self, args, directory):
        self.args = args
        self.directory = directory
        self.path = directory / 'run.json'
        self.mirror = directory / 'repository.git'
        self.tree = directory / 'candidate'
        self.state = None

    def git(self, *args, **kwargs):
        return run(['git', '-c', 'credential.helper=', '-c', 'credential.helper=!gh auth git-credential',
                    '--git-dir', self.mirror, *args], **kwargs)

    def gh(self, *args):
        return run(['gh', *args, '--repo', self.args.repo])

    def api(self, endpoint):
        path = 'repos/' + self.args.repo + ('/' + endpoint if endpoint else '')
        return json.loads(run(['gh', 'api', path]))

    def releases(self, *, retry_delays=()):
        try:
            return observation.releases(lambda endpoint: run(
                ['gh', 'api', 'repos/' + self.args.repo + '/' + endpoint, '--include']),
                retry_delays=retry_delays)
        except ValueError as error:
            raise Refusal(str(error)) from error

    def fetch(self, acquisition=False):
        print('release: authoritative main/tag fetch started', file=sys.stderr, flush=True)
        for attempt in range(2 if acquisition else 1):
            try:
                self.git('fetch', '--quiet', '--atomic', '--prune', '--no-tags', 'origin',
                         '+refs/heads/main:refs/heads/main', '+refs/tags/*:refs/tags/*')
                break
            except Refusal:
                if not acquisition or attempt == 1:
                    raise Refusal('source_acquisition_failed: authoritative fetch required; check GitHub access '
                                  'and retry initialization; cached objects grant no source authority') from None
                remaining()
                print('release: authoritative fetch retry 2/2 (read-only acquisition)',
                      file=sys.stderr, flush=True)
        print('release: authoritative main/tag fetch complete', file=sys.stderr, flush=True)
        return self.git('rev-parse', 'refs/heads/main')

    def seed_cache(self):
        print('release: optional local object cache acquisition started', file=sys.stderr, flush=True)
        # A killed acquisition may leave only our scratch directory. The lease owns cleanup.
        scratch = self.directory / 'cache-acquisition'
        if scratch.is_symlink():
            raise Refusal('foreign_state: cache scratch symlink refused')
        if scratch.exists():
            shutil.rmtree(scratch)
        scratch.mkdir(mode=0o700)
        try:
            try:
                bundle = cache_bundle(ROOT, self.args.repo, scratch)
                self.git('-c', 'fetch.fsckObjects=true', 'fetch', '--quiet', '--no-tags', bundle,
                         '+refs/cache/caller-head:refs/cache/caller-head')
            except (OSError, ValueError, Refusal):
                print('release: local object cache skipped (unavailable or unsupported); remote fetch required',
                      file=sys.stderr, flush=True)
            else:
                print('release: local object cache acquired; remote fetch required', file=sys.stderr, flush=True)
        finally:
            shutil.rmtree(scratch)

    def blob(self, source, path, prefetched=None):
        if prefetched is not None and path in prefetched:
            with io.TextIOWrapper(io.BytesIO(prefetched[path])) as stream:
                return stream.read().strip()
        return self.git('show', source + ':' + path)

    def batch_blobs(self, source, paths):
        """Prefetch small blobs only. Other objects retain the ordered Git show path."""
        if len(paths) > 256:
            return {}
        queries = {}
        for path in paths:
            if any(char in path for char in '\0\r\n'):
                continue
            try:
                queries[path] = os.fsencode(source + ':' + path)
            except UnicodeError:
                continue
        if not queries or sum(len(query) + 1 for query in queries.values()) > 64 * 1024:
            return {}
        try:
            metadata = self.git('cat-file', '--batch-check',
                                binary_input=b'\n'.join(queries.values()) + b'\n').splitlines()
            if len(metadata) != len(queries):
                return {}
            objects = {}
            for path, header in zip(queries, metadata):
                blob = re.fullmatch(rb'([0-9a-f]{40}|[0-9a-f]{64}) blob ([0-9]{1,10})', header)
                if blob:
                    objects[path] = (header, blob[1], int(blob[2]))
            if not objects or sum(size for _, _, size in objects.values()) > 8 * 1024 * 1024:
                return {}
            # Request only size-checked object IDs. Keep binary framing intact and defer
            # decoding to admission order so malformed text cannot mask an earlier refusal.
            data = self.git('cat-file', '--batch',
                            binary_input=b'\n'.join(oid for _, oid, _ in objects.values()) + b'\n')
        except Refusal:
            return {}
        offset = 0
        blobs = {}
        for path, (header, _, size) in objects.items():
            start = offset + len(header) + 1
            end = start + size
            if data[offset:start] != header + b'\n' or data[end:end + 1] != b'\n':
                return {}
            blobs[path] = data[start:end]
            offset = end + 1
        return blobs if offset == len(data) else {}

    def receipt(self, stage, status, **details):
        self.state['stage'] = stage
        self.state['status'] = status
        self.state['updated'] = int(time.time())
        self.state['receipts'][stage] = {'status': status, 'at': int(time.time()), **details}
        save(self.path, self.state)
        print('release: %s %s; elapsed=%ss; %s' % (stage, status,
              int(time.time()) - self.state['created'], details.get('next', details.get('url', ''))), file=sys.stderr)

    def remote_branch(self):
        plan = self.state['plan']
        rows = self.git('ls-remote', plan['remote'], 'refs/heads/' + plan['branch']).split()
        return rows[0] if rows else None

    def branch_output_path(self):
        return self.directory / ('branch-push-' + branch_creation_key(self.state))

    @contextlib.contextmanager
    def branch_output(self, create=False):
        # Git inherits the locked open file description as stdout. A recovering
        # controller cannot inspect or clear it while an earlier Git still holds it.
        flags = os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK
        try:
            fd = os.open(self.branch_output_path(), flags | (os.O_CREAT if create else 0), 0o600)
        except FileNotFoundError:
            if create:
                raise
            yield None
            return
        with os.fdopen(fd, 'r+b', buffering=0) as stream:
            metadata = os.fstat(stream.fileno())
            if (not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid()
                    or metadata.st_mode & 0o077 or metadata.st_nlink != 1):
                raise Refusal('foreign_state: invalid branch push output')
            try:
                fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise Refusal('branch_ambiguous: earlier Git push still holds the result; resume later') from None
            yield stream

    def branch_was_created(self, stream):
        if stream is None:
            return False
        plan = self.state['plan']
        refspec = self.state['candidate'] + ':refs/heads/' + plan['branch']
        # Porcelain '*' means creation, whereas '=' is an up-to-date no-op
        # even when Git exits successfully under an empty force-with-lease.
        expected = os.fsencode('To ' + plan['remote'] + '\n*\t' + refspec + '\t[new branch]\nDone\n')
        stream.seek(0)
        return stream.read(len(expected) + 1) == expected

    def push_branch(self):
        plan = self.state['plan']
        candidate = self.state['candidate']
        ref = 'refs/heads/' + plan['branch']
        if self.state['receipts'].get('branch', {}).get('status') == 'complete':
            raise Refusal('branch_collision: previously created release head is missing')
        self.receipt('branch', 'intent', commit=candidate)
        with self.branch_output(create=True) as stream:
            if self.branch_was_created(stream):
                raise Refusal('branch_collision: previously created release head changed during reconciliation')
            stream.seek(0)
            stream.truncate()
            # Keep the result reachable even if the controller dies before it
            # can receive Git's exit status. Keep stderr out of retained state.
            sync_directory(self.directory)
            try:
                self.git('push', '--porcelain', '--no-follow-tags', '--recurse-submodules=no',
                         '--force-with-lease=' + ref + ':', plan['remote'],
                         candidate + ':' + ref, stdout=stream, git_env={'LC_ALL': 'C'})
            finally:
                os.fsync(stream.fileno())
            if not self.branch_was_created(stream):
                raise Refusal('branch_collision: Git did not report creating the release head')

    def reconcile_branch(self):
        remote = self.remote_branch()
        if remote:
            if remote != self.state['candidate']:
                raise Refusal('branch_collision: foreign release head')
            prior = self.state['receipts'].get('branch', {})
            if prior.get('status') not in ('intent', 'waiting', 'complete') or prior.get('commit') != remote:
                raise Refusal('branch_collision: no durable matching push intent')
            if prior.get('creation') != branch_creation_key(self.state):
                with self.branch_output() as stream:
                    if not self.branch_was_created(stream):
                        raise Refusal('branch_collision: no durable Git result creating the release head')
                    os.fsync(stream.fileno())
        return remote

    def preflight(self, source):
        for name in ('dev', 'scripts/dev-release.py',
                     'scripts/release-observation.py', 'scripts/release_policy.py', 'rust-toolchain.toml'):
            if self.blob(source, name) != (ROOT / name).read_text().strip():
                raise Refusal('authority_source_mismatch: fetched source must contain reviewed ' + name)
        self.verify_devrec_source(source)
        try:
            captured = release_policy.devrec_records.capture(ROOT)
            projected = release_policy.devrec_records.project(ROOT, captured=captured)
            policy = release_policy.declaration(ROOT, test_classes.catalog_bytes, projected=projected)
        except ValueError as error:
            raise Refusal('policy_version: ' + str(error)) from error
        rules = policy['required_features'].items()
        blobs = self.batch_blobs(source, policy['required_features'])
        feature_digests = {}
        for path, tokens in rules:
            content = self.blob(source, path, blobs)
            if path.startswith('schemas/') and path.endswith('.json'):
                identities = [token for token in tokens if token.startswith(('af/', 'af.perf-'))]
                try:
                    declared = json.loads(content)['properties']['schema']['const']
                except (ValueError, KeyError, TypeError) as error:
                    raise Refusal('source_inclusion: invalid required schema ' + path) from error
                if identities != [declared]:
                    raise Refusal('source_inclusion: foreign required schema identity ' + path)
            if any(token not in content for token in tokens):
                raise Refusal('source_inclusion: missing required feature ' + path)
            feature_digests[path] = digest(content)
        if not policy['compatibility'].strip():
            raise Refusal('compatibility_metadata: review the DevRec release compatibility records')
        if policy.get('schema') != 'af.dev-release-policy/3':
            raise Refusal('policy_version: unsupported policy')
        planned = (*ALLOWED, 'changelog.d', 'fixtures/performance/kernel-measure')
        for row in self.git('ls-tree', '-r', source).splitlines():
            metadata, path = row.split('\t', 1)
            if any(path == target or path.startswith(target + '/') or target.startswith(path + '/')
                   for target in planned):
                if metadata.split()[0] not in ('100644', '100755'):
                    raise Refusal('planned_path: symlink/submodule in metadata path ' + path)
        for path in ALLOWED:
            self.blob(source, path)
        repository = self.api('')
        if repository['full_name'] != self.args.repo or not repository.get('permissions', {}).get('push'):
            raise Refusal('repository_permission: Contents and Pull requests write required')
        # Presence is observable; secret values are never read or retained.
        try:
            secrets = observation.pages(self.api, 'actions/secrets', 'secrets', 'name')
        except ValueError as error:
            raise Refusal(str(error)) from error
        names = {item['name'] for item in secrets}
        self.pin_readiness = 'PENDING' if 'RELEASE_PIN_TOKEN' in names else 'CREDENTIAL_MISSING'
        missing = {'MINISIGN_SECRET_KEY'} - names
        if missing:
            raise Refusal('runner_configuration: missing observable secret names ' + ', '.join(sorted(missing)))
        self.merge_prerequisite(repository)
        self.validation_policy(source, policy, captured=captured)
        profile = self.state['plan']['profile'] if self.state else (self.args.profile or 'fast')
        if profile == 'full':
            labels = self.api('labels?per_page=100')
            if 'release:full' not in {item['name'] for item in labels}:
                raise Refusal('release_label: provision release:full with make test-labels APPLY=1')
        return policy, feature_digests

    def pages(self, endpoint, key=None):
        rows = []
        total = None
        for page in range(1, 11):
            data = self.api(endpoint + ('&' if '?' in endpoint else '?') +
                            'per_page=100&page=' + str(page))
            batch = data[key] if key else data
            if not isinstance(batch, list):
                raise Refusal('unobservable_policy: invalid API collection')
            if key:
                count = data.get('total_count')
                if not isinstance(count, int) or count < 0 or (total is not None and total != count):
                    raise Refusal('incomplete_observation: missing or changing API total_count')
                total = count
            rows.extend(batch)
            if len(batch) < 100:
                if total is not None:
                    if len(rows) != total:
                        raise Refusal('incomplete_observation: partial API collection')
                    ids = [row.get('id') for row in rows]
                    if any(not isinstance(i, int) for i in ids) or len(ids) != len(set(ids)):
                        raise Refusal('incomplete_observation: ambiguous API collection identities')
                return rows
        raise Refusal('observation_budget: API collection exceeds 1000 entries')

    def merge_prerequisite(self, repository=None):
        rules = self.pages('rules/branches/main')
        if not any(r.get('type') == 'required_status_checks'
                   and r.get('parameters', {}).get('required_status_checks') for r in rules):
            raise Refusal('expected_base_prerequisite: administrator must configure an active main '
                          'ruleset with required status checks; '
                          'only the repository owner pull_request bypass may be configured. '
                          'See docs/dev-release.md')
        # Effective branch rules do not describe bypass actors. Inspect their owning
        # rulesets too, allowing either no bypass actors or the repository owner User
        # as the sole pull_request bypass actor.
        for rule_id in {r['ruleset_id'] for r in rules if r.get('type') == 'required_status_checks'}:
            rule = next(r for r in rules if r.get('ruleset_id') == rule_id)
            if rule.get('ruleset_source_type') != 'Repository':
                raise Refusal('expected_base_prerequisite: repository-owned observable ruleset required')
            details = self.api('rulesets/' + str(rule_id))
            if details.get('enforcement') != 'active':
                raise Refusal('expected_base_prerequisite: active ruleset without unauthorized bypass actors required')
            bypass_actors = details.get('bypass_actors')
            if bypass_actors == []:
                continue
            if repository is None:
                repository = self.api('')
            owner = repository.get('owner')
            owner_id = owner.get('id') if isinstance(owner, dict) else None
            owner_allowed = (
                isinstance(owner, dict)
                and owner.get('type') == 'User'
                and isinstance(owner_id, int)
                and not isinstance(owner_id, bool)
                and isinstance(bypass_actors, list)
                and len(bypass_actors) == 1
                and isinstance(bypass_actors[0], dict)
                and not isinstance(bypass_actors[0].get('actor_id'), bool)
                and bypass_actors == [{
                    'actor_id': owner_id,
                    'actor_type': 'User',
                    'bypass_mode': 'pull_request',
                }]
            )
            if not owner_allowed:
                raise Refusal('expected_base_prerequisite: active ruleset allows only no bypass '
                              'or the repository owner pull_request bypass')

    def verify_validation_source(self, source, policy, captured=None):
        declaration = policy.get('pr_validation', {})
        record_store = release_policy.devrec_records
        if captured is None:
            captured = record_store.capture(ROOT)
        projected = record_store.project(ROOT, captured=captured)
        reviewed = release_policy.pr_validation(ROOT, test_classes.catalog_bytes, projected)
        if (set(declaration) != set(reviewed) or declaration['workflow'] != reviewed['workflow']
                or set(declaration['source_files']) != set(reviewed['source_files'])):
            raise Refusal('validation_policy: reviewed release PR workflow policy missing')
        for path in reviewed['source_files']:
            if reviewed['source_files'][path] != declaration['source_files'][path]:
                raise Refusal('authority_source_mismatch: release resolver must match captured source')
            if path == release_policy.CATALOG_IDENTITY:
                continue
            digest_at_source = release_policy.normalized_sha(self.blob(source, path))
            if digest_at_source != declaration['source_files'][path]:
                raise Refusal('validation_policy: workflow semantics changed; review ' + path)
        # Compare the fetched records with the reviewed checkout before executing any source
        # helper. The source may contain other changes, but it cannot replace policy authority.
        baseline, fragments = captured
        entries = [(record_store.RECORDS / name, content) for name, content in fragments]
        if baseline is not None:
            entries.append((record_store.BASELINE, baseline))
        paths = [record_store.RECORDS.as_posix(), record_store.BASELINE.as_posix(),
                 (record_store.STATE / 'transaction.json').as_posix(),
                 (record_store.STATE / 'config.json').as_posix()]
        self.verify_git_files(source, {path.as_posix(): content for path, content in entries},
                              paths, 'DevRec records')
        if release_policy.declaration(ROOT, test_classes.catalog_bytes, projected=projected) != policy:
            raise Refusal('authority_source_mismatch: release policy differs from captured source')
        return declaration

    def verify_devrec_source(self, source):
        vendor = release_policy.devrec_records.VENDOR
        if vendor.is_symlink() or not vendor.is_dir():
            raise Refusal('authority_source_mismatch: invalid vendored DevRec directory')
        files = {}
        for path in vendor.rglob('*'):
            if path.is_symlink() or not (path.is_dir() or path.is_file()):
                raise Refusal('authority_source_mismatch: invalid vendored DevRec path')
            if path.is_file():
                files[path.relative_to(ROOT).as_posix()] = path.read_bytes()
        self.verify_git_files(source, files, [vendor.relative_to(ROOT).as_posix()], 'vendored DevRec')

    def verify_git_files(self, source, files, paths, description):
        def blob_id(content):
            header = ('blob %d\0' % len(content)).encode('ascii')
            return hashlib.sha1(header + content).hexdigest()

        local = {path: blob_id(content) for path, content in files.items()}
        fetched = {}
        for row in self.git('ls-tree', '-r', source, '--', *paths).splitlines():
            metadata, path = row.split('\t', 1)
            mode, kind, identity = metadata.split()
            if mode != '100644' or kind != 'blob':
                raise Refusal('authority_source_mismatch: invalid fetched path for ' + description)
            fetched[path] = identity
        if fetched != local:
            raise Refusal('authority_source_mismatch: ' + description + ' must match fetched source')

    def validation_policy(self, source, policy, captured=None):
        declaration = self.verify_validation_source(source, policy, captured)
        workflow = self.api('actions/workflows/' + declaration['workflow'])
        if (workflow.get('state') != 'active' or workflow.get('path') != '.github/workflows/ci.yml'
                or not isinstance(workflow.get('id'), int)):
            raise Refusal('validation_policy: enable the declared CI workflow')
        return workflow

    def _attempt_ledger(self):
        spec = importlib.util.spec_from_file_location('release_attempt_ledger', ROOT / 'scripts/attempt-ledger.py')
        ledger = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(ledger)
        return ledger

    def _resolve_validation_plan_artifact(self, selected):
        artifacts = self.pages('actions/runs/%s/artifacts' % selected['id'], 'artifacts')
        attempt = selected['run_attempt']
        if attempt == 1:
            name = 'validation-plan-%s-%s' % (selected['id'], attempt)
            matches = [a for a in artifacts if a.get('name') == name]
            if not matches:
                return None, None
            if len(matches) != 1 or matches[0].get('expired'):
                raise Refusal('checks_rejected: ambiguous or expired validation plan')
            artifact = matches[0]
            origin = artifact.get('workflow_run') or {}
            if origin.get('id') != selected['id'] or origin.get('head_sha') != selected['head_sha']:
                raise Refusal('checks_rejected: foreign validation plan origin')
            return artifact, 1
        ledger = self._attempt_ledger()
        jobs_by_attempt = {
            a: self.pages('actions/runs/%s/attempts/%s/jobs' % (selected['id'], a), 'jobs')
            for a in range(1, attempt + 1)
        }
        try:
            prov = ledger.resolve_producer_attempt(
                jobs_by_attempt,
                artifacts,
                run_id=selected['id'],
                current_attempt=attempt,
                producer_kind='plan',
                expected_candidate_sha=selected['head_sha'],
            )
        except ledger.LedgerError as error:
            msg = str(error)
            if 'missing producer artifact' in msg:
                return None, None
            if (selected.get('status') != 'completed'
                    and ("status='queued'" in msg or "status='in_progress'" in msg
                         or 'missing producer job' in msg)):
                return None, None
            raise Refusal('checks_rejected: ' + msg) from error
        artifact_id = prov.get('artifact_id')
        producer_attempt = prov.get('producer_attempt')
        artifact_name = prov.get('artifact_name')
        if (type(artifact_id) is not int or artifact_id < 1
                or type(producer_attempt) is not int or not (1 <= producer_attempt <= attempt)
                or artifact_name != ledger.plan_artifact_name(selected['id'], producer_attempt)):
            raise Refusal('checks_rejected: invalid validation plan provenance')
        matches = [
            a for a in artifacts
            if a.get('id') == artifact_id and a.get('name') == artifact_name
        ]
        if len(matches) != 1 or matches[0].get('expired'):
            raise Refusal('checks_rejected: ambiguous or expired validation plan')
        artifact = matches[0]
        origin = artifact.get('workflow_run') or {}
        if origin.get('id') != selected['id'] or origin.get('head_sha') != selected['head_sha']:
            raise Refusal('checks_rejected: foreign validation plan origin')
        return artifact, producer_attempt

    def _has_retained_plan_artifact(self, selected):
        """Return True if any attempt 1..=run_attempt retained a validation plan artifact."""
        artifacts = self.pages('actions/runs/%s/artifacts' % selected['id'], 'artifacts')
        prefix = 'validation-plan-%s-' % selected['id']
        for artifact in artifacts:
            name = artifact.get('name', '')
            if not name.startswith(prefix):
                continue
            suffix = name[len(prefix):]
            if re.fullmatch(r'[1-9][0-9]*', suffix) and int(suffix) <= selected['run_attempt']:
                return True
        return False

    def validation_plan_artifact(self, selected):
        artifact, _ = self._resolve_validation_plan_artifact(selected)
        return artifact

    def validation_plan(self, selected):
        """Read the newest verified resolver output of this exact run."""
        artifact, resolve_attempt = self._resolve_validation_plan_artifact(selected)
        if artifact is None:
            return None
        archive = run_bounded(['gh', 'api', 'repos/' + self.args.repo +
                               '/actions/artifacts/%s/zip' % artifact['id']],
                              capture_output=True)
        if (archive.returncode or len(archive.stdout) > 1024 * 1024
                or artifact.get('digest') != 'sha256:' + hashlib.sha256(archive.stdout).hexdigest()):
            raise Refusal('checks_rejected: validation plan download/digest differs')
        try:
            with zipfile.ZipFile(io.BytesIO(archive.stdout)) as bundle:
                if bundle.namelist() != ['plan.json'] or bundle.getinfo('plan.json').file_size > 65536:
                    raise ValueError('plan inventory/budget differs')
                plan = json.loads(bundle.read('plan.json'))
            spec = importlib.util.spec_from_file_location('release_test_classes', ROOT / 'scripts/test-classes.py')
            resolver = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(resolver)
            resolver.validate_plan(plan)
        except (ValueError, KeyError, TypeError, AttributeError, zipfile.BadZipFile) as error:
            raise Refusal('checks_rejected: invalid retained validation plan: ' + str(error)) from error
        p = self.state['plan']
        if (plan['context'] != 'release_pr' or plan['version'] != p['version']):
            raise Refusal('checks_rejected: validation plan context/version differs')
        # The event's GITHUB_SHA is the tested merge commit, while REST run/job
        # head_sha is the candidate branch SHA. Check both identities independently.
        commit = self.api('git/commits/' + plan['sha'])
        if (commit.get('sha') != plan['sha']
                or [x.get('sha') for x in commit.get('parents', [])] != [p['source'], self.state['candidate']]
                or commit.get('tree', {}).get('sha') != self.state['candidate_tree']):
            raise Refusal('checks_rejected: tested merge source/base/tree differs')
        return plan, artifact, resolver, resolve_attempt

    def latest_pr_run(self, pr, workflow):
        p = self.state['plan']
        policy = p['policy']['pr_validation']
        runs = self.pages('actions/workflows/' + policy['workflow'] +
                          '/runs?event=pull_request&head_sha=' + self.state['candidate'], 'workflow_runs')
        exact = [r for r in runs if r.get('head_sha') == self.state['candidate']
                 and r.get('workflow_id') == workflow['id']
                 and r.get('event') == 'pull_request'
                 and canonical_workflow(r.get('path'), '.github/workflows/ci.yml')
                 and r.get('head_branch') == p['branch']
                 and any(x.get('number') == pr['number']
                         and x.get('head', {}).get('sha') == self.state['candidate']
                         and x.get('base', {}).get('sha') == p['source']
                         and x.get('base', {}).get('ref') == 'main'
                         for x in r.get('pull_requests', []))]
        for run in sorted(exact, key=lambda r: (r['id'], r['run_attempt']), reverse=True):
            # A cancelled or skipped run is planless only across all its attempts.
            # Recheck it on the final observation in case a plan or rerun becomes visible.
            if (run['status'] == 'completed' and run.get('conclusion') in ('cancelled', 'skipped')
                    and not self._has_retained_plan_artifact(run)):
                continue
            return run
        return None

    def pr_checks(self, pr):
        p = self.state['plan']
        policy = p['policy']['pr_validation']
        workflow = self.validation_policy(p['source'], p['policy'])
        selected = self.latest_pr_run(pr, workflow)
        if selected is None:
            return None
        attempt = selected['run_attempt']
        completed = selected['status'] == 'completed'
        if not completed and selected['status'] != 'in_progress':
            return None
        evidence = self.validation_plan(selected)
        if evidence is not None:
            plan, artifact, resolver, resolve_attempt = evidence
            expected = resolver.resolve(['release:' + p['profile']], 'release_pr', plan['sha'], p['version'])
            if plan['profile'] != expected['profile'] or plan['selected'] != expected['selected']:
                return None # An older opened event may be fast, even cancelled by labeling.
        conclusion = selected.get('conclusion')
        if completed and conclusion != 'success' and (conclusion != 'failure' or evidence is None):
            raise Refusal('checks_rejected: release CI ' + str(conclusion))
        if evidence is None:
            return None
        hosted = resolver.catalog()['hosted_checks']
        if attempt == 1:
            raw_jobs = self.pages('actions/runs/%s/attempts/%s/jobs' % (selected['id'], attempt), 'jobs')
            for job in raw_jobs:
                # The attempt-specific endpoint is authoritative. GitHub's documented
                # job shape omits run_attempt; check it as well when supplied.
                if (job.get('head_sha') != selected['head_sha'] or job.get('run_id') != selected['id']
                        or job.get('run_attempt', attempt) != attempt):
                    raise Refusal('checks_rejected: foreign CI job identity/attempt')
            advisory = [j for j in raw_jobs if j['name'].startswith('afl-native-reference / ')]
            jobs = [j for j in raw_jobs if not j['name'].startswith('afl-native-reference / ')]
            if not completed and (not any(j['status'] != 'completed' for j in advisory)
                                  or any(j['status'] != 'completed' for j in jobs)):
                return None
            if conclusion == 'failure' and not any(
                    j.get('status') == 'completed' and j.get('conclusion') in
                    ('failure', 'timed_out', 'action_required', 'startup_failure') for j in advisory):
                raise Refusal('checks_rejected: release CI failure')
            names = [j['name'] for j in jobs]
            if len(names) != len(set(names)) or not _matches_release_pr_validation_roster(
                    set(names), plan['selected'], hosted):
                if not completed:
                    return None  # Some matrix jobs may not have started yet.
                raise Refusal('checks_rejected: incomplete or ambiguous release CI jobs')
            latest_jobs = [(attempt, job) for job in jobs]
        else:
            ledger = self._attempt_ledger()
            raw_jobs_by_attempt = {
                a: self.pages('actions/runs/%s/attempts/%s/jobs' % (selected['id'], a), 'jobs')
                for a in range(1, attempt + 1)
            }
            jobs_by_attempt = {}
            advisory_by_name = {}
            for job_att in range(1, attempt + 1):
                val_batch = []
                for job in raw_jobs_by_attempt[job_att]:
                    name = job.get('name', '')
                    if isinstance(name, str) and name.startswith('afl-native-reference / '):
                        raw_att = job.get('run_attempt', job_att)
                        if (job.get('head_sha') != selected['head_sha'] or job.get('run_id') != selected['id']
                                or type(raw_att) is not int or not (1 <= raw_att <= job_att)):
                            raise Refusal('checks_rejected: foreign CI job identity/attempt')
                        prev = advisory_by_name.get(name)
                        if prev is None or raw_att >= prev[0]:
                            advisory_by_name[name] = (raw_att, job)
                    else:
                        val_batch.append(job)
                jobs_by_attempt[job_att] = val_batch
            advisory = [job for _, job in advisory_by_name.values()]
            if not completed and not any(j.get('status') != 'completed' for j in advisory):
                return None
            if conclusion == 'failure' and not any(
                    j.get('status') == 'completed' and j.get('conclusion') in
                    ('failure', 'timed_out', 'action_required', 'startup_failure') for j in advisory):
                raise Refusal('checks_rejected: release CI failure')
            observed_names = {
                j['name']
                for items in jobs_by_attempt.values()
                for j in items
                if isinstance(j, dict) and isinstance(j.get('name'), str)
            }
            topology = _resolve_release_pr_validation_topology(
                observed_names - _VALIDATION_PLACEHOLDER_NAMES,
                plan['selected'],
                hosted,
            )
            if topology is None:
                if not completed:
                    return None  # Some matrix jobs may not have started yet.
                raise Refusal('checks_rejected: incomplete or ambiguous release CI jobs')
            required, causal_dependencies, placeholder_expansions = topology
            try:
                effective = ledger.resolve_effective_jobs(
                    jobs_by_attempt,
                    current_attempt=attempt,
                    required_jobs=required,
                    run_id=selected['id'],
                    expected_head_sha=selected['head_sha'],
                    producer_attempts={'validation / resolve': resolve_attempt},
                    causal_dependencies=causal_dependencies,
                    placeholder_expansions=placeholder_expansions,
                )
            except ledger.LedgerError as error:
                if not completed and 'missing' in str(error):
                    return None  # Some matrix jobs may not have started yet.
                raise Refusal('checks_rejected: ' + str(error)) from error
            latest_jobs = [effective[name] for name in sorted(effective)]
            jobs = [job for _, job in latest_jobs]
            if not completed and any(j.get('status') != 'completed' for j in jobs):
                return None
        needs = {job: {'result': 'success'} for job in ('resolve', 'base', 'classes')}
        needs['resolve']['outputs'] = {'plan': json.dumps(plan)}
        for job_att, job in latest_jobs:
            # The attempt-specific endpoint is authoritative. GitHub's documented
            # job shape omits run_attempt; check it as well when supplied.
            if (job.get('head_sha') != selected['head_sha'] or job.get('run_id') != selected['id']
                    or (attempt == 1 and job.get('run_attempt', attempt) != attempt)
                    or (attempt > 1 and (type(job.get('run_attempt', job_att)) is not int
                                         or not (1 <= job.get('run_attempt', job_att) <= attempt)))):
                raise Refusal('checks_rejected: foreign CI job identity/attempt')
            local_name = job['name'].removeprefix('validation / ')
            expected = ('skipped' if local_name in hosted and hosted[local_name] not in plan['selected']
                        else 'success')
            if job.get('status') != 'completed' or job.get('conclusion') != expected:
                raise Refusal('checks_rejected: rejected or skipped release validation ' + job['name'])
            if local_name in hosted:
                needs[local_name] = {'result': job['conclusion']}
        # Reuse the same hosted exemption/aggregate contract as CI, not a separate skip list.
        resolver.aggregate(plan, needs)
        # gh exits 1 with no JSON when no checks are formally required. The
        # diagnostic is distinct from an API/permission error; never swallow either.
        result = run_bounded(['gh', 'pr', 'checks', str(pr['number']), '--required',
                              '--json', 'name,bucket,link', '--repo', self.args.repo],
                             capture_output=True, text=True)
        if not result.stdout.strip():
            if result.returncode == 1 and result.stderr.strip().startswith('no required checks reported on the'):
                checks = []
            else:
                raise Refusal('required_status_observation: cannot read formally required checks')
        else:
            if result.returncode not in (0, 1, 8):
                raise Refusal('required_status_observation: cannot read formally required checks')
            checks = json.loads(result.stdout)
        if any(c['bucket'] in ('fail', 'cancel') for c in checks):
            raise Refusal('checks_rejected: required PR checks failed')
        if any(c['bucket'] != 'pass' for c in checks):
            return None
        verdict_mode = _required_verdict_mode(checks)
        observed = self.api('actions/runs/' + str(selected['id']))
        if any(observed.get(k) != selected.get(k) for k in
               ('head_sha', 'workflow_id', 'path', 'event', 'head_branch', 'pull_requests',
                'run_attempt', 'status', 'conclusion')):
            return None # A rerun started while the attempt jobs were being read.
        # Reconcile the complete collection too: a different run can start while
        # this run's evidence is read without changing the selected run itself.
        if self.latest_pr_run(pr, workflow) != selected:
            return None
        return [{'workflow': policy['workflow'], 'run_id': selected['id'],
                 'attempt': attempt, 'plan': plan, 'verdict_mode': verdict_mode,
                 'plan_artifact': {k: artifact[k] for k in
                     ('id', 'name', 'digest')}, 'jobs': [{k: j[k] for k in
                     ('id', 'name', 'status', 'conclusion', 'head_sha', 'run_id')} for j in jobs]}, *checks]

    def source_checks(self, source, version):
        # Disposable read-only source validation, after lineage/path admission and before
        # metadata preparation. A dirty invocation checkout contributes no bytes.
        with tempfile.TemporaryDirectory(prefix='preflight-', dir=self.directory) as temporary:
            tree = Path(temporary) / 'source'
            self.git('worktree', 'add', '--detach', tree, source)
            try:
                try:
                    for name in ('scripts/af-pin.py', '.af/af.lock', 'CHANGELOG.md',
                                 '.github/workflows/release.yml'):
                        cache_path(tree / name)
                    pin_check = ['python3', '-I', 'scripts/af-pin.py', '--check-next', version]
                    if '-rc.' not in version:
                        pin_check += ['--from', self.workspace_version(source)]
                    run(pin_check, tree)
                except (Refusal, OSError, ValueError):
                    raise Refusal(f'pin_prerequisite: prospective release {version} requires the current or previous '
                                  'non-yanked release pin and every target digest; prepare and merge a '
                                  'separate reviewed published-release pin PR using scripts/pin-release.sh '
                                  'VERSION before replanning; no pin was adopted') from None
                for command in (
                    ['python3', '-I', 'scripts/release-contract.py'],
                    ['python3', '-I', 'scripts/performance/cli.py', 'harness-digest', '--preflight'],
                ):
                    run(command, tree)
            finally:
                self.git('worktree', 'remove', '--force', tree)

    def workspace_version(self, source):
        manifest = self.blob(source, 'Cargo.toml')
        match = re.search(r'^version = "([^"]+)"', manifest, re.M)
        if not match or not RELEASE_VERSION.fullmatch(match[1]):
            raise Refusal('version_conflict: invalid workspace release version')
        return match[1]

    def require_published_source(self, source, version, tags, releases, prerelease):
        tag = 'v' + version
        release = releases.get(tag, {})
        if (tag not in tags or release.get('draft') is not False
                or release.get('prerelease') is not prerelease):
            raise Refusal('promotion_prerequisite: fetched main must contain a published ' + tag)
        commit = self.git('rev-parse', 'refs/tags/' + tag + '^{commit}')
        if self.git('merge-base', source, commit) != commit or self.workspace_version(commit) != version:
            raise Refusal('promotion_prerequisite: published tag must name matching release source on main')

    def select_version(self, source, requested):
        current = self.workspace_version(source)
        major, minor, patch, rc = RELEASE_VERSION.fullmatch(current).groups()
        tags = set(self.git('tag', '--list').splitlines())
        releases = {row['tag_name']: row for row in self.releases()}
        used = tags | releases.keys()
        base = f'{major}.{minor}.{patch}'
        selected = RELEASE_VERSION.fullmatch(requested) if requested is not None else None
        if requested is not None and not selected:
            raise Refusal('version_conflict: expected X.Y.Z or X.Y.Z-rc.N')
        stable = selected is not None and selected[4] is None
        if stable and (rc is None or requested != base):
            raise Refusal('promotion_prerequisite: stable version must match the RC on fetched main')
        if rc is None:
            self.require_published_source(source, current, tags, releases, prerelease=False)
            base = f'{major}.{minor}.{int(patch) + 1}'
            next_minor = (major, str(int(minor) + 1), '0')
            if selected is not None and selected[4] is not None and selected.groups()[:3] == next_minor:
                base = '.'.join(next_minor)
        if 'v' + base in used:
            raise Refusal('version_conflict: stable version on the selected line is already reserved')
        numbers = [int(match[1]) for tag in used
                   if (match := re.fullmatch('v' + re.escape(base) + r'-rc\.([1-9][0-9]*)', tag))]
        latest = max(numbers, default=0)
        if stable:
            if latest > int(rc):
                raise Refusal('version_conflict: a newer RC on this line is already reserved')
            self.require_published_source(source, current, tags, releases, prerelease=True)
            return requested
        latest = max(latest, int(rc or 0))
        if selected and (requested.rsplit('-rc.', 1)[0] != base or int(selected[4]) <= latest):
            raise Refusal('version_conflict: RC must be on the selected line and higher than all reserved RCs')
        return requested or f'{base}-rc.{latest + 1}'

    def new_run(self):
        if not self.path.exists() and not self.path.is_symlink():
            return
        cache_path(self.path)
        previous = load(self.path)
        if previous['plan']['repo'] != self.args.repo or previous['plan']['remote'] != self.args.remote:
            raise Refusal('foreign_state: repository differs')
        version = previous['plan']['version']
        if not isinstance(version, str) or not RELEASE_VERSION.fullmatch(version):
            raise Refusal('foreign_state: invalid archived version')
        ready = previous.get('published') is True and previous['status'] == 'ready'
        if not ready and not safe_prepublication_failure(previous, self.tree):
            raise Refusal('unfinished_run: --new requires ready publication or conclusive failed local work')
        # Admit every cleanup path before making the archive or removing anything.
        if self.tree.exists() or self.tree.is_symlink():
            cache_path(self.tree, directory=True)
            registered = self.git('worktree', 'list', '--porcelain').splitlines()
            if ('worktree ' + str(self.tree) not in registered
                    or Path(run(['git', 'rev-parse', '--git-common-dir'], self.tree)).resolve() != self.mirror.resolve()):
                raise Refusal('foreign_state: refuse candidate cleanup')
        assets = self.directory / 'assets'
        if assets.exists() or assets.is_symlink():
            cache_path(assets, directory=True)
            if not ready:
                raise Refusal('foreign_state: prepublication run has unexpected assets')
        history = self.directory / 'history'
        history.mkdir(exist_ok=True, mode=0o700)
        cache_path(history, directory=True)
        data = self.path.read_bytes()
        archive = history / (version + '-' + hashlib.sha256(data).hexdigest() + '.json')
        entries = []
        for entry in history.iterdir():
            if len(entries) == 16:
                raise Refusal('history_budget: more than sixteen archive entries; preserve evidence')
            cache_path(entry)
            load(entry)
            entries.append(entry)
        if archive.exists() or archive.is_symlink():
            cache_path(archive)
            if archive.read_bytes() != data:
                raise Refusal('archive_collision: original evidence retained; no cleanup')
        else:
            if len(entries) >= 16:
                raise Refusal('history_budget: sixteen archives retained; choose another state directory')
            # No replacement; retain the original exact receipt, including its authorization.
            os.link(self.path, archive, follow_symlinks=False)
        sync_directory(history)
        sync_directory(self.directory)
        if self.tree.exists():
            self.git('worktree', 'remove', '--force', self.tree)
        if assets.exists():
            shutil.rmtree(assets)
        self.path.unlink()
        sync_directory(self.directory)

    def plan(self, authorized):
        if self.path.exists():
            retained = load(self.path)
            p = retained['plan']
            if p['repo'] != self.args.repo or p['remote'] != self.args.remote:
                raise Refusal('identity_conflict: repository or remote differs')
            if self.args.version is not None and p['version'] != self.args.version:
                raise Refusal('version_conflict: resume never selects another version')
            if self.args.profile and p['profile'] != self.args.profile:
                raise Refusal('profile_conflict: resume retains captured validation policy')
            if self.args.source and p['source'] != self.args.source:
                raise Refusal('source_conflict: resume never retargets source')
            if authorized and self.args.version is None and '-rc.' not in p['version']:
                raise Refusal('version_conflict: specify the exact stable version or resume its authorized run')
            self.state = retained
            if authorized and not self.state['authorization']:
                self.state['authorization'] = AUTHORIZATION
                save(self.path, self.state)
            return
        for tool in ('git', 'gh', 'cargo', 'rustc', 'python3', 'minisign'):
            if not shutil.which(tool):
                raise Refusal('required_tool: install ' + tool)
        required_rust = 'rustc ' + re.search(r'channel = "([^"]+)"', (ROOT / 'rust-toolchain.toml').read_text())[1]
        if not run(['rustc', '--version']).startswith(required_rust):
            raise Refusal('rust_toolchain: activate pinned ' + required_rust)
        if self.mirror.is_symlink():
            raise Refusal('foreign_state: mirror symlink refused')
        if not self.mirror.exists():
            run(['git', '-c', 'init.templateDir=', 'init', '--bare', self.mirror])
            self.git('remote', 'add', 'origin', self.args.remote)
        elif self.git('remote', 'get-url', 'origin') != self.args.remote:
            raise Refusal('foreign_state: mirror origin differs')
        if self.git('config', '--get-all', 'remote.origin.url') != self.args.remote:
            raise Refusal('foreign_state: mirror remote differs')
        self.seed_cache()
        source = self.fetch(acquisition=True)
        if self.args.source and self.args.source != source:
            raise Refusal('authority_source_mismatch: --source must equal fetched main')
        policy, feature_digests = self.preflight(source)
        version = self.select_version(source, self.args.version)
        self.source_checks(source, version)
        branch = 'release/v' + version
        if self.git('ls-remote', 'origin', 'refs/heads/' + branch):
            raise Refusal('branch_collision: no durable matching reservation')
        existing_prs = json.loads(
            self.gh('pr', 'list', '--head', branch, '--state', 'all', '--json', 'number,state')
        )
        if any(row.get('state') != 'CLOSED' for row in existing_prs):
            raise Refusal('pr_collision: no durable matching reservation')
        profile = self.args.profile or 'fast'
        self.state = {'schema': SCHEMA, 'plan': {
            'repo': self.args.repo, 'remote': self.args.remote, 'source': source,
            'version': version, 'branch': branch, 'policy': policy,
            'profile': profile, 'executor': digest((ROOT / 'scripts/dev-release.py').read_text()),
            'date': time.strftime('%Y-%m-%d', time.gmtime()),
            'signing_readiness': 'unavailable locally; protected publication runner verifies key usability',
            'main_policy': ('require active required-status ruleset with at most the owner pull_request '
                            'bypass; refuse main movement; verify merged tree and ancestry'),
        }, 'authorization': AUTHORIZATION if authorized else None,
            'created': int(time.time()), 'receipts': {}, 'stage': 'preflight', 'status': 'planned'}
        self.state['pin'] = {'state': self.pin_readiness, 'url': None}
        self.state['identity'] = digest(self.state['plan'])
        self.receipt('preflight', 'planned', source=source, checks=['release-contract', 'harness-digest'],
                     features=feature_digests,
                     planned_paths=list(ALLOWED) + ['changelog.d/*', 'fixtures/performance/kernel-measure/*'])

    def unchanged_main(self):
        if self.fetch() != self.state['plan']['source']:
            raise Refusal('stale_main: approved source retained; create a separate reviewed plan, never rebase this run')

    def prepare(self):
        p = self.state['plan']
        if 'candidate' in self.state:
            if self.git('rev-parse', self.state['candidate'] + '^{tree}') != self.state['candidate_tree']:
                raise Refusal('candidate_conflict: recorded tree differs')
            return
        self.unchanged_main()
        # Check all intended paths and feature inclusion BEFORE materialization.
        self.preflight(p['source'])
        if self.tree.exists():
            # Before sealing, all files in this registered worktree are reconstructible.
            # Never delete an unregistered or redirected directory on restart.
            common = Path(run(['git', 'rev-parse', '--git-common-dir'], self.tree)).resolve()
            if common != self.mirror.resolve() or self.tree.is_symlink():
                raise Refusal('foreign_state: candidate is not this run worktree')
            self.git('worktree', 'remove', '--force', self.tree)
        self.receipt('preparation', 'intent', source=p['source'])
        self.git('config', 'core.hooksPath', '/dev/null')
        self.git('worktree', 'add', '--detach', self.tree, p['source'])
        manifest = self.tree / 'Cargo.toml'
        manifest.write_text(re.sub(r'^version = "[^"]+"', 'version = "' + p['version'] + '"',
                                   manifest.read_text(), count=1, flags=re.M))
        run(['cargo', 'update', '--workspace', '--offline', '--quiet'], self.tree)
        run(['python3', '-I', 'scripts/release-contract.py', '--prepare', p['source']], self.tree)
        section = ('## [%s] - %s\n\n### Authority compatibility\n\n%s\n\n### Changes\n\n'
                   '- Release of reviewed source `%s`; collected change notes follow.\n' %
                   (p['version'], p['date'], p['policy']['compatibility'], p['source']))
        run(['python3', 'scripts/changelog-notes.py', '--write-release', section], self.tree)
        run(['python3', '-I', 'scripts/performance/cli.py', 'harness-digest',
             '--prepare-release', p['source']], self.tree)
        changed = run(['git', 'diff', '--name-only', p['source']], self.tree).splitlines()
        if any(path not in ALLOWED and not path.startswith(('changelog.d/', 'fixtures/performance/kernel-measure/'))
               for path in changed):
            raise Refusal('path_guard: preparation changed undeclared paths')
        run(['git', 'add', '--', *ALLOWED, 'changelog.d', 'fixtures/performance/kernel-measure'], self.tree)
        # commit-tree has no hooks and uses pinned timestamps; crashes reproduce one ID.
        tree_id = run(['git', 'write-tree'], self.tree)
        timestamp = self.git('show', '-s', '--format=%cI', p['source'])
        environment = {'GIT_AUTHOR_NAME': 'Afactory Release',
                       'GIT_AUTHOR_EMAIL': 'release@afactory.invalid',
                       'GIT_COMMITTER_NAME': 'Afactory Release',
                       'GIT_COMMITTER_EMAIL': 'release@afactory.invalid',
                       'GIT_AUTHOR_DATE': timestamp, 'GIT_COMMITTER_DATE': timestamp}
        candidate = run(['git', 'commit-tree', tree_id, '-p', p['source'],
                         '-m', 'release: v' + p['version']], self.tree, git_env=environment)
        self.git('update-ref', 'refs/af-release/candidate', candidate)
        run(['git', 'reset', '--hard', candidate], self.tree)
        self.state['candidate'] = candidate
        self.state['candidate_tree'] = tree_id
        self.receipt('preparation', 'complete', paths=changed)

    def validate(self):
        p = self.state['plan']
        key = digest([self.state['candidate'], p['policy']['validation'], sys.version,
                      run(['rustc', '--version']), run(['cargo', '--version']), platform.platform(),
                      {k: os.environ.get(k) for k in ('RUSTFLAGS', 'RUSTDOCFLAGS', 'CARGO_BUILD_TARGET',
                       'CC', 'CXX', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG')}])
        previous = self.state['receipts'].get('validation', {})
        if (run(['git', 'status', '--porcelain'], self.tree)
                or run(['git', 'rev-parse', 'HEAD'], self.tree) != self.state['candidate']):
            raise Refusal('candidate_dirty: validation requires sealed candidate')
        if previous.get('status') == 'complete' and previous.get('key') == key:
            return
        self.receipt('validation', 'intent', key=key)
        commands = []
        for command in validation_commands(p['policy'], self.tree):
            output = run(command, self.tree)
            commands.append({'argv': command, 'exit': 0, 'stdout_sha256': hashlib.sha256(output.encode()).hexdigest()})
        if run(['git', 'status', '--porcelain'], self.tree):
            raise Refusal('candidate_dirty: check modified source')
        self.receipt('validation', 'complete', key=key, commands=commands)

    def find_pr(self):
        p = self.state['plan']
        rows = json.loads(self.gh('pr', 'list', '--head', p['branch'], '--state', 'all',
                                  '--json', 'number,url,state,isDraft,headRefOid,baseRefName,mergeCommit,isCrossRepository,labels'))
        rows = [row for row in rows
                if row.get('state') != 'CLOSED' or row.get('headRefOid') == self.state['candidate']]
        if len(rows) > 1:
            raise Refusal('pr_collision: multiple PRs')
        if rows:
            row = rows[0]
            if (row['headRefOid'] != self.state['candidate'] or row['baseRefName'] != 'main'
                    or row['isCrossRepository']):
                raise Refusal('pr_collision: foreign head or base')
            selected = {label['name'] for label in row['labels']
                        if label['name'].startswith(('release:', 'test:', 'no-'))}
            is_draft = bool(row.get('isDraft'))
            if p['profile'] == 'fast':
                allowed = (set(), {'release:fast'})
            elif is_draft:
                # A full-profile PR is created as draft without labels, then labeled and
                # marked ready so CI runs once on ready_for_review without opened/labeled races.
                allowed = (set(), {'release:full'})
            else:
                allowed = ({'release:full'},)
            if selected not in allowed:
                raise Refusal('profile_conflict: release PR labels differ from captured validation policy')
            if row['state'] == 'CLOSED':
                raise Refusal('pr_closed: operator action required')
            return row
        return None

    def execute(self):
        p = self.state['plan']
        if self.state['authorization'] != AUTHORIZATION:
            raise Refusal('authorization: invoke rc once to authorize the exact plan')
        if p['executor'] != digest((ROOT / 'scripts/dev-release.py').read_text()):
            raise Refusal('executor_changed: resume with the exact reviewed controller')
        helper = 'scripts/release-observation.py'
        if self.blob(p['source'], helper) != (ROOT / helper).read_text().strip():
            raise Refusal('authority_source_mismatch: release metadata reader must match captured source')
        self.verify_devrec_source(p['source'])
        self.verify_validation_source(p['source'], p['policy'])
        tags = self.git('ls-remote', 'origin', 'refs/tags/v' + p['version'])
        if tags:
            prior_pr = self.find_pr() if self.state.get('candidate') else None
            if not prior_pr or prior_pr['state'] != 'MERGED':
                raise Refusal('tag_collision: reserved version was tagged before this release merged')
        self.prepare()
        self.validate()
        remote = self.reconcile_branch()
        pr = self.find_pr()
        if not pr or pr['state'] != 'MERGED':
            self.unchanged_main()
            if not pr:
                self.select_version(p['source'], p['version'])
            # Recheck absence after PR, main and version lookups, before recording intent.
            if not remote and not self.reconcile_branch():
                self.push_branch()
                if self.remote_branch() != self.state['candidate']:
                    raise Refusal('branch_ambiguous: reconcile with resume')
            self.receipt('branch', 'complete', commit=self.state['candidate'],
                         creation=branch_creation_key(self.state))
            self.branch_output_path().unlink(missing_ok=True)
            if not pr:
                self.receipt('pr', 'intent')
                # An unlabeled fast PR already emits a single opened event. For full
                # profile, create as draft (CI skips draft release/* PRs), attach
                # release:full, then mark ready so exactly one full CI run starts.
                create_flags = ['--draft'] if p['profile'] == 'full' else []
                self.gh('pr', 'create', '--base', 'main', '--head', p['branch'],
                        '--title', 'release: v' + p['version'], *create_flags,
                        '--body', 'Release identity `' + self.state['identity'] + '`; exact source `' +
                        p['source'] + '`.\n\n' + p['policy']['compatibility'] +
                        '\n\nValidation profile: ' + p['profile'] + '; platform/archive/signature checks remain mandatory. Pin adoption is separate.')
                pr = self.find_pr()
                if not pr:
                    raise Refusal('pr_ambiguous: reconcile with resume')
            if pr.get('isDraft'):
                if (p['profile'] == 'full'
                        and 'release:full' not in {label['name'] for label in pr['labels']}):
                    self.gh('pr', 'edit', str(pr['number']), '--add-label', 'release:full')
                self.gh('pr', 'ready', str(pr['number']))
                pr = self.find_pr()
                if not pr or pr.get('isDraft'):
                    raise Refusal('pr_ambiguous: reconcile with resume')
            self.receipt('pr', 'complete', url=pr['url'], number=pr['number'])
            checks = self.pr_checks(pr)
            if checks is None:
                self.receipt('checks', 'waiting', next='waiting for exact release CI and required checks; resume if stopped', url=pr['url'])
                return
            self.receipt('checks', 'complete', checks=checks)
            # A successful merge request can precede its observable result. Poll
            # the PR instead of submitting that acknowledged effect again.
            merge_receipt = self.state['receipts'].get('merge', {})
            if (merge_receipt.get('status') == 'waiting'
                    and merge_receipt.get('commit') == self.state['candidate']):
                self.receipt('merge', 'waiting', number=pr['number'], url=pr['url'],
                             commit=self.state['candidate'],
                             next='waiting for acknowledged merge; resume if stopped')
                return
            self.unchanged_main()
            self.select_version(p['source'], p['version'])
            self.merge_prerequisite()
            merge_method = getattr(self.args, 'merge_method', 'squash') or 'squash'
            self.receipt('merge', 'intent', number=pr['number'], merge_method=merge_method)
            if merge_method == 'merge-queue':
                # SHA-preserving merge queue: enqueue with merge-commit method (never squash/rebase).
                self.gh('pr', 'merge', str(pr['number']), '--auto', '--merge',
                        '--match-head-commit', self.state['candidate'])
            elif merge_method == 'ff-only':
                # SHA-preserving fast-forward promotion while main == source.
                self.git('push', 'origin', self.state['candidate'] + ':refs/heads/main')
            else:
                self.gh('pr', 'merge', str(pr['number']), '--squash', '--match-head-commit', self.state['candidate'])
            pr = self.find_pr()
            if not pr or pr['state'] != 'MERGED':
                self.receipt('merge', 'waiting', commit=self.state['candidate'],
                             next='waiting to reconcile merge; resume if stopped')
                return
        if self.state['receipts'].get('branch', {}).get('status') != 'complete':
            raise Refusal('branch_collision: merged release PR has no verified branch creation')
        merged = pr['mergeCommit']['oid']
        self.fetch()
        if (self.git('rev-parse', merged + '^{tree}') != self.state['candidate_tree']
                or self.git('show', '-s', '--format=%P', merged).split()[:1] != [p['source']]):
            raise Refusal('merge_source_conflict: merged bytes/lineage differ; evidence cannot be reused')
        self.state['merged'] = merged
        self.state['commit_identities'] = {
            'pr_head_sha': self.state.get('candidate'),
            'synthetic_merge_sha': None,
            'merge_group_sha': merged if (getattr(self.args, 'merge_method', 'squash') == 'merge-queue') else None,
            'landed_sha': merged,
            'peeled_tag_sha': None,
        }
        self.receipt('merge', 'complete', commit=merged, url=pr['url'],
                     sha_preserved=(merged == self.state.get('candidate')))
        self.artifacts()

    def publication_runs(self):
        runs = self.api('actions/workflows/release.yml/runs?head_sha=' + self.state['merged'])['workflow_runs']
        return [r for r in runs if r['head_sha'] == self.state['merged']]

    def publication_jobs_pass(self, release_run):
        jobs = self.api('actions/runs/' + str(release_run['id']) + '/jobs?per_page=100')['jobs']
        # The pin-only job is downstream of publication and has independent policy.
        release_jobs = [j for j in jobs if j.get('name') not in PIN_JOB_NAMES]
        failed = [j['name'] for j in release_jobs
                  if j.get('conclusion') in ('failure', 'cancelled', 'timed_out',
                                             'action_required', 'startup_failure', 'stale')]
        if failed:
            raise Refusal('release_workflow_failed: ' + ', '.join(failed) +
                          '; inspect release workflow run ' + str(release_run['id']))
        is_prerelease = '-rc.' in self.state['plan']['version']
        published = _publication_topology_passed(release_jobs, is_prerelease=is_prerelease)
        if release_run.get('status') == 'completed' and not published:
            raise Refusal('release_workflow_failed: completed run ' + str(release_run['id']) +
                          ' has no successful publication join; inspect workflow prerequisites')
        return published

    def artifacts(self):
        self.state['published'] = False
        self.receipt('publication', 'reconciling')
        p = self.state['plan']
        tag = 'v' + p['version']
        runs = self.publication_runs()
        # The latest attempt owns progress. A prior failed run must not poison an
        # explicit operator rerun; signed provenance still selects its exact run below.
        publication_passed = bool(runs) and self.publication_jobs_pass(
            max(runs, key=lambda r: (r['id'], r.get('run_attempt', 1))))
        refs = self.git('ls-remote', 'origin', 'refs/tags/' + tag, 'refs/tags/' + tag + '^{}').splitlines()
        if not refs:
            self.receipt('publication', 'waiting', next='release workflow must tag/build/check/sign/publish')
            return
        commit = next((r.split()[0] for r in refs if r.endswith('^{}')), refs[0].split()[0])
        if commit != self.state['merged']:
            raise Refusal('tag_collision: release tag names another commit')
        releases = self.releases(retry_delays=observation.PUBLICATION_RETRY_DELAYS)
        release = next((r for r in releases if r['tag_name'] == tag), None)
        if release is None or release['draft']:
            self.receipt('publication', 'waiting', next='wait for protected signing/publication runner')
            return
        if not publication_passed:
            self.receipt('publication', 'waiting', next='require successful exact-source release workflow', url=release['html_url'])
            return
        names = {'af-' + tag + '-' + target + '.tar.gz' for target in p['policy']['targets']}
        names.update(('SHA256SUMS', 'SHA256SUMS.minisig', 'release-provenance.json'))
        if not names.issubset({a['name'] for a in release['assets']}):
            raise Refusal('incomplete_artifacts: required signed platform assets absent')
        assets = self.directory / 'assets'
        assets.mkdir(exist_ok=True)
        self.receipt('publication', 'intent', url=release['html_url'])
        for name in sorted(names):
            # Read back public bytes, never trust presence or API digest alone.
            self.gh('release', 'download', tag, '--pattern', name, '--dir', assets, '--clobber')
        run(['minisign', '-V', '-q', '-m', assets / 'SHA256SUMS',
             '-x', assets / 'SHA256SUMS.minisig',
             '-p', self.tree / 'crates/af/keys/release.pub'])
        sums = {}
        for line in (assets / 'SHA256SUMS').read_text().splitlines():
            checksum, name = line.split()
            if name in sums or not re.fullmatch('[0-9a-f]{64}', checksum):
                raise Refusal('checksum_format: invalid or duplicate checksum')
            sums[name] = checksum
        for name in names - {'SHA256SUMS', 'SHA256SUMS.minisig'}:
            if hashlib.sha256((assets / name).read_bytes()).hexdigest() != sums.get(name):
                raise Refusal('artifact_digest: signed checksum mismatch')
        if set(sums) != names - {'SHA256SUMS', 'SHA256SUMS.minisig'}:
            raise Refusal('checksum_inventory: signed asset set differs from expected platforms/provenance')
        provenance = json.loads((assets / 'release-provenance.json').read_text())
        if (set(provenance) != {'schema', 'version', 'source', 'repository', 'run_id'}
                or provenance['schema'] != 'af.release-provenance/1'
                or provenance['version'] != p['version']
                or provenance['source'] != self.state['merged']
                or provenance['repository'] != p['repo']):
            raise Refusal('artifact_provenance: signed version/source/repository mismatch')
        # Signed provenance names the original signing run. The successful protected
        # publication join above can restore its immutable bundle in a later run.
        if not any(r['head_sha'] == self.state['merged'] and str(r['id']) == str(provenance['run_id'])
                   for r in runs):
            self.receipt('publication', 'waiting', next='require successful exact-source release workflow', url=release['html_url'])
            return
        pins = json.loads(self.gh('pr', 'list', '--head', 'release/pin-' + tag, '--state', 'all',
                                   '--json', 'url,state'))
        self.state['published'] = True
        self.state['pin'] = pins[0] if len(pins) == 1 else self.state.get('pin', {'state': 'PENDING', 'url': None})
        self.receipt('publication', 'ready', url=release['html_url'], checksums=sums,
                     next=('test RC; ' if '-rc.' in p['version'] else '') + 'review pin-only PR separately')

    def drive(self):
        while True:
            remaining()
            self.state.pop('failure', None)
            self.execute()
            if self.state['status'] == 'ready' or self.args.step:
                return
            time.sleep(min(self.args.poll_interval, remaining()))

    def stopped(self, reason):
        if self.state and self.state['status'] != 'ready':
            self.state.pop('failure', None)
            stage = self.state['stage']
            # Do not erase a reusable successful receipt if the interruption
            # occurred between stages (for example just after local validation).
            while (self.state['receipts'].get(stage, {}).get('status') == 'complete'
                   and stage != STAGES[-1]):
                stage = STAGES[STAGES.index(stage) + 1]
            previous = self.state['receipts'].get(stage, {})
            details = {key: value for key, value in previous.items()
                       if key not in ('status', 'at', 'next')}
            self.receipt(stage, 'waiting', **details,
                         next=reason + '; resume this exact run to reconcile and continue')



def display(state, style):
    if 'plan' not in state:
        print(json.dumps(state, sort_keys=True) if style == 'json' else
              'Release: ' + state['status'] + '; ' + state['next'])
        return
    if style == 'json':
        print(json.dumps(state, sort_keys=True))
        return
    print('| Stage | Status | Elapsed (s) | Next action / URL |')
    print('| --- | --- | ---: | --- |')
    for stage, receipt in state['receipts'].items():
        print('| %s | %s | %s | %s |' % (stage, receipt['status'],
              max(0, receipt['at'] - state['created']), receipt.get('next', receipt.get('url', ''))))
    print('\nVersion: `%s`; source: `%s`; publication: **%s**; pin: **%s**.' %
          (state['plan']['version'], state['plan']['source'],
           'ready' if state.get('published') else state['status'], state.get('pin', {}).get('state', 'PENDING')))
    if state.get('failure'):
        print('\nFailure: ' + state['failure'])


def load_release_manifest():
    spec = importlib.util.spec_from_file_location(
        'release_manifest', Path(__file__).resolve().with_name('release-manifest.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('command', choices=('rc', 'plan', 'status', 'resume', 'manifest'))
    parser.add_argument('--repo', required=True, help='explicit GitHub OWNER/REPO')
    parser.add_argument('--remote', help='credential-free Git URL; defaults to GitHub HTTPS')
    parser.add_argument('--state', '--state-dir', dest='state', type=Path,
                        help='owned private directory outside source')
    parser.add_argument('--profile', choices=('fast', 'full'), help='hosted CI validation profile (default fast)')
    parser.add_argument('--merge-method', choices=('squash', 'merge-queue', 'ff-only'), default='squash',
                        help='release PR promotion method (default squash; merge-queue/ff-only preserve exact SHA)')
    parser.add_argument('--source', help='optional required exact fetched main SHA')
    parser.add_argument('--version', help='exact RC version or explicit stable promotion')
    parser.add_argument('--format', choices=('json', 'markdown'), default='markdown')
    parser.add_argument('--new', action='store_true', help='archive ready or conclusively failed prepublication run and plan separately')
    parser.add_argument('--timeout', type=int, default=21600,
                        help='driver time limit in seconds, including commands (default 21600)')
    parser.add_argument('--poll-interval', type=int, default=30,
                        help='seconds between reconciliations, 1..300 (default 30)')
    parser.add_argument('--step', action='store_true', help='explicit single reconciliation without driving')
    parser.add_argument('--watch', action='store_true', help='read-only status refresh')
    parser.add_argument('--provisional', action='store_true',
                        help='manifest only: allow unsigned source rehearsal before publication')
    parser.add_argument('--receipts-dir', type=Path,
                        help='manifest only: directory containing GA 01/06/11/18/20/21 receipts')
    parser.add_argument('--baseline-source-sha',
                        help='manifest only: optional baseline SHA for GA 01 receipt')
    parser.add_argument('--grant', type=Path,
                        help='manifest only: explicit spend and signing authority grant JSON')
    parser.add_argument('--native-reference-report', type=Path,
                        help='manifest only: verified afl/ext-test-report@1 proving refreshed lock')
    parser.add_argument('--pin-mode', choices=('prospective', 'exact'), default='prospective',
                        help='manifest only: lock verification mode (default prospective)')
    parser.add_argument('--emit-inputs-dir', type=Path,
                        help='manifest only: output directory for GA 11/12/25/28/32 inputs')
    parser.add_argument('--output', type=Path,
                        help='manifest only: optional extra path to write manifest JSON')
    parser.add_argument('--require-cut-gate', action='store_true',
                        help='manifest only: require signed bundle, all 6 upstream receipts, and grant')
    parser.add_argument('--resume-manifest', action='store_true',
                        help='manifest only: refuse manifest drift during resume')
    parser.add_argument('--now-utc',
                        help='manifest only: explicit UTC clock YYYY-MM-DDTHH:MM:SSZ for grant expiry')
    args = parser.parse_args()
    if not 1 <= args.timeout <= 86400 or not 1 <= args.poll_interval <= 300:
        parser.error('--timeout must be 1..86400; --poll-interval must be 1..300')
    if (args.step and args.command not in ('rc', 'resume')) or (args.watch and args.command != 'status'):
        parser.error('--step requires rc/resume; --watch requires status')
    if args.new and args.command not in ('plan', 'rc'):
        parser.error('--new is only valid with plan or rc')
    manifest_only = (
        args.provisional or args.receipts_dir is not None or args.baseline_source_sha is not None
        or args.grant is not None or args.native_reference_report is not None
        or args.pin_mode != 'prospective' or args.emit_inputs_dir is not None
        or args.output is not None or args.require_cut_gate or args.resume_manifest
        or args.now_utc is not None
    )
    if manifest_only and args.command != 'manifest':
        parser.error('manifest options are only valid with the manifest command')
    if not re.fullmatch(r'[A-Za-z0-9-]+/[A-Za-z0-9_.-]+', args.repo):
        parser.error('--repo must be OWNER/REPO')
    args.remote = args.remote or 'https://github.com/' + args.repo + '.git'
    if not (args.remote == 'https://github.com/' + args.repo + '.git' or Path(args.remote).is_absolute()):
        parser.error('--remote must be matching credential-free GitHub HTTPS or an explicit local Git remote')
    directory = (args.state or Path(os.getenv('XDG_STATE_HOME', str(Path.home() / '.local/state'))) /
                 'afactory-release' / args.repo.replace('/', '--')).absolute()
    if directory.is_symlink():
        parser.error('state path must have no symlink components')
    directory = directory.resolve()
    if directory == ROOT or ROOT in directory.parents:
        parser.error('state must be outside source')
    controller = Controller(args, directory)
    def interrupt(_signum, _frame):
        raise KeyboardInterrupt()
    signal.signal(signal.SIGTERM, interrupt)
    global DRIVER_DEADLINE
    if args.command in ('plan', 'rc', 'resume', 'manifest'):
        DRIVER_DEADLINE = time.monotonic() + args.timeout
    try:
        if args.command == 'status':
            while True:
                display(load(controller.path) if controller.path.exists() else initial_status(directory), args.format)
                if not args.watch:
                    return 0
                time.sleep(2)
        with lease(directory):
            try:
                if args.command == 'manifest':
                    if not controller.path.exists():
                        raise Refusal('missing_run: plan or cut first')
                    run_state = load(controller.path)
                    plan = run_state['plan']
                    if plan['repo'] != args.repo or plan['remote'] != args.remote:
                        raise Refusal('identity_conflict: repository or remote differs')
                    if args.version is not None and plan['version'] != args.version:
                        raise Refusal('version_conflict: manifest reservation holds version ' + plan['version'])
                    if args.source and plan['source'] != args.source:
                        raise Refusal('source_conflict: manifest reservation holds source ' + plan['source'])
                    if controller.blob(plan['source'], 'scripts/release-manifest.py') != (
                            ROOT / 'scripts/release-manifest.py').read_text().strip():
                        raise Refusal('authority_source_mismatch: fetched source must contain reviewed scripts/release-manifest.py')
                    release_manifest = load_release_manifest()
                    try:
                        payload = release_manifest.build_from_controller_state(
                            directory,
                            run_state,
                            provisional=args.provisional,
                            pin_mode=args.pin_mode,
                            receipts_dir=args.receipts_dir,
                            baseline_source_sha=args.baseline_source_sha,
                            grant_path=args.grant,
                            require_cut_gate=args.require_cut_gate,
                            now_utc=args.now_utc,
                            native_reference_report=args.native_reference_report,
                            emit_inputs_dir=args.emit_inputs_dir,
                            resume_only=args.resume_manifest,
                            output_path=args.output,
                            hold_lease=False,
                        )
                    except release_manifest.ManifestError as error:
                        raise Refusal(str(error)) from error
                    print(json.dumps(payload, sort_keys=True) if args.format == 'json'
                          else release_manifest.render_markdown(payload))
                    return 0
                check_gh_capabilities()
                if args.new:
                    controller.new_run()
                if args.command == 'resume' and not controller.path.exists():
                    raise Refusal('missing_run: plan or cut first')
                controller.plan(args.command == 'rc')
                if args.command in ('rc', 'resume'):
                    controller.drive()
                display(controller.state, args.format)
            except (DriverTimeout, KeyboardInterrupt) as error:
                reason = 'driver_timeout' if isinstance(error, DriverTimeout) else 'operator_interrupted'
                if args.command == 'manifest':
                    print('release: ' + reason + '; manifest interrupted (controller reservation retained)',
                          file=sys.stderr)
                    return 124 if isinstance(error, DriverTimeout) else 130
                controller.stopped(reason)
                if controller.state:
                    display(controller.state, args.format)
                print('release: ' + reason + ('; resume retains exact authorization' if controller.state else
                      '; initialization incomplete; retry plan or rc (no plan or authorization retained)'), file=sys.stderr)
                return 124 if isinstance(error, DriverTimeout) else 130
        return 0
    except KeyboardInterrupt:
        return 130
    except (Refusal, OSError, ValueError, KeyError, subprocess.TimeoutExpired) as error:
        message = str(error) if isinstance(error, Refusal) else 'prerequisite_or_state: ' + type(error).__name__
        if controller.state:
            controller.state['failure'] = message
            controller.state['status'] = 'failed'
            save(controller.path, controller.state)
        print('release: ' + message, file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
