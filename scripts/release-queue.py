#!/usr/bin/env python3
"""Durable GraphQL CAS release queue, singleton executor fencing, and reconciliation (stdlib only)."""
import argparse
import base64
import datetime as dt
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import urllib.error
import urllib.request

sys.dont_write_bytecode = True

STATE_REF = 'refs/af-release/state'
LEASE_SCHEMA = 'af.release-lease/1'
INTENT_SCHEMA = 'af.release-intent/1'
RECONCILE_REPORT_SCHEMA = 'af.release-reconcile-report/1'
SINGLETON_CONCURRENCY_GROUP = 'release-executor-singleton'
RECONCILE_CONCURRENCY_GROUP = 'release-reconcile-singleton'
DEFAULT_LEASE_TTL_SECONDS = 300
DEFAULT_STALLED_TRIGGER_SECONDS = 120
MAX_PARENT_CHAIN_DEPTH = 256

COMMIT_IDENTITY_FIELDS = (
    'pr_head_sha',
    'synthetic_merge_sha',
    'merge_group_sha',
    'landed_sha',
    'peeled_tag_sha',
)

INTENT_STATES = (
    'Queued',
    'Validating',
    'Attested',
    'Merging',
    'Tagging',
    'Signing',
    'Qualifying',
    'Publishing',
    'Published',
    'Pinning',
    'Completed',
    'Failed',
    'Cancelled',
)
TERMINAL_STATES = frozenset({'Completed', 'Failed', 'Cancelled'})
EXTERNAL_EFFECTS = ('tag', 'release_draft', 'release_publish', 'pin_pr')
ZERO_OID = '0' * 40

# True atomic compare-and-swap via GitHub GraphQL updateRefs(beforeOid).
# REST PATCH /git/refs/... (force: false) only checks fast-forward ancestry and is never used.
GRAPHQL_GET_STATE_QUERY = """
query GetReleaseState($owner: String!, $name: String!, $refName: String!) {
  repository(owner: $owner, name: $name) {
    id
    ref(qualifiedName: $refName) {
      target {
        ... on Commit {
          oid
          parents(first: 2) {
            totalCount
            nodes { oid }
          }
          tree {
            oid
            entries {
              name
              type
              object {
                ... on Blob { text }
                ... on Tree {
                  entries {
                    name
                    type
                    object {
                      ... on Blob { text }
                    }
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}
""".strip()

GRAPHQL_CREATE_REF_MUTATION = """
mutation CreateReleaseStateRef($repositoryId: ID!, $refName: String!, $oid: GitObjectID!) {
  createRef(input: {
    repositoryId: $repositoryId,
    name: $refName,
    oid: $oid
  }) {
    ref {
      name
      target { oid }
    }
  }
}
""".strip()

GRAPHQL_UPDATE_REFS_CAS_MUTATION = """
mutation UpdateReleaseStateRefCAS($repositoryId: ID!, $refName: GitRefname!, $afterOid: GitObjectID!, $beforeOid: GitObjectID!) {
  updateRefs(input: {
    repositoryId: $repositoryId,
    refUpdates: [{
      name: $refName,
      afterOid: $afterOid,
      beforeOid: $beforeOid,
      force: false
    }]
  }) {
    clientMutationId
  }
}
""".strip()


class ReleaseQueueError(RuntimeError):
    """Base error for durable release queue operations."""


class CASConflictError(ReleaseQueueError):
    """Conditional write rejected because beforeOid did not match current ref tip."""


class ParentChainError(ValueError):
    """State ref violates immutable single-parent linear history invariant."""


class LeaseHeldError(ReleaseQueueError):
    """Another active, unexpired holder owns the repository release lease."""


class StaleLeaseError(ReleaseQueueError):
    """Caller's lease expired or fencing_epoch was superseded."""


class FencingError(ReleaseQueueError):
    """External side effect refused due to conflicting remote state or broken fencing."""


def utc_now():
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def format_iso(ts):
    if ts.tzinfo is None:
        ts = ts.replace(tzinfo=dt.timezone.utc)
    return ts.astimezone(dt.timezone.utc).replace(microsecond=0).isoformat().replace('+00:00', 'Z')


def parse_iso(value):
    if not isinstance(value, str) or not value:
        raise ValueError(f'invalid ISO timestamp: {value!r}')
    normalized = value[:-1] + '+00:00' if value.endswith('Z') else value
    parsed = dt.datetime.fromisoformat(normalized)
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=dt.timezone.utc)
    return parsed.astimezone(dt.timezone.utc)


def _is_git_sha(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[0-9a-f]{40}', value))


def _is_repo(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+', value))


def _is_intent_id(value):
    return isinstance(value, str) and bool(re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', value))


def _canonical_json(obj):
    return json.dumps(obj, indent=2, sort_keys=True) + '\n'


def default_commit_identities(overrides=None):
    identities = {field: None for field in COMMIT_IDENTITY_FIELDS}
    if overrides:
        for key, value in overrides.items():
            if key not in identities:
                raise ValueError(f'unknown commit identity field: {key!r}')
            if value is not None and not _is_git_sha(value):
                raise ValueError(f'invalid SHA for {key}: {value!r}')
            identities[key] = value
    return identities


def default_operations():
    return {
        'tag': {'status': 'pending', 'sha': None, 'updated_at': None},
        'release_draft': {'status': 'pending', 'release_id': None, 'updated_at': None},
        'release_publish': {'status': 'pending', 'url': None, 'updated_at': None},
        'pin_pr': {'status': 'pending', 'number': None, 'url': None, 'updated_at': None},
    }


def validate_lease(lease):
    if lease is None:
        return None
    required = {
        'schema', 'active', 'holder_id', 'intent_id', 'lease_token',
        'fencing_epoch', 'acquired_at', 'heartbeat_at', 'expires_at',
    }
    if not isinstance(lease, dict) or set(lease) != required:
        raise ValueError('invalid af.release-lease/1 shape')
    if lease['schema'] != LEASE_SCHEMA:
        raise ValueError('unsupported lease schema')
    if type(lease['active']) is not bool:
        raise ValueError('lease.active must be boolean')
    if type(lease['fencing_epoch']) is not int or lease['fencing_epoch'] < 0:
        raise ValueError('lease.fencing_epoch must be a non-negative integer')
    if lease['active']:
        if not isinstance(lease['holder_id'], str) or not lease['holder_id']:
            raise ValueError('active lease requires holder_id')
        if not _is_intent_id(lease['intent_id']):
            raise ValueError('active lease requires valid intent_id')
        if not isinstance(lease['lease_token'], str) or len(lease['lease_token']) < 16:
            raise ValueError('active lease requires lease_token')
        if lease['fencing_epoch'] < 1:
            raise ValueError('active lease requires fencing_epoch >= 1')
        parse_iso(lease['acquired_at'])
        parse_iso(lease['heartbeat_at'])
        parse_iso(lease['expires_at'])
    return lease


def validate_intent(intent):
    required = {
        'schema', 'intent_id', 'repository', 'version', 'tag', 'channel',
        'profile', 'state', 'commit_identities', 'pr_number', 'active_run',
        'operations', 'created_at', 'updated_at', 'last_trigger_at', 'history',
    }
    if not isinstance(intent, dict) or set(intent) != required:
        raise ValueError('invalid af.release-intent/1 shape')
    if intent['schema'] != INTENT_SCHEMA:
        raise ValueError('unsupported intent schema')
    if not _is_intent_id(intent['intent_id']):
        raise ValueError('invalid intent_id')
    if not _is_repo(intent['repository']):
        raise ValueError('invalid intent repository')
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+(?:-rc\.[1-9][0-9]*)?', intent['version'] or ''):
        raise ValueError('invalid intent version')
    if intent['tag'] != 'v' + intent['version']:
        raise ValueError('intent tag disagrees with version')
    expected_channel = 'rc' if '-rc.' in intent['version'] else 'stable'
    if intent['channel'] != expected_channel:
        raise ValueError('intent channel disagrees with version')
    if intent['profile'] not in ('fast', 'full', 'custom'):
        raise ValueError('invalid intent profile')
    if intent['state'] not in INTENT_STATES:
        raise ValueError(f'invalid intent state: {intent["state"]!r}')
    default_commit_identities(intent['commit_identities'])
    if intent['pr_number'] is not None and (type(intent['pr_number']) is not int or intent['pr_number'] < 1):
        raise ValueError('invalid intent pr_number')
    ops = intent['operations']
    if not isinstance(ops, dict) or set(ops) != set(EXTERNAL_EFFECTS):
        raise ValueError('invalid intent operations map')
    for name, op in ops.items():
        if not isinstance(op, dict) or op.get('status') not in ('pending', 'in_progress', 'completed', 'failed'):
            raise ValueError(f'invalid status for operation {name}')
    parse_iso(intent['created_at'])
    parse_iso(intent['updated_at'])
    if intent['last_trigger_at'] is not None:
        parse_iso(intent['last_trigger_at'])
    if not isinstance(intent['history'], list):
        raise ValueError('intent history must be a list')
    return intent


def parse_state_files(files):
    """Deserialize lease.json and intents/*.json from a path -> text mapping."""
    lease = None
    intents = {}
    for path, text in sorted(files.items()):
        if path == 'lease.json':
            lease = validate_lease(json.loads(text))
        elif path.startswith('intents/') and path.endswith('.json'):
            intent = validate_intent(json.loads(text))
            expected_path = f"intents/{intent['intent_id']}.json"
            if path != expected_path:
                raise ValueError(f'intent file path mismatch: {path} != {expected_path}')
            intents[intent['intent_id']] = intent
        else:
            raise ValueError(f'unexpected file in {STATE_REF}: {path}')
    return lease, intents


def serialize_state_files(lease, intents):
    files = {}
    if lease is not None:
        validate_lease(lease)
        files['lease.json'] = _canonical_json(lease)
    for intent_id, intent in sorted(intents.items()):
        validate_intent(intent)
        if intent['intent_id'] != intent_id:
            raise ValueError('intent_id map key mismatch')
        files[f'intents/{intent_id}.json'] = _canonical_json(intent)
    return files


def build_update_refs_cas_variables(repository_id, ref_name, after_oid, before_oid):
    """Construct exact variables for GitHub GraphQL updateRefs with beforeOid CAS."""
    if not repository_id or not isinstance(repository_id, str):
        raise ValueError('repositoryId is required')
    if not ref_name.startswith('refs/'):
        raise ValueError('refName must be fully qualified (refs/...)')
    if not _is_git_sha(after_oid) or not _is_git_sha(before_oid):
        raise ValueError('afterOid and beforeOid must be exact 40-hex commit OIDs')
    return {
        'repositoryId': repository_id,
        'refName': ref_name,
        'afterOid': after_oid,
        'beforeOid': before_oid,
    }


def build_create_ref_variables(repository_id, ref_name, oid):
    if not repository_id or not isinstance(repository_id, str):
        raise ValueError('repositoryId is required')
    if not ref_name.startswith('refs/'):
        raise ValueError('refName must be fully qualified (refs/...)')
    if not _is_git_sha(oid):
        raise ValueError('oid must be a 40-hex commit OID')
    return {
        'repositoryId': repository_id,
        'refName': ref_name,
        'oid': oid,
    }


class LocalGitStateBackend:
    """Offline bare/non-bare Git backend using real git commit trees and atomic update-ref CAS."""

    def __init__(self, repo_path, ref=STATE_REF):
        self.repo_path = Path(repo_path)
        self.ref = ref

    def _git(self, *args, input_bytes=None, check=True):
        return subprocess.run(
            ['git', *args],
            cwd=self.repo_path,
            input=input_bytes,
            capture_output=True,
            check=check,
        )

    def current_oid(self):
        result = self._git('rev-parse', '--verify', '--quiet', self.ref, check=False)
        if result.returncode != 0:
            return None
        oid = result.stdout.decode('utf-8').strip()
        if not _is_git_sha(oid):
            raise ParentChainError(f'invalid tip OID for {self.ref}: {oid!r}')
        return oid

    def verify_chain(self, tip_oid=None, max_depth=MAX_PARENT_CHAIN_DEPTH):
        oid = self.current_oid() if tip_oid is None else tip_oid
        if oid is None:
            return []
        result = self._git('rev-list', '--parents', '-n', str(max_depth), oid)
        chain = []
        lines = [line.strip() for line in result.stdout.decode('utf-8').splitlines() if line.strip()]
        for index, line in enumerate(lines):
            parts = line.split()
            commit_oid = parts[0]
            parents = parts[1:]
            if len(parents) > 1:
                raise ParentChainError(
                    f'state ref {self.ref} commit {commit_oid} has {len(parents)} parents; '
                    'single-parent linear history invariant violated'
                )
            if index + 1 < len(lines):
                next_oid = lines[index + 1].split()[0]
                if parents != [next_oid]:
                    raise ParentChainError(
                        f'state ref {self.ref} broken parent linkage at {commit_oid}'
                    )
            chain.append(commit_oid)
        return chain

    def read_state(self):
        oid = self.current_oid()
        if oid is None:
            return None, {}
        self.verify_chain(oid)
        ls_tree = self._git('ls-tree', '-r', '-z', oid).stdout
        files = {}
        for entry in ls_tree.split(b'\0'):
            if not entry:
                continue
            meta, path_bytes = entry.split(b'\t', 1)
            mode, kind, blob_oid = meta.decode('utf-8').split()
            if kind != 'blob' or mode != '100644':
                raise ParentChainError(f'unexpected entry mode/kind in state tree: {mode} {kind}')
            content = self._git('cat-file', 'blob', blob_oid).stdout.decode('utf-8')
            files[path_bytes.decode('utf-8')] = content
        return oid, files

    def _write_blob(self, text):
        result = self._git('hash-object', '-w', '--stdin', input_bytes=text.encode('utf-8'))
        return result.stdout.decode('utf-8').strip()

    def _write_tree(self, files):
        root_entries = []
        intents_entries = []
        for path, text in sorted(files.items()):
            blob_oid = self._write_blob(text)
            if '/' not in path:
                root_entries.append(f'100644 blob {blob_oid}\t{path}\n')
            else:
                directory, name = path.split('/', 1)
                if directory != 'intents' or '/' in name:
                    raise ValueError(f'unsupported state path: {path}')
                intents_entries.append(f'100644 blob {blob_oid}\t{name}\n')
        if intents_entries:
            intents_tree = self._git(
                'mktree', input_bytes=''.join(intents_entries).encode('utf-8')
            ).stdout.decode('utf-8').strip()
            root_entries.append(f'040000 tree {intents_tree}\tintents\n')
        root_entries.sort(key=lambda row: row.split('\t', 1)[1])
        return self._git(
            'mktree', input_bytes=''.join(root_entries).encode('utf-8')
        ).stdout.decode('utf-8').strip()

    def cas_write(self, expected_oid, files, message):
        if expected_oid is not None and not _is_git_sha(expected_oid):
            raise ValueError(f'invalid expected_oid: {expected_oid!r}')
        tree_oid = self._write_tree(files)
        cmd = ['commit-tree', tree_oid]
        if expected_oid is not None:
            cmd.extend(['-p', expected_oid])
        env = {
            **os.environ,
            'GIT_AUTHOR_NAME': 'af-release-queue',
            'GIT_AUTHOR_EMAIL': 'af-release-queue@users.noreply.github.com',
            'GIT_COMMITTER_NAME': 'af-release-queue',
            'GIT_COMMITTER_EMAIL': 'af-release-queue@users.noreply.github.com',
        }
        commit_proc = subprocess.run(
            ['git', *cmd],
            cwd=self.repo_path,
            input=(message + '\n').encode('utf-8'),
            capture_output=True,
            check=True,
            env=env,
        )
        new_oid = commit_proc.stdout.decode('utf-8').strip()
        old_arg = ZERO_OID if expected_oid is None else expected_oid
        update = self._git('update-ref', self.ref, new_oid, old_arg, check=False)
        if update.returncode != 0:
            raise CASConflictError(
                f'CAS conflict updating {self.ref} from {old_arg} to {new_oid}: '
                f'{update.stderr.decode("utf-8", errors="replace").strip()}'
            )
        return new_oid


class GitHubGraphQLStateBackend:
    """GitHub GraphQL updateRefs(beforeOid) CAS backend for refs/af-release/state."""

    def __init__(self, repository, ref=STATE_REF, *, api_caller=None):
        if not _is_repo(repository):
            raise ValueError(f'invalid GitHub repository: {repository!r}')
        self.repository = repository
        self.owner, self.name = repository.split('/', 1)
        self.ref = ref
        self._api_caller = api_caller or self._default_gh_api
        self._repository_id = None

    @staticmethod
    def _default_gh_api(method, endpoint, payload=None):
        cmd = ['gh', 'api', '--method', method, endpoint]
        stdin_text = None
        if payload is not None:
            cmd.extend(['--input', '-'])
            stdin_text = json.dumps(payload)
        proc = subprocess.run(cmd, input=stdin_text, capture_output=True, text=True, timeout=60)
        stdout = proc.stdout.strip()
        if proc.returncode != 0:
            # `gh api graphql` exits 1 whenever the JSON response contains `errors`,
            # including updateRefs(beforeOid) CAS conflicts. Return the parsed GraphQL
            # JSON payload so `_graphql()` can classify CASConflictError and retry.
            if endpoint == 'graphql' and stdout:
                try:
                    parsed = json.loads(stdout)
                except json.JSONDecodeError:
                    parsed = None
                if isinstance(parsed, dict) and isinstance(parsed.get('errors'), list) and parsed['errors']:
                    return parsed
            raise ReleaseQueueError(
                f'gh api {method} {endpoint} failed ({proc.returncode}): {proc.stderr.strip() or stdout}'
            )
        return json.loads(stdout) if stdout else {}

    def _graphql(self, query, variables):
        response = self._api_caller('POST', 'graphql', {'query': query, 'variables': variables})
        errors = response.get('errors') or []
        if errors:
            messages = '; '.join(str(err.get('message', err)) for err in errors)
            lowered = messages.lower()
            if any(token in lowered for token in (
                'beforeoid', 'before_oid', 'reference already exists',
                'is at', 'but expected', 'update failed', 'non-fast-forward',
                'not a fast forward', 'cannot be updated',
            )):
                raise CASConflictError(f'GraphQL CAS conflict: {messages}')
            raise ReleaseQueueError(f'GraphQL error: {messages}')
        return response.get('data') or {}

    def read_state(self):
        data = self._graphql(
            GRAPHQL_GET_STATE_QUERY,
            {'owner': self.owner, 'name': self.name, 'refName': self.ref},
        )
        repo = data.get('repository')
        if not repo or not repo.get('id'):
            raise ReleaseQueueError(f'repository {self.repository} not found via GraphQL')
        self._repository_id = repo['id']
        ref_obj = repo.get('ref')
        if not ref_obj or not ref_obj.get('target'):
            return None, {}
        commit = ref_obj['target']
        oid = commit['oid']
        if not _is_git_sha(oid):
            raise ParentChainError(f'invalid commit OID from GraphQL: {oid!r}')
        parent_count = commit.get('parents', {}).get('totalCount', 0)
        if parent_count > 1:
            raise ParentChainError(
                f'state ref {self.ref} commit {oid} has {parent_count} parents; '
                'single-parent invariant violated'
            )
        files = {}
        tree = commit.get('tree') or {}
        for entry in tree.get('entries') or []:
            etype = entry.get('type')
            ename = entry.get('name')
            eobj = entry.get('object') or {}
            if etype == 'blob':
                files[ename] = eobj.get('text', '')
            elif etype == 'tree' and ename == 'intents':
                for child in eobj.get('entries') or []:
                    if child.get('type') != 'blob':
                        raise ParentChainError(f'nested non-blob under intents/: {child.get("name")}')
                    files[f"intents/{child['name']}"] = (child.get('object') or {}).get('text', '')
            else:
                raise ParentChainError(f'unexpected tree entry in {self.ref}: {etype} {ename}')
        return oid, files

    def verify_chain(self, tip_oid=None, max_depth=16):
        """Verify linear single-parent commit chain via GitHub Git Commits API."""
        oid = tip_oid
        if oid is None:
            oid, _ = self.read_state()
        if oid is None:
            return []
        chain = []
        current = oid
        while current and len(chain) < max_depth:
            commit = self._api_caller('GET', f'repos/{self.repository}/git/commits/{current}')
            parents = commit.get('parents') or []
            if len(parents) > 1:
                raise ParentChainError(
                    f'state ref {self.ref} commit {current} has {len(parents)} parents'
                )
            chain.append(current)
            current = parents[0]['sha'] if parents else None
        return chain

    def cas_write(self, expected_oid, files, message):
        if not self._repository_id:
            self.read_state()
        tree_entries = []
        for path, text in sorted(files.items()):
            blob = self._api_caller(
                'POST',
                f'repos/{self.repository}/git/blobs',
                {'content': base64.b64encode(text.encode('utf-8')).decode('ascii'), 'encoding': 'base64'},
            )
            tree_entries.append({
                'path': path,
                'mode': '100644',
                'type': 'blob',
                'sha': blob['sha'],
            })
        tree = self._api_caller(
            'POST',
            f'repos/{self.repository}/git/trees',
            {'tree': tree_entries},
        )
        parents = [] if expected_oid is None else [expected_oid]
        commit = self._api_caller(
            'POST',
            f'repos/{self.repository}/git/commits',
            {'message': message, 'tree': tree['sha'], 'parents': parents},
        )
        new_oid = commit['sha']
        if expected_oid is None:
            variables = build_create_ref_variables(self._repository_id, self.ref, new_oid)
            self._graphql(GRAPHQL_CREATE_REF_MUTATION, variables)
        else:
            variables = build_update_refs_cas_variables(
                self._repository_id, self.ref, new_oid, expected_oid
            )
            self._graphql(GRAPHQL_UPDATE_REFS_CAS_MUTATION, variables)
        return new_oid


class ReleaseQueue:
    """Durable CAS-backed release queue and repository-wide release lease coordinator."""

    def __init__(self, backend, *, clock=utc_now, max_cas_retries=8):
        self.backend = backend
        self.clock = clock
        self.max_cas_retries = max_cas_retries

    def read_snapshot(self):
        oid, files = self.backend.read_state()
        lease, intents = parse_state_files(files)
        return oid, lease, intents

    def _cas_update(self, mutator, message):
        for attempt in range(self.max_cas_retries):
            oid, lease, intents = self.read_snapshot()
            new_lease, new_intents, result = mutator(lease, intents)
            if oid is not None and new_lease == lease and new_intents == intents:
                return oid, new_lease, new_intents, result
            files = serialize_state_files(new_lease, new_intents)
            try:
                new_oid = self.backend.cas_write(oid, files, message)
                return new_oid, new_lease, new_intents, result
            except CASConflictError:
                if attempt + 1 >= self.max_cas_retries:
                    raise
        raise CASConflictError('exhausted CAS retry budget')

    def _assert_active_holder(self, lease, holder_id, fencing_epoch, lease_token, now):
        if lease is None or not lease['active']:
            raise StaleLeaseError('no active lease held')
        if lease['holder_id'] != holder_id:
            raise StaleLeaseError(
                f"lease held by {lease['holder_id']!r}, not {holder_id!r}"
            )
        if lease['fencing_epoch'] != fencing_epoch:
            raise StaleLeaseError(
                f"stale fencing_epoch {fencing_epoch} != current {lease['fencing_epoch']}"
            )
        if lease['lease_token'] != lease_token:
            raise StaleLeaseError('lease_token mismatch')
        if parse_iso(lease['expires_at']) <= now:
            raise StaleLeaseError(f"lease expired at {lease['expires_at']}")

    def enqueue_intent(self, intent_id, repository, version, *,
                       profile='fast', commit_identities=None, pr_number=None):
        tag = 'v' + version
        channel = 'rc' if '-rc.' in version else 'stable'
        identities = default_commit_identities(commit_identities)

        def mutate(lease, intents):
            now_iso = format_iso(self.clock())
            existing = intents.get(intent_id)
            if existing is not None:
                if existing['version'] != version or existing['repository'] != repository:
                    raise ValueError(f'conflicting intent_id {intent_id} already exists')
                return lease, intents, existing
            intent = validate_intent({
                'schema': INTENT_SCHEMA,
                'intent_id': intent_id,
                'repository': repository,
                'version': version,
                'tag': tag,
                'channel': channel,
                'profile': profile,
                'state': 'Queued',
                'commit_identities': identities,
                'pr_number': pr_number,
                'active_run': None,
                'operations': default_operations(),
                'created_at': now_iso,
                'updated_at': now_iso,
                'last_trigger_at': now_iso,
                'history': [{'at': now_iso, 'state': 'Queued', 'note': 'enqueued'}],
            })
            updated = dict(intents)
            updated[intent_id] = intent
            return lease, updated, intent

        oid, _, _, intent = self._cas_update(mutate, f'enqueue release intent {intent_id}')
        return {'oid': oid, 'intent': intent}

    def acquire_lease(self, holder_id, intent_id, *,
                      ttl_seconds=DEFAULT_LEASE_TTL_SECONDS,
                      reconcile_expired_fn=None):
        if ttl_seconds < 10:
            raise ValueError('ttl_seconds must be >= 10')

        def mutate(lease, intents):
            if intent_id not in intents:
                raise ValueError(f'unknown release intent: {intent_id}')
            now = self.clock()
            now_iso = format_iso(now)
            prev_epoch = lease['fencing_epoch'] if lease is not None else 0
            updated_intents = dict(intents)
            if lease is not None and lease['active']:
                expires = parse_iso(lease['expires_at'])
                if expires > now:
                    if lease['holder_id'] == holder_id and lease['intent_id'] == intent_id:
                        renewed = dict(
                            lease,
                            heartbeat_at=now_iso,
                            expires_at=format_iso(now + dt.timedelta(seconds=ttl_seconds)),
                        )
                        return validate_lease(renewed), updated_intents, renewed
                    raise LeaseHeldError(
                        f"lease held by {lease['holder_id']} for {lease['intent_id']} "
                        f"until {lease['expires_at']}"
                    )
                # Expired lease: require reconciliation of any in-progress external operations
                # before transferring ownership to a new holder.
                prev_intent = updated_intents.get(lease['intent_id'])
                if prev_intent is not None:
                    in_progress = [
                        name for name, op in prev_intent['operations'].items()
                        if op['status'] == 'in_progress'
                    ]
                    if in_progress:
                        if reconcile_expired_fn is None:
                            raise FencingError(
                                f"expired lease on {lease['intent_id']} has unreconciled "
                                f"in_progress operations: {in_progress}"
                            )
                        reconciled = reconcile_expired_fn(prev_intent, in_progress)
                        updated_intents[lease['intent_id']] = validate_intent(reconciled)
            new_lease = validate_lease({
                'schema': LEASE_SCHEMA,
                'active': True,
                'holder_id': holder_id,
                'intent_id': intent_id,
                'lease_token': secrets.token_hex(16),
                'fencing_epoch': prev_epoch + 1,
                'acquired_at': now_iso,
                'heartbeat_at': now_iso,
                'expires_at': format_iso(now + dt.timedelta(seconds=ttl_seconds)),
            })
            return new_lease, updated_intents, new_lease

        oid, _, _, acquired = self._cas_update(mutate, f'acquire lease for {intent_id} by {holder_id}')
        return {'oid': oid, 'lease': acquired}

    def heartbeat_lease(self, holder_id, fencing_epoch, lease_token, *,
                        ttl_seconds=DEFAULT_LEASE_TTL_SECONDS):
        def mutate(lease, intents):
            now = self.clock()
            self._assert_active_holder(lease, holder_id, fencing_epoch, lease_token, now)
            now_iso = format_iso(now)
            renewed = validate_lease(dict(
                lease,
                heartbeat_at=now_iso,
                expires_at=format_iso(now + dt.timedelta(seconds=ttl_seconds)),
            ))
            return renewed, intents, renewed

        oid, _, _, renewed = self._cas_update(mutate, f'heartbeat lease epoch {fencing_epoch}')
        return {'oid': oid, 'lease': renewed}

    def release_lease(self, holder_id, fencing_epoch, lease_token):
        def mutate(lease, intents):
            now = self.clock()
            self._assert_active_holder(lease, holder_id, fencing_epoch, lease_token, now)
            # Keep inactive tombstone with fencing_epoch so epoch stays strictly monotonic.
            tombstone = validate_lease({
                'schema': LEASE_SCHEMA,
                'active': False,
                'holder_id': None,
                'intent_id': None,
                'lease_token': None,
                'fencing_epoch': lease['fencing_epoch'],
                'acquired_at': None,
                'heartbeat_at': format_iso(now),
                'expires_at': None,
            })
            return tombstone, intents, tombstone

        oid, _, _, tombstone = self._cas_update(mutate, f'release lease epoch {fencing_epoch}')
        return {'oid': oid, 'lease': tombstone}

    def transition_intent(self, intent_id, new_state, *,
                          holder_id, fencing_epoch, lease_token,
                          commit_identities=None, note=''):
        if new_state not in INTENT_STATES:
            raise ValueError(f'unknown intent state: {new_state!r}')

        def mutate(lease, intents):
            now = self.clock()
            self._assert_active_holder(lease, holder_id, fencing_epoch, lease_token, now)
            if lease['intent_id'] != intent_id:
                raise StaleLeaseError(
                    f"lease is bound to intent {lease['intent_id']!r}, not {intent_id!r}"
                )
            if intent_id not in intents:
                raise ValueError(f'unknown intent: {intent_id}')
            now_iso = format_iso(now)
            current = intents[intent_id]
            identities = dict(current['commit_identities'])
            if commit_identities:
                for key, value in commit_identities.items():
                    if key not in identities:
                        raise ValueError(f'unknown commit identity: {key!r}')
                    if value is not None and not _is_git_sha(value):
                        raise ValueError(f'invalid SHA for {key}')
                    identities[key] = value
            updated_intent = validate_intent({
                **current,
                'state': new_state,
                'commit_identities': identities,
                'updated_at': now_iso,
                'history': [
                    *current['history'],
                    {'at': now_iso, 'state': new_state, 'epoch': fencing_epoch, 'note': note},
                ],
            })
            updated = dict(intents)
            updated[intent_id] = updated_intent
            return lease, updated, updated_intent

        oid, _, _, intent = self._cas_update(mutate, f'transition {intent_id} -> {new_state}')
        return {'oid': oid, 'intent': intent}

    def mark_operation(self, intent_id, effect, status, *,
                       holder_id, fencing_epoch, lease_token, metadata=None):
        if effect not in EXTERNAL_EFFECTS:
            raise ValueError(f'unknown external effect: {effect!r}')
        if status not in ('pending', 'in_progress', 'completed', 'failed'):
            raise ValueError(f'invalid operation status: {status!r}')

        def mutate(lease, intents):
            now = self.clock()
            self._assert_active_holder(lease, holder_id, fencing_epoch, lease_token, now)
            if lease['intent_id'] != intent_id:
                raise StaleLeaseError(f"lease bound to {lease['intent_id']!r}, not {intent_id!r}")
            current = intents[intent_id]
            now_iso = format_iso(now)
            ops = dict(current['operations'])
            op_entry = dict(ops[effect], status=status, updated_at=now_iso)
            if metadata:
                for key, value in metadata.items():
                    if key in op_entry:
                        op_entry[key] = value
            ops[effect] = op_entry
            updated_intent = validate_intent({
                **current,
                'operations': ops,
                'updated_at': now_iso,
            })
            updated = dict(intents)
            updated[intent_id] = updated_intent
            return lease, updated, updated_intent

        oid, _, _, intent = self._cas_update(mutate, f'mark {intent_id} {effect}={status}')
        return {'oid': oid, 'intent': intent}

    def deduplicate_release_trigger(self, tag, sha, run_id, event, *,
                                    repository, version, profile='fast',
                                    active_run_checker=None):
        """Reconcile main-push vs tag-push release triggers against durable intent state.

        When an automated App-authenticated tag push triggers release.yml for a (tag, sha)
        already owned by an active push_main run, returns duplicate_intent_trigger=True so
        the duplicate run exits cleanly. Manual tag pushes with no active main run proceed
        as the authoritative execution.
        """
        if event not in ('push_main', 'push_tag', 'workflow_dispatch'):
            raise ValueError(f'unsupported release trigger event: {event!r}')
        if not _is_git_sha(sha):
            raise ValueError(f'invalid commit SHA: {sha!r}')
        if tag != 'v' + version:
            raise ValueError(f'tag {tag!r} does not match version {version!r}')
        run_id_str = str(run_id)
        intent_id = f'release-{tag}-{sha[:12]}'

        def mutate(lease, intents):
            now = self.clock()
            now_iso = format_iso(now)
            updated_intents = dict(intents)
            intent = updated_intents.get(intent_id)
            if intent is None:
                identities = default_commit_identities({
                    'landed_sha': sha,
                    'peeled_tag_sha': sha if event == 'push_tag' else None,
                })
                intent = validate_intent({
                    'schema': INTENT_SCHEMA,
                    'intent_id': intent_id,
                    'repository': repository,
                    'version': version,
                    'tag': tag,
                    'channel': 'rc' if '-rc.' in version else 'stable',
                    'profile': profile,
                    'state': 'Tagging' if event == 'push_main' else 'Signing',
                    'commit_identities': identities,
                    'pr_number': None,
                    'active_run': {
                        'run_id': run_id_str,
                        'event': event,
                        'started_at': now_iso,
                    },
                    'operations': default_operations(),
                    'created_at': now_iso,
                    'updated_at': now_iso,
                    'last_trigger_at': now_iso,
                    'history': [{'at': now_iso, 'state': 'claimed', 'note': f'{event}:{run_id_str}'}],
                })
                updated_intents[intent_id] = intent
                return lease, updated_intents, {
                    'duplicate_intent_trigger': False,
                    'authoritative_run_id': run_id_str,
                    'intent_id': intent_id,
                    'reason': 'created_and_claimed_authoritative_execution',
                }

            active_run = intent.get('active_run')
            # Never re-claim an already Completed release intent; treat any late or
            # duplicate trigger as already completed without mutating durable state.
            if intent['state'] == 'Completed':
                owner_run_id = str((active_run or {}).get('run_id') or '')
                return lease, intents, {
                    'duplicate_intent_trigger': True,
                    'authoritative_run_id': owner_run_id,
                    'intent_id': intent_id,
                    'reason': 'intent_already_completed',
                }

            if (active_run is not None
                    and str(active_run.get('run_id')) != run_id_str
                    and intent['state'] not in TERMINAL_STATES):
                # Determine whether the owning run is still alive.
                lease_alive = (
                    lease is not None
                    and lease['active']
                    and lease['intent_id'] == intent_id
                    and parse_iso(lease['expires_at']) > now
                )
                api_alive = (
                    True if active_run_checker is None
                    else bool(active_run_checker(str(active_run['run_id'])))
                )
                if lease_alive or api_alive:
                    reason = (
                        'active_main_run_owns_intent'
                        if active_run.get('event') == 'push_main'
                        else 'active_run_owns_intent'
                    )
                    return lease, intents, {
                        'duplicate_intent_trigger': True,
                        'authoritative_run_id': str(active_run['run_id']),
                        'intent_id': intent_id,
                        'reason': reason,
                    }

            # Otherwise this run claims authoritative ownership (including manual tag pushes
            # or retries after a failed/cancelled/expired run).
            identities = dict(intent['commit_identities'])
            identities['landed_sha'] = sha
            if event == 'push_tag':
                identities['peeled_tag_sha'] = sha
            next_state = (
                ('Tagging' if event == 'push_main' else 'Signing')
                if intent['state'] in ('Failed', 'Cancelled')
                else intent['state']
            )
            updated_intent = validate_intent({
                **intent,
                'state': next_state,
                'commit_identities': identities,
                'active_run': {
                    'run_id': run_id_str,
                    'event': event,
                    'started_at': now_iso,
                },
                'updated_at': now_iso,
                'last_trigger_at': now_iso,
                'history': [
                    *intent['history'],
                    {'at': now_iso, 'state': next_state, 'note': f'claimed:{event}:{run_id_str}'},
                ],
            })
            updated_intents[intent_id] = updated_intent
            return lease, updated_intents, {
                'duplicate_intent_trigger': False,
                'authoritative_run_id': run_id_str,
                'intent_id': intent_id,
                'reason': 'claimed_authoritative_execution',
            }

        _, _, _, verdict = self._cas_update(mutate, f'dedup trigger {event} {tag} run {run_id_str}')
        return verdict


class SingletonReleaseExecutor:
    """Serializes external side effects with lease fencing and idempotent reconciliation."""

    def __init__(self, queue, *, holder_id, intent_id, fencing_epoch, lease_token, lock_path=None):
        self.queue = queue
        self.holder_id = holder_id
        self.intent_id = intent_id
        self.fencing_epoch = fencing_epoch
        self.lease_token = lease_token
        self.lock_path = Path(lock_path) if lock_path is not None else None

    def _acquire_local_lock(self):
        if self.lock_path is None:
            return None
        self.lock_path.parent.mkdir(parents=True, exist_ok=True)
        fh = self.lock_path.open('a+')
        fcntl.flock(fh.fileno(), fcntl.LOCK_EX)
        return fh

    def execute_effect(self, effect, *, probe_fn, apply_fn):
        """Execute one external side effect under singleton lock + CAS fencing.

        1. Re-verifies active lease ownership and fencing_epoch via CAS mark in_progress
           BEFORE executing any external mutation (stalled former holders fail closed here).
        2. Probes external state idempotently so lost API responses reconcile without duplicates.
        3. On apply_fn transport/timeout error, re-probes to detect lost-response success.
        4. Records completion via fenced CAS mark completed.
        """
        if effect not in EXTERNAL_EFFECTS:
            raise ValueError(f'unsupported external effect: {effect!r}')
        lock_fh = self._acquire_local_lock()
        try:
            # Step 1: Fenced CAS mark in_progress. Delayed former holders fail here with StaleLeaseError.
            self.queue.mark_operation(
                self.intent_id, effect, 'in_progress',
                holder_id=self.holder_id,
                fencing_epoch=self.fencing_epoch,
                lease_token=self.lease_token,
            )

            # Step 2: Idempotent external probe before mutation.
            probe = probe_fn()
            if probe.get('conflict'):
                raise FencingError(f"conflicting remote state for {effect}: {probe.get('reason', 'conflict')}")
            if probe.get('exists'):
                result_meta = probe.get('metadata') or {}
                self.queue.mark_operation(
                    self.intent_id, effect, 'completed',
                    holder_id=self.holder_id,
                    fencing_epoch=self.fencing_epoch,
                    lease_token=self.lease_token,
                    metadata=result_meta,
                )
                return {'effect': effect, 'reconciled_existing': True, 'metadata': result_meta}

            # Step 3: Perform external side effect; reconcile if API response was lost.
            try:
                result_meta = apply_fn() or {}
            except Exception as apply_error:
                post_probe = probe_fn()
                if post_probe.get('exists') and not post_probe.get('conflict'):
                    result_meta = post_probe.get('metadata') or {}
                    self.queue.mark_operation(
                        self.intent_id, effect, 'completed',
                        holder_id=self.holder_id,
                        fencing_epoch=self.fencing_epoch,
                        lease_token=self.lease_token,
                        metadata=result_meta,
                    )
                    return {
                        'effect': effect,
                        'reconciled_after_lost_response': True,
                        'metadata': result_meta,
                    }
                raise ReleaseQueueError(
                    f'external effect {effect} failed and post-probe did not observe completion: {apply_error}'
                ) from apply_error

            # Step 4: Fenced CAS mark completed.
            self.queue.mark_operation(
                self.intent_id, effect, 'completed',
                holder_id=self.holder_id,
                fencing_epoch=self.fencing_epoch,
                lease_token=self.lease_token,
                metadata=result_meta,
            )
            return {'effect': effect, 'reconciled_existing': False, 'metadata': result_meta}
        finally:
            if lock_fh is not None:
                fcntl.flock(lock_fh.fileno(), fcntl.LOCK_UN)
                lock_fh.close()


def make_github_active_run_checker(backend):
    """Return an active_run_checker backed by GitHub Actions Runs API."""
    active_statuses = frozenset({'queued', 'in_progress', 'waiting', 'requested', 'pending'})

    def is_run_active(run_id):
        try:
            data = backend._api_caller('GET', f'repos/{backend.repository}/actions/runs/{run_id}')
        except ReleaseQueueError:
            # Fail closed on transient API error: assume existing run may still be active.
            return True
        return data.get('status') in active_statuses

    return is_run_active


def build_github_probes(backend):
    """Build real idempotent GitHub API probes for lost-response reconciliation."""
    owner, _ = backend.repository.split('/', 1)

    def probe_tag(intent):
        tag = intent['tag']
        expected_sha = intent['commit_identities'].get('landed_sha')
        try:
            ref = backend._api_caller('GET', f'repos/{backend.repository}/git/ref/tags/{tag}')
        except ReleaseQueueError:
            return {'exists': False}
        obj = ref.get('object') or {}
        sha = obj.get('sha')
        if obj.get('type') == 'tag' and sha:
            try:
                tag_obj = backend._api_caller('GET', f'repos/{backend.repository}/git/tags/{sha}')
                sha = (tag_obj.get('object') or {}).get('sha', sha)
            except ReleaseQueueError:
                pass
        if expected_sha and sha and sha != expected_sha:
            return {'exists': True, 'conflict': True, 'reason': f'tag {tag} points to {sha}, expected {expected_sha}'}
        return {'exists': bool(sha), 'metadata': {'sha': sha}}

    def probe_release(intent, *, require_published):
        tag = intent['tag']
        try:
            rel = backend._api_caller('GET', f'repos/{backend.repository}/releases/tags/{tag}')
        except ReleaseQueueError:
            return {'exists': False}
        is_draft = bool(rel.get('draft'))
        if require_published and is_draft:
            return {'exists': False}
        return {
            'exists': True,
            'metadata': {
                'release_id': rel.get('id'),
                'url': rel.get('html_url'),
            },
        }

    def probe_pin_pr(intent):
        branch = f"release/pin-v{intent['version']}"
        try:
            prs = backend._api_caller(
                'GET', f'repos/{backend.repository}/pulls?head={owner}:{branch}&state=all&per_page=5'
            )
        except ReleaseQueueError:
            return {'exists': False}
        if not isinstance(prs, list) or not prs:
            return {'exists': False}
        if len(prs) > 1:
            return {'exists': True, 'conflict': True, 'reason': f'multiple pin PRs for {branch}'}
        pr = prs[0]
        return {
            'exists': True,
            'metadata': {'number': pr.get('number'), 'url': pr.get('html_url')},
        }

    return {
        'tag': probe_tag,
        'release_draft': lambda intent: probe_release(intent, require_published=False),
        'release_publish': lambda intent: probe_release(intent, require_published=True),
        'pin_pr': probe_pin_pr,
    }


def reconcile(queue, *, probes=None, stalled_threshold_seconds=DEFAULT_STALLED_TRIGGER_SECONDS):
    """Independent reconciliation pass for expired leases, stalled triggers, lost responses, and failed pins."""
    probes = probes or {}
    now = queue.clock()
    now_iso = format_iso(now)
    actions = []

    def mutate(lease, intents):
        # Reset actions on every CAS attempt so retries never duplicate reported actions.
        actions.clear()
        updated_lease = lease
        updated_intents = dict(intents)

        # 1. Expired lease recovery + in-progress external effect reconciliation
        if lease is not None and lease['active'] and parse_iso(lease['expires_at']) <= now:
            expired_intent_id = lease['intent_id']
            intent = updated_intents.get(expired_intent_id)
            reconciled_ops = []
            if intent is not None:
                ops = dict(intent['operations'])
                identities = dict(intent['commit_identities'])
                new_state = intent['state']
                for effect in EXTERNAL_EFFECTS:
                    if ops[effect]['status'] == 'in_progress' and effect in probes:
                        probe = probes[effect](intent)
                        if probe.get('conflict'):
                            ops[effect] = dict(ops[effect], status='failed', updated_at=now_iso)
                            reconciled_ops.append({'effect': effect, 'outcome': 'conflict'})
                        elif probe.get('exists'):
                            meta = probe.get('metadata') or {}
                            merged = dict(ops[effect], status='completed', updated_at=now_iso)
                            for key, value in meta.items():
                                if key in merged:
                                    merged[key] = value
                            ops[effect] = merged
                            reconciled_ops.append({'effect': effect, 'outcome': 'reconciled_completed'})
                            if effect == 'tag':
                                if _is_git_sha(merged.get('sha')):
                                    identities['peeled_tag_sha'] = merged['sha']
                                if new_state == 'Tagging':
                                    new_state = 'Qualifying'
                            elif effect == 'release_publish':
                                new_state = 'Published'
                            elif effect == 'pin_pr':
                                new_state = 'Completed'
                updated_intents[expired_intent_id] = validate_intent({
                    **intent,
                    'state': new_state,
                    'commit_identities': identities,
                    'operations': ops,
                    'updated_at': now_iso,
                    'history': [
                        *intent['history'],
                        {'at': now_iso, 'state': new_state, 'note': 'reconciled_expired_lease'},
                    ],
                })
            updated_lease = validate_lease({
                'schema': LEASE_SCHEMA,
                'active': False,
                'holder_id': None,
                'intent_id': None,
                'lease_token': None,
                'fencing_epoch': lease['fencing_epoch'],
                'acquired_at': None,
                'heartbeat_at': now_iso,
                'expires_at': None,
            })
            actions.append({
                'kind': 'expired_lease_reclaimed',
                'intent_id': expired_intent_id,
                'previous_holder': lease['holder_id'],
                'fencing_epoch': lease['fencing_epoch'],
                'reconciled_operations': reconciled_ops,
            })

        # 2. Per-intent reconciliation (lost publish responses, failed Pin resume, stalled triggers)
        for intent_id, intent in sorted(updated_intents.items()):
            if intent['state'] in TERMINAL_STATES:
                continue
            ops = dict(intent['operations'])
            new_state = intent['state']
            changed = False

            # Check for lost tag push response when no active lease holds the intent
            intent_has_active_lease = (
                updated_lease is not None
                and updated_lease['active']
                and updated_lease['intent_id'] == intent_id
            )
            if (new_state == 'Tagging'
                    and not intent_has_active_lease
                    and ops['tag']['status'] in ('pending', 'in_progress')
                    and 'tag' in probes):
                probe = probes['tag'](intent)
                if probe.get('exists') and not probe.get('conflict'):
                    meta = probe.get('metadata') or {}
                    ops['tag'] = dict(
                        ops['tag'],
                        status='completed',
                        sha=meta.get('sha', ops['tag'].get('sha')),
                        updated_at=now_iso,
                    )
                    new_state = 'Qualifying'
                    changed = True
                    actions.append({
                        'kind': 'reconciled_tag_push',
                        'intent_id': intent_id,
                        'sha': ops['tag']['sha'],
                    })

            # Check for lost gh release create / edit response even if lease wasn't active
            if (new_state in ('Tagging', 'Qualifying', 'Signing', 'Publishing')
                    and 'release_publish' in probes):
                probe = probes['release_publish'](intent)
                if probe.get('exists') and not probe.get('conflict'):
                    meta = probe.get('metadata') or {}
                    ops['release_publish'] = dict(
                        ops['release_publish'],
                        status='completed',
                        url=meta.get('url', ops['release_publish'].get('url')),
                        updated_at=now_iso,
                    )
                    new_state = 'Published'
                    changed = True
                    actions.append({
                        'kind': 'reconciled_published_release',
                        'intent_id': intent_id,
                        'url': ops['release_publish']['url'],
                    })

            # Check for completed or abandoned Pinning when no active lease holds the intent
            if new_state == 'Pinning' and not intent_has_active_lease and 'pin_pr' in probes:
                probe = probes['pin_pr'](intent)
                if probe.get('exists') and not probe.get('conflict'):
                    meta = probe.get('metadata') or {}
                    ops['pin_pr'] = dict(
                        ops['pin_pr'],
                        status='completed',
                        number=meta.get('number', ops['pin_pr'].get('number')),
                        url=meta.get('url', ops['pin_pr'].get('url')),
                        updated_at=now_iso,
                    )
                    new_state = 'Completed'
                    changed = True
                    actions.append({
                        'kind': 'reconciled_completed_pin_pr',
                        'intent_id': intent_id,
                        'number': ops['pin_pr']['number'],
                        'url': ops['pin_pr']['url'],
                    })
                elif not probe.get('conflict') and ops['pin_pr']['status'] in ('pending', 'in_progress', 'failed'):
                    ops['pin_pr'] = dict(ops['pin_pr'], status='failed', updated_at=now_iso)
                    new_state = 'Published'
                    changed = True

            # Failed or pending Pin after Published: resume strictly at Pinning without republishing
            if new_state == 'Published' and ops['pin_pr']['status'] in ('pending', 'failed'):
                actions.append({
                    'kind': 'resume_pin_from_published',
                    'intent_id': intent_id,
                    'version': intent['version'],
                    'republish': False,
                })

            # Stalled trigger detection (>120s without workflow start)
            if (intent['last_trigger_at'] is not None
                    and intent['active_run'] is None
                    and (now - parse_iso(intent['last_trigger_at'])).total_seconds() > stalled_threshold_seconds):
                actions.append({
                    'kind': 'stalled_trigger_detected',
                    'intent_id': intent_id,
                    'stalled_seconds': int((now - parse_iso(intent['last_trigger_at'])).total_seconds()),
                })

            if changed:
                updated_intents[intent_id] = validate_intent({
                    **intent,
                    'state': new_state,
                    'operations': ops,
                    'updated_at': now_iso,
                    'history': [
                        *intent['history'],
                        {'at': now_iso, 'state': new_state, 'note': 'reconciler_update'},
                    ],
                })

        return updated_lease, updated_intents, None

    previous_oid = None
    final_oid = None
    final_lease = None
    final_intents = None
    mutated = False
    for attempt in range(queue.max_cas_retries):
        oid, lease, intents = queue.read_snapshot()
        previous_oid = oid
        new_lease, new_intents, _ = mutate(lease, intents)
        if new_lease == lease and new_intents == intents:
            final_oid = oid
            final_lease = lease
            final_intents = intents
            mutated = False
            break
        files = serialize_state_files(new_lease, new_intents)
        try:
            final_oid = queue.backend.cas_write(oid, files, 'reconcile release queue state')
            final_lease = new_lease
            final_intents = new_intents
            mutated = True
            break
        except CASConflictError:
            if attempt + 1 >= queue.max_cas_retries:
                raise
    return {
        'schema': RECONCILE_REPORT_SCHEMA,
        'reconciled_at': now_iso,
        'state_ref': queue.backend.ref,
        'previous_oid': previous_oid,
        'current_oid': final_oid,
        'mutated': mutated,
        'active_lease': final_lease,
        'non_terminal_intents': [
            intent_id for intent_id, intent in sorted((final_intents or {}).items())
            if intent['state'] not in TERMINAL_STATES
        ],
        'actions': actions,
    }


APP_TOKEN_PERMISSIONS = {
    'contents': 'write',
    'pull_requests': 'write',
    'checks': 'write',
    'actions': 'read',
}


def _b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b'=').decode('ascii')


def build_app_jwt(app_id, private_key_pem, *, now=None):
    """Build a short-lived RS256 JWT for GitHub App authentication using OpenSSL."""
    if not re.fullmatch(r'[0-9]+', str(app_id or '')):
        raise ValueError(f'invalid GitHub App ID: {app_id!r}')
    if not private_key_pem or 'PRIVATE KEY' not in private_key_pem:
        raise ValueError('invalid GitHub App private key PEM')
    ts = int((now or utc_now()).timestamp())
    header = _b64url(json.dumps({'alg': 'RS256', 'typ': 'JWT'}, separators=(',', ':')).encode('utf-8'))
    payload = _b64url(json.dumps(
        {'iat': ts - 60, 'exp': ts + 540, 'iss': str(app_id)},
        separators=(',', ':'),
    ).encode('utf-8'))
    signing_input = f'{header}.{payload}'.encode('ascii')
    import tempfile
    with tempfile.NamedTemporaryFile('w', suffix='.pem', delete=False) as key_file:
        os.chmod(key_file.name, 0o600)
        key_file.write(private_key_pem)
        key_path = key_file.name
    try:
        proc = subprocess.run(
            ['openssl', 'dgst', '-sha256', '-sign', key_path],
            input=signing_input,
            capture_output=True,
            timeout=30,
        )
    finally:
        Path(key_path).unlink(missing_ok=True)
    if proc.returncode != 0:
        raise ReleaseQueueError(f'openssl JWT sign failed: {proc.stderr.decode("utf-8", errors="replace").strip()}')
    return f'{header}.{payload}.{_b64url(proc.stdout)}'


def mint_github_app_token(app_id, private_key_pem, repository, *, api_caller=None, clock=utc_now,
                          api_base=None):
    """Mint a single-repository least-privilege GitHub App installation token.

    Calls the GitHub REST API directly over HTTPS with urllib.request (never shelling out
    to `gh api`, which fails without GH_TOKEN and would expose the App JWT in process argv).
    """
    if not _is_repo(repository):
        raise ValueError(f'invalid repository for App token: {repository!r}')
    owner, repo_name = repository.split('/', 1)
    jwt_token = build_app_jwt(app_id, private_key_pem, now=clock())
    base_url = (api_base or os.environ.get('GITHUB_API_URL') or 'https://api.github.com').rstrip('/')
    if not base_url.startswith('https://'):
        raise ValueError(f'GitHub App API base URL must use https://: {base_url!r}')

    def default_call(method, endpoint, payload=None):
        url = f'{base_url}/{endpoint.lstrip("/")}'
        headers = {
            'Accept': 'application/vnd.github+json',
            'Authorization': f'Bearer {jwt_token}',
            'X-GitHub-Api-Version': '2022-11-28',
            'User-Agent': 'af-release-queue',
        }
        body = None
        if payload is not None:
            headers['Content-Type'] = 'application/json'
            body = json.dumps(payload).encode('utf-8')
        request = urllib.request.Request(url, data=body, headers=headers, method=method)
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                raw = response.read().decode('utf-8')
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as err:
            err_body = err.read().decode('utf-8', errors='replace').strip()
            raise ReleaseQueueError(
                f'GitHub App API {method} {endpoint} failed (HTTP {err.code}): {err_body}'
            ) from None
        except urllib.error.URLError as err:
            raise ReleaseQueueError(
                f'GitHub App API {method} {endpoint} failed: {err.reason}'
            ) from None

    caller = api_caller or default_call
    installation = caller('GET', f'repos/{owner}/{repo_name}/installation')
    installation_id = installation.get('id')
    if type(installation_id) is not int or installation_id < 1:
        raise ReleaseQueueError('invalid GitHub App installation id')
    token_resp = caller(
        'POST',
        f'app/installations/{installation_id}/access_tokens',
        {'repositories': [repo_name], 'permissions': APP_TOKEN_PERMISSIONS},
    )
    token = token_resp.get('token', '')
    if not isinstance(token, str) or not token.startswith('ghs_') or '\n' in token or '\r' in token:
        raise ReleaseQueueError('GitHub App access_tokens did not return a valid ghs_ installation token')
    return {
        'token': token,
        'expires_at': token_resp.get('expires_at'),
        'permissions': token_resp.get('permissions', APP_TOKEN_PERMISSIONS),
        'repository': repository,
    }


def _make_backend(args):
    if args.local_git:
        return LocalGitStateBackend(args.local_git, ref=args.state_ref)
    repo = args.repo or os.environ.get('GH_REPO') or os.environ.get('GITHUB_REPOSITORY', '')
    if not repo:
        raise ValueError('expected --repo OWNER/REPO, GH_REPO, GITHUB_REPOSITORY, or --local-git')
    return GitHubGraphQLStateBackend(repo, ref=args.state_ref)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--repo', default='')
    parser.add_argument('--local-git', default='')
    parser.add_argument('--state-ref', default=STATE_REF)
    sub = parser.add_subparsers(dest='command', required=True)

    sub.add_parser('status')
    sub.add_parser('verify-chain')

    enq = sub.add_parser('enqueue')
    enq.add_argument('--intent-id', required=True)
    enq.add_argument('--version', required=True)
    enq.add_argument('--profile', choices=('fast', 'full', 'custom'), default='fast')
    enq.add_argument('--pr-number', type=int)
    enq.add_argument('--pr-head-sha')
    enq.add_argument('--merge-group-sha')
    enq.add_argument('--landed-sha')

    acq = sub.add_parser('acquire-lease')
    acq.add_argument('--holder-id', required=True)
    acq.add_argument('--intent-id', required=True)
    acq.add_argument('--ttl-seconds', type=int, default=DEFAULT_LEASE_TTL_SECONDS)
    acq.add_argument('--lease-file', default='')

    hb = sub.add_parser('heartbeat')
    hb.add_argument('--lease-file', default='')
    hb.add_argument('--holder-id', default='')
    hb.add_argument('--fencing-epoch', type=int, default=None)
    hb.add_argument('--lease-token', default='')
    hb.add_argument('--ttl-seconds', type=int, default=DEFAULT_LEASE_TTL_SECONDS)

    rel = sub.add_parser('release-lease')
    rel.add_argument('--lease-file', default='')
    rel.add_argument('--holder-id', default='')
    rel.add_argument('--fencing-epoch', type=int, default=None)
    rel.add_argument('--lease-token', default='')

    trn = sub.add_parser('transition')
    trn.add_argument('--intent-id', default='')
    trn.add_argument('--state', choices=INTENT_STATES, required=True)
    trn.add_argument('--lease-file', default='')
    trn.add_argument('--holder-id', default='')
    trn.add_argument('--fencing-epoch', type=int, default=None)
    trn.add_argument('--lease-token', default='')
    trn.add_argument('--peeled-tag-sha', default='')
    trn.add_argument('--landed-sha', default='')
    trn.add_argument('--note', default='')

    mop = sub.add_parser('mark-operation')
    mop.add_argument('--intent-id', default='')
    mop.add_argument('--effect', choices=EXTERNAL_EFFECTS, required=True)
    mop.add_argument('--status', choices=('pending', 'in_progress', 'completed', 'failed'), required=True)
    mop.add_argument('--lease-file', default='')
    mop.add_argument('--holder-id', default='')
    mop.add_argument('--fencing-epoch', type=int, default=None)
    mop.add_argument('--lease-token', default='')
    mop.add_argument('--sha', default='')
    mop.add_argument('--release-id', type=int, default=None)
    mop.add_argument('--url', default='')
    mop.add_argument('--pr-number', type=int, default=None)

    dedup = sub.add_parser('dedup-trigger')
    dedup.add_argument('--tag', required=True)
    dedup.add_argument('--sha', required=True)
    dedup.add_argument('--run-id', required=True)
    dedup.add_argument('--event', choices=('push_main', 'push_tag', 'workflow_dispatch'), required=True)
    dedup.add_argument('--version', required=True)
    dedup.add_argument('--github-output', default='')

    rec = sub.add_parser('reconcile')
    rec.add_argument('--stalled-threshold-seconds', type=int, default=DEFAULT_STALLED_TRIGGER_SECONDS)
    rec.add_argument('--output', default='')

    mint = sub.add_parser('mint-app-token')
    mint.add_argument('--app-id', required=True)
    mint.add_argument('--private-key-env', default='AF_RELEASE_APP_PRIVATE_KEY')
    mint.add_argument('--github-output', default='')

    args = parser.parse_args(argv)
    if args.command == 'mint-app-token':
        repo = args.repo or os.environ.get('GH_REPO') or os.environ.get('GITHUB_REPOSITORY', '')
        key_pem = os.environ.get(args.private_key_env, '')
        minted = mint_github_app_token(args.app_id, key_pem, repo)
        if args.github_output or os.environ.get('GITHUB_ACTIONS') == 'true':
            print(f"::add-mask::{minted['token']}", flush=True)
        if args.github_output:
            with Path(args.github_output).open('a', encoding='utf-8') as stream:
                stream.write('token=' + minted['token'] + '\n')
        print(json.dumps({'repository': minted['repository'], 'expires_at': minted['expires_at'],
                          'permissions': minted['permissions']}, sort_keys=True))
        return 0
    backend = _make_backend(args)
    queue = ReleaseQueue(backend)

    if args.command == 'status':
        oid, lease, intents = queue.read_snapshot()
        print(json.dumps({'oid': oid, 'lease': lease, 'intents': intents}, indent=2, sort_keys=True))
        return 0
    if args.command == 'verify-chain':
        chain = backend.verify_chain()
        print(json.dumps({'state_ref': backend.ref, 'commits': len(chain), 'tip': chain[0] if chain else None}, sort_keys=True))
        return 0
    if args.command == 'enqueue':
        repo = args.repo or os.environ.get('GH_REPO') or os.environ.get('GITHUB_REPOSITORY') or 'local/repo'
        identities = {}
        if args.pr_head_sha:
            identities['pr_head_sha'] = args.pr_head_sha
        if args.merge_group_sha:
            identities['merge_group_sha'] = args.merge_group_sha
        if args.landed_sha:
            identities['landed_sha'] = args.landed_sha
        out = queue.enqueue_intent(
            args.intent_id, repo, args.version,
            profile=args.profile, commit_identities=identities, pr_number=args.pr_number,
        )
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    def _resolve_lease_args():
        holder_id = getattr(args, 'holder_id', '')
        fencing_epoch = getattr(args, 'fencing_epoch', None)
        lease_token = getattr(args, 'lease_token', '')
        intent_id = getattr(args, 'intent_id', '')
        lease_file = getattr(args, 'lease_file', '')
        if lease_file:
            stored = json.loads(Path(lease_file).read_text(encoding='utf-8'))
            holder_id = holder_id or stored['holder_id']
            if fencing_epoch is None:
                fencing_epoch = int(stored['fencing_epoch'])
            lease_token = lease_token or stored['lease_token']
            intent_id = intent_id or stored.get('intent_id', '')
        if not holder_id or fencing_epoch is None or not lease_token:
            raise ValueError('expected --lease-file or explicit --holder-id, --fencing-epoch, and --lease-token')
        return holder_id, fencing_epoch, lease_token, intent_id

    if args.command == 'acquire-lease':
        out = queue.acquire_lease(args.holder_id, args.intent_id, ttl_seconds=args.ttl_seconds)
        lease = out['lease']
        if os.environ.get('GITHUB_ACTIONS') == 'true' and lease.get('lease_token'):
            print(f"::add-mask::{lease['lease_token']}", flush=True)
        if args.lease_file:
            lease_path = Path(args.lease_file)
            lease_path.parent.mkdir(parents=True, exist_ok=True)
            fd = os.open(str(lease_path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, 'w', encoding='utf-8') as stream:
                stream.write(_canonical_json({
                    'holder_id': lease['holder_id'],
                    'intent_id': lease['intent_id'],
                    'fencing_epoch': lease['fencing_epoch'],
                    'lease_token': lease['lease_token'],
                }))
            redacted = {
                'oid': out['oid'],
                'lease': {k: ('<redacted>' if k == 'lease_token' else v) for k, v in lease.items()},
            }
            print(json.dumps(redacted, indent=2, sort_keys=True))
        else:
            print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    if args.command == 'heartbeat':
        holder_id, fencing_epoch, lease_token, _ = _resolve_lease_args()
        out = queue.heartbeat_lease(
            holder_id, fencing_epoch, lease_token, ttl_seconds=args.ttl_seconds
        )
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    if args.command == 'release-lease':
        holder_id, fencing_epoch, lease_token, _ = _resolve_lease_args()
        out = queue.release_lease(holder_id, fencing_epoch, lease_token)
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    if args.command == 'transition':
        holder_id, fencing_epoch, lease_token, intent_id = _resolve_lease_args()
        if not intent_id:
            raise ValueError('expected --intent-id or --lease-file containing intent_id')
        identities = {}
        if args.peeled_tag_sha:
            identities['peeled_tag_sha'] = args.peeled_tag_sha
        if args.landed_sha:
            identities['landed_sha'] = args.landed_sha
        out = queue.transition_intent(
            intent_id, args.state,
            holder_id=holder_id, fencing_epoch=fencing_epoch, lease_token=lease_token,
            commit_identities=identities or None, note=args.note,
        )
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    if args.command == 'mark-operation':
        holder_id, fencing_epoch, lease_token, intent_id = _resolve_lease_args()
        if not intent_id:
            raise ValueError('expected --intent-id or --lease-file containing intent_id')
        metadata = {}
        if args.sha:
            metadata['sha'] = args.sha
        if args.release_id is not None:
            metadata['release_id'] = args.release_id
        if args.url:
            metadata['url'] = args.url
        if args.pr_number is not None:
            metadata['number'] = args.pr_number
        out = queue.mark_operation(
            intent_id, args.effect, args.status,
            holder_id=holder_id, fencing_epoch=fencing_epoch, lease_token=lease_token,
            metadata=metadata or None,
        )
        print(json.dumps(out, indent=2, sort_keys=True))
        return 0
    if args.command == 'dedup-trigger':
        repo = args.repo or os.environ.get('GH_REPO') or os.environ.get('GITHUB_REPOSITORY') or 'local/repo'
        checker = (
            make_github_active_run_checker(backend)
            if isinstance(backend, GitHubGraphQLStateBackend) else None
        )
        verdict = queue.deduplicate_release_trigger(
            args.tag, args.sha, args.run_id, args.event,
            repository=repo, version=args.version, active_run_checker=checker,
        )
        if args.github_output:
            with Path(args.github_output).open('a', encoding='utf-8') as stream:
                stream.write(
                    'duplicate_intent_trigger='
                    + str(verdict['duplicate_intent_trigger']).lower() + '\n'
                )
                stream.write('intent_id=' + verdict['intent_id'] + '\n')
        print(json.dumps(verdict, indent=2, sort_keys=True))
        return 0
    if args.command == 'reconcile':
        probes = build_github_probes(backend) if isinstance(backend, GitHubGraphQLStateBackend) else None
        report = reconcile(
            queue,
            probes=probes,
            stalled_threshold_seconds=args.stalled_threshold_seconds,
        )
        if args.output:
            out_path = Path(args.output)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(_canonical_json(report), encoding='utf-8')
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0
    return 2


if __name__ == '__main__':
    try:
        sys.exit(main())
    except (ReleaseQueueError, ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        print(f'release-queue: {error}', file=sys.stderr)
        sys.exit(1)
