#!/usr/bin/env python3
"""Offline negative and contract tests for B1 durable GraphQL CAS queue, transition, and trusted attestation."""
import base64
import datetime as dt
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
SCRIPTS_DIR = Path(__file__).resolve().parent
ROOT = SCRIPTS_DIR.parent
sys.path.insert(0, str(SCRIPTS_DIR))


def _load_script(name, filename):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS_DIR / filename)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


rq = _load_script('release_queue_mod', 'release-queue.py')
ra = _load_script('release_attestation_mod', 'release-attestation.py')
tc = _load_script('test_classes_b1_mod', 'test-classes.py')
rtp = _load_script('release_test_policy_mod', 'release-test-policy.py')

SHA_A = 'a' * 40
SHA_B = 'b' * 40
SHA_C = 'c' * 40
SHA_SYNTH = 'd' * 40
TREE_A = '1' * 40
TREE_B = '2' * 40
TRUSTED_SHA = 'e' * 40
HARNESS_DIGEST = 'sha256:' + '3' * 64
DEVREC_DIGEST = 'sha256:' + '4' * 64
ORCH_DIGEST = 'sha256:' + '5' * 64
TARGETS = ['aarch64-apple-darwin', 'aarch64-unknown-linux-musl', 'x86_64-unknown-linux-musl']
REPO = 'PakhomovAlexander/afactory'


class MutableClock:
    def __init__(self, start=None):
        self.now = start or dt.datetime(2026, 12, 23, 20, 0, 0, tzinfo=dt.timezone.utc)

    def __call__(self):
        return self.now

    def advance(self, seconds):
        self.now = self.now + dt.timedelta(seconds=seconds)


class FakeGraphQLGitHub:
    """In-memory GitHub GraphQL + Git Data API simulator enforcing true beforeOid CAS."""

    def __init__(self, repository=REPO):
        self.repository = repository
        self.repo_id = 'R_kgDOFixture123'
        self.blobs = {}
        self.trees = {}
        self.commits = {}
        self.refs = {}
        self.calls = []
        self.inject_conflict_once = False

    def _oid(self, prefix, payload):
        return hashlib.sha1((prefix + json.dumps(payload, sort_keys=True)).encode('utf-8')).hexdigest()

    def __call__(self, method, endpoint, payload=None):
        self.calls.append((method, endpoint, payload))
        if endpoint == 'graphql':
            query = payload['query']
            variables = payload['variables']
            if 'GetReleaseState' in query:
                ref_name = variables['refName']
                oid = self.refs.get(ref_name)
                if oid is None:
                    return {'data': {'repository': {'id': self.repo_id, 'ref': None}}}
                commit = self.commits[oid]
                tree = self.trees[commit['tree']]
                entries = []
                intents_entries = []
                for item in tree:
                    path = item['path']
                    text = self.blobs[item['sha']]
                    if '/' not in path:
                        entries.append({'name': path, 'type': 'blob', 'object': {'text': text}})
                    else:
                        _, fname = path.split('/', 1)
                        intents_entries.append({'name': fname, 'type': 'blob', 'object': {'text': text}})
                if intents_entries:
                    entries.append({'name': 'intents', 'type': 'tree', 'object': {'entries': intents_entries}})
                return {
                    'data': {
                        'repository': {
                            'id': self.repo_id,
                            'ref': {
                                'target': {
                                    'oid': oid,
                                    'parents': {
                                        'totalCount': len(commit['parents']),
                                        'nodes': [{'oid': p} for p in commit['parents']],
                                    },
                                    'tree': {'oid': commit['tree'], 'entries': entries},
                                }
                            },
                        }
                    }
                }
            if 'CreateReleaseStateRef' in query:
                ref_name = variables['refName']
                if ref_name in self.refs:
                    return {'errors': [{'message': 'Reference already exists'}]}
                self.refs[ref_name] = variables['oid']
                return {'data': {'createRef': {'ref': {'name': ref_name, 'target': {'oid': variables['oid']}}}}}
            if 'UpdateReleaseStateRefCAS' in query:
                if '$refName: GitRefname!' not in query:
                    return {'errors': [{'message': 'Variable $refName of type String! used in position expecting type GitRefname!'}]}
                ref_name = variables['refName']
                expected = variables['beforeOid']
                after = variables['afterOid']
                if self.inject_conflict_once:
                    self.inject_conflict_once = False
                    return {'errors': [{'message': f'beforeOid mismatch: ref {ref_name} is at other, but expected {expected}'}]}
                actual = self.refs.get(ref_name)
                if actual != expected:
                    return {'errors': [{'message': f'beforeOid mismatch: ref {ref_name} is at {actual}, but expected {expected}'}]}
                self.refs[ref_name] = after
                return {'data': {'updateRefs': {'clientMutationId': 'ok'}}}
            raise AssertionError(f'unexpected GraphQL query: {query}')

        if endpoint.endswith('/git/blobs'):
            content = base64.b64decode(payload['content']).decode('utf-8')
            sha = self._oid('blob:', content)
            self.blobs[sha] = content
            return {'sha': sha}
        if endpoint.endswith('/git/trees'):
            sha = self._oid('tree:', payload['tree'])
            self.trees[sha] = payload['tree']
            return {'sha': sha}
        if endpoint.endswith('/git/commits'):
            sha = self._oid('commit:', payload)
            self.commits[sha] = payload
            return {'sha': sha}
        if '/git/commits/' in endpoint and method == 'GET':
            sha = endpoint.rsplit('/', 1)[-1]
            c = self.commits[sha]
            return {'sha': sha, 'parents': [{'sha': p} for p in c['parents']]}
        raise AssertionError(f'unexpected API call: {method} {endpoint}')


class TestReleaseQueueGraphQLCAS(unittest.TestCase):
    def test_graphql_update_refs_uses_before_oid_cas_never_rest_patch(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        backend = rq.GitHubGraphQLStateBackend(REPO, api_caller=fake)
        queue = rq.ReleaseQueue(backend, clock=clock)

        first = queue.enqueue_intent('intent-rc10', REPO, '0.16.0-rc.10', pr_number=1475)
        first_oid = first['oid']
        self.assertEqual(fake.refs[rq.STATE_REF], first_oid)

        # Inject a single CAS conflict on the next updateRefs to prove clean retry on beforeOid mismatch.
        fake.inject_conflict_once = True
        acquired = queue.acquire_lease('run:1001:attempt:1', 'intent-rc10')
        self.assertEqual(acquired['lease']['fencing_epoch'], 1)

        # Verify GraphQL createRef and updateRefs(beforeOid) were used and REST PATCH /git/refs was NEVER called.
        methods_endpoints = [(m, e) for m, e, _ in fake.calls]
        self.assertFalse(any(m == 'PATCH' and '/git/refs' in e for m, e in methods_endpoints))
        graphql_calls = [p for m, e, p in fake.calls if e == 'graphql']
        self.assertTrue(any('createRef' in c['query'] for c in graphql_calls))
        update_calls = [c for c in graphql_calls if 'updateRefs' in c['query']]
        self.assertGreaterEqual(len(update_calls), 2)
        for call in update_calls:
            self.assertIn('$refName: GitRefname!', call['query'])
            self.assertNotIn('$refName: String!', call['query'])
            self.assertIn('beforeOid', call['query'])
            self.assertEqual(call['variables']['beforeOid'], first_oid)
            self.assertEqual(call['variables']['refName'], rq.STATE_REF)

        # Verify single-parent commit chain via backend.verify_chain().
        chain = backend.verify_chain()
        self.assertEqual(len(chain), 2)
        self.assertEqual(chain[1], first_oid)

    def test_graphql_operations_match_github_schema_input_types(self):
        import re

        def parse_declared_vars(query):
            match = re.search(r'(?:query|mutation)\s+\w+\s*\(([^)]+)\)', query)
            self.assertIsNotNone(match, f'missing operation signature in {query!r}')
            declared = {}
            for item in match.group(1).split(','):
                var_name, var_type = [part.strip() for part in item.split(':', 1)]
                declared[var_name] = var_type
            return declared

        # GitHub GraphQL schema types:
        # - Repository.ref(qualifiedName: String!)
        # - CreateRefInput(repositoryId: ID!, name: String!, oid: GitObjectID!)
        # - UpdateRefsInput(repositoryId: ID!) + RefUpdate(name: GitRefname!, afterOid: GitObjectID!, beforeOid: GitObjectID)
        self.assertEqual(
            parse_declared_vars(rq.GRAPHQL_GET_STATE_QUERY),
            {'$owner': 'String!', '$name': 'String!', '$refName': 'String!'},
        )
        self.assertEqual(
            parse_declared_vars(rq.GRAPHQL_CREATE_REF_MUTATION),
            {'$repositoryId': 'ID!', '$refName': 'String!', '$oid': 'GitObjectID!'},
        )
        self.assertEqual(
            parse_declared_vars(rq.GRAPHQL_UPDATE_REFS_CAS_MUTATION),
            {
                '$repositoryId': 'ID!',
                '$refName': 'GitRefname!',
                '$afterOid': 'GitObjectID!',
                '$beforeOid': 'GitObjectID!',
            },
        )
        # Ensure FakeGraphQLGitHub rejects the broken `$refName: String!` declaration.
        fake = FakeGraphQLGitHub()
        bad_query = rq.GRAPHQL_UPDATE_REFS_CAS_MUTATION.replace('$refName: GitRefname!', '$refName: String!')
        bad_resp = fake('POST', 'graphql', {
            'query': bad_query,
            'variables': rq.build_update_refs_cas_variables('R_1', rq.STATE_REF, SHA_B, SHA_A),
        })
        self.assertIn('errors', bad_resp)
        self.assertIn('GitRefname!', bad_resp['errors'][0]['message'])

    def test_local_git_backend_real_cas_contention_and_single_parent_chain(self):
        with tempfile.TemporaryDirectory() as tmp:
            bare = Path(tmp) / 'state.git'
            subprocess.run(['git', 'init', '--bare', '-q', str(bare)], check=True)
            clock = MutableClock()
            backend = rq.LocalGitStateBackend(bare)
            queue = rq.ReleaseQueue(backend, clock=clock)

            res1 = queue.enqueue_intent('intent-1', REPO, '0.16.0-rc.10')
            oid1 = res1['oid']
            res2 = queue.acquire_lease('holder-a', 'intent-1')
            oid2 = res2['oid']
            self.assertNotEqual(oid1, oid2)
            self.assertEqual(backend.verify_chain(), [oid2, oid1])

            # Stale beforeOid write directly to backend MUST fail with CASConflictError.
            with self.assertRaises(rq.CASConflictError):
                backend.cas_write(oid1, {'lease.json': '{}'}, 'stale writer')

            # Release lease and reacquire -> fencing_epoch stays strictly monotonic (1 -> 2).
            queue.release_lease('holder-a', 1, res2['lease']['lease_token'])
            res3 = queue.acquire_lease('holder-b', 'intent-1')
            self.assertEqual(res3['lease']['fencing_epoch'], 2)

            # Inject a forbidden 2-parent merge commit onto refs/af-release/state -> ParentChainError!
            tree_oid = subprocess.check_output(
                ['git', 'rev-parse', f'{oid2}^{{tree}}'], cwd=bare, text=True
            ).strip()
            env = {
                **os.environ,
                'GIT_AUTHOR_NAME': 'tamper', 'GIT_AUTHOR_EMAIL': 't@example.invalid',
                'GIT_COMMITTER_NAME': 'tamper', 'GIT_COMMITTER_EMAIL': 't@example.invalid',
            }
            merge_oid = subprocess.check_output(
                ['git', 'commit-tree', tree_oid, '-p', res3['oid'], '-p', oid1],
                cwd=bare, input='illegal merge commit\n', text=True, env=env,
            ).strip()
            subprocess.run(['git', 'update-ref', rq.STATE_REF, merge_oid], cwd=bare, check=True)
            with self.assertRaises(rq.ParentChainError):
                queue.read_snapshot()

    def test_delayed_former_holder_fenced_before_external_side_effect(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        queue = rq.ReleaseQueue(rq.GitHubGraphQLStateBackend(REPO, api_caller=fake), clock=clock)
        queue.enqueue_intent('intent-rc10', REPO, '0.16.0-rc.10')

        # Holder A acquires lease at epoch 1 (TTL 60s).
        lease_a = queue.acquire_lease('holder-A', 'intent-rc10', ttl_seconds=60)['lease']
        self.assertEqual(lease_a['fencing_epoch'], 1)

        # Holder A stalls beyond TTL; Holder B takes over at epoch 2.
        clock.advance(120)
        lease_b = queue.acquire_lease('holder-B', 'intent-rc10', ttl_seconds=300)['lease']
        self.assertEqual(lease_b['fencing_epoch'], 2)

        # Delayed Holder A wakes up and attempts to publish -> fenced BEFORE apply_fn runs!
        apply_calls = []
        exec_a = rq.SingletonReleaseExecutor(
            queue,
            holder_id='holder-A',
            intent_id='intent-rc10',
            fencing_epoch=lease_a['fencing_epoch'],
            lease_token=lease_a['lease_token'],
        )
        with self.assertRaises(rq.StaleLeaseError):
            exec_a.execute_effect(
                'release_publish',
                probe_fn=lambda: {'exists': False},
                apply_fn=lambda: apply_calls.append('mutated'),
            )
        self.assertEqual(apply_calls, [], 'delayed former holder must never invoke external side effect')

    def test_lost_api_response_reconciles_idempotently_without_duplicates(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        queue = rq.ReleaseQueue(rq.GitHubGraphQLStateBackend(REPO, api_caller=fake), clock=clock)
        queue.enqueue_intent('intent-rc10', REPO, '0.16.0-rc.10')
        lease = queue.acquire_lease('holder-A', 'intent-rc10', ttl_seconds=300)['lease']

        remote_draft = {'created': 0, 'release_id': None}

        def probe_draft():
            if remote_draft['release_id'] is not None:
                return {'exists': True, 'metadata': {'release_id': remote_draft['release_id']}}
            return {'exists': False}

        def apply_draft_lost_response():
            remote_draft['created'] += 1
            remote_draft['release_id'] = 99001
            raise TimeoutError('simulated lost HTTP response after GitHub created draft')

        executor = rq.SingletonReleaseExecutor(
            queue,
            holder_id='holder-A',
            intent_id='intent-rc10',
            fencing_epoch=lease['fencing_epoch'],
            lease_token=lease['lease_token'],
        )
        out1 = executor.execute_effect('release_draft', probe_fn=probe_draft, apply_fn=apply_draft_lost_response)
        self.assertTrue(out1['reconciled_after_lost_response'])
        self.assertEqual(remote_draft['created'], 1)

        # Retrying the effect sees existing remote draft and does NOT invoke apply_fn again.
        out2 = executor.execute_effect(
            'release_draft',
            probe_fn=probe_draft,
            apply_fn=lambda: (_ for _ in ()).throw(AssertionError('must not re-create draft')),
        )
        self.assertTrue(out2['reconciled_existing'])
        self.assertEqual(remote_draft['created'], 1)

    def test_reconcile_expired_lease_stalled_trigger_and_failed_pin_resumes_from_published(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        queue = rq.ReleaseQueue(rq.GitHubGraphQLStateBackend(REPO, api_caller=fake), clock=clock)

        # Intent 1: stalled while publishing (lease expires, remote release already published!)
        queue.enqueue_intent('intent-pub', REPO, '0.16.0-rc.10')
        lease = queue.acquire_lease('holder-crashed', 'intent-pub', ttl_seconds=60)['lease']
        queue.transition_intent(
            'intent-pub', 'Publishing',
            holder_id='holder-crashed', fencing_epoch=1, lease_token=lease['lease_token'],
        )
        queue.mark_operation(
            'intent-pub', 'release_publish', 'in_progress',
            holder_id='holder-crashed', fencing_epoch=1, lease_token=lease['lease_token'],
        )
        queue.mark_operation(
            'intent-pub', 'pin_pr', 'failed',
            holder_id='holder-crashed', fencing_epoch=1, lease_token=lease['lease_token'],
        )

        # Intent 2: queued with no workflow started for > 120s (stalled trigger)
        queue.enqueue_intent('intent-stalled', REPO, '0.16.0-rc.11')

        clock.advance(200)
        report = rq.reconcile(
            queue,
            probes={
                'release_publish': lambda intent: (
                    {'exists': True, 'metadata': {'url': 'https://github.com/example/releases/tag/v0.16.0-rc.10'}}
                    if intent['intent_id'] == 'intent-pub' else {'exists': False}
                ),
            },
            stalled_threshold_seconds=120,
        )
        self.assertEqual(report['schema'], rq.RECONCILE_REPORT_SCHEMA)
        kinds = {a['kind'] for a in report['actions']}
        self.assertIn('expired_lease_reclaimed', kinds)
        self.assertIn('resume_pin_from_published', kinds)
        self.assertIn('stalled_trigger_detected', kinds)
        resume_action = next(a for a in report['actions'] if a['kind'] == 'resume_pin_from_published')
        self.assertFalse(resume_action['republish'])
        self.assertEqual(resume_action['intent_id'], 'intent-pub')
        _, final_lease, intents = queue.read_snapshot()
        self.assertFalse(final_lease['active'])
        self.assertEqual(intents['intent-pub']['state'], 'Published')
        self.assertEqual(intents['intent-pub']['operations']['release_publish']['status'], 'completed')

    def test_main_and_tag_trigger_deduplication(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        queue = rq.ReleaseQueue(rq.GitHubGraphQLStateBackend(REPO, api_caller=fake), clock=clock)

        # 1. Automated main push starts release run 1001 -> authoritative.
        v_main = queue.deduplicate_release_trigger(
            'v0.16.0-rc.10', SHA_A, '1001', 'push_main', repository=REPO, version='0.16.0-rc.10'
        )
        self.assertFalse(v_main['duplicate_intent_trigger'])
        self.assertEqual(v_main['authoritative_run_id'], '1001')

        # 2. App-authenticated tag push fires release.yml run 1002 while 1001 is active -> duplicate!
        v_tag_dup = queue.deduplicate_release_trigger(
            'v0.16.0-rc.10', SHA_A, '1002', 'push_tag', repository=REPO, version='0.16.0-rc.10',
            active_run_checker=lambda run_id: run_id == '1001',
        )
        self.assertTrue(v_tag_dup['duplicate_intent_trigger'])
        self.assertEqual(v_tag_dup['authoritative_run_id'], '1001')

        # 3. Manual tag push with NO active main run -> proceeds as authoritative!
        v_manual_tag = queue.deduplicate_release_trigger(
            'v0.16.0-rc.11', SHA_B, '2001', 'push_tag', repository=REPO, version='0.16.0-rc.11'
        )
        self.assertFalse(v_manual_tag['duplicate_intent_trigger'])
        self.assertEqual(v_manual_tag['authoritative_run_id'], '2001')

        # 4. If main run 1001 died/inactive, a subsequent tag rerun takes authoritative ownership.
        v_tag_retry = queue.deduplicate_release_trigger(
            'v0.16.0-rc.10', SHA_A, '1003', 'push_tag', repository=REPO, version='0.16.0-rc.10',
            active_run_checker=lambda _run_id: False,
        )
        self.assertFalse(v_tag_retry['duplicate_intent_trigger'])
        self.assertEqual(v_tag_retry['authoritative_run_id'], '1003')

        # 5. A racing push_main while push_tag 1003 is actively running is also deduplicated.
        v_main_race = queue.deduplicate_release_trigger(
            'v0.16.0-rc.10', SHA_A, '1004', 'push_main', repository=REPO, version='0.16.0-rc.10',
            active_run_checker=lambda run_id: run_id == '1003',
        )
        self.assertTrue(v_main_race['duplicate_intent_trigger'])
        self.assertEqual(v_main_race['authoritative_run_id'], '1003')

        # 6. Completed intent MUST NEVER be re-claimed even when previous run is inactive!
        intent_id = v_main['intent_id']
        lease = queue.acquire_lease('release-pin-1003-1', intent_id)['lease']
        queue.transition_intent(
            intent_id, 'Completed',
            holder_id=lease['holder_id'], fencing_epoch=lease['fencing_epoch'],
            lease_token=lease['lease_token'], note='pin PR opened',
        )
        queue.release_lease(lease['holder_id'], lease['fencing_epoch'], lease['lease_token'])
        oid_before = fake.refs[rq.STATE_REF]
        v_after_completed = queue.deduplicate_release_trigger(
            'v0.16.0-rc.10', SHA_A, '1005', 'push_tag', repository=REPO, version='0.16.0-rc.10',
            active_run_checker=lambda _run_id: False,
        )
        self.assertTrue(v_after_completed['duplicate_intent_trigger'])
        self.assertEqual(v_after_completed['reason'], 'intent_already_completed')
        self.assertEqual(v_after_completed['authoritative_run_id'], '1003')
        self.assertEqual(fake.refs[rq.STATE_REF], oid_before)
        _, _, intents_after = queue.read_snapshot()
        self.assertEqual(intents_after[intent_id]['state'], 'Completed')
        self.assertEqual(intents_after[intent_id]['active_run']['run_id'], '1003')

    def test_reconcile_expired_lease_advances_completed_tag_and_pin_pr_without_double_probe(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        queue = rq.ReleaseQueue(rq.GitHubGraphQLStateBackend(REPO, api_caller=fake), clock=clock)

        # Case 1: Lease expires while `tag` push was in_progress and remote tag succeeded ->
        # reconciler MUST advance state out of Tagging to Qualifying and record peeled_tag_sha.
        v_tag = queue.deduplicate_release_trigger(
            'v0.16.0-rc.12', SHA_A, '8001', 'push_main', repository=REPO, version='0.16.0-rc.12'
        )
        tag_intent_id = v_tag['intent_id']
        lease_tag = queue.acquire_lease('release-resolve-8001-1', tag_intent_id, ttl_seconds=60)['lease']
        queue.mark_operation(
            tag_intent_id, 'tag', 'in_progress',
            holder_id=lease_tag['holder_id'], fencing_epoch=lease_tag['fencing_epoch'],
            lease_token=lease_tag['lease_token'],
        )
        clock.advance(90)
        tag_probe_calls = []
        report_tag = rq.reconcile(
            queue,
            probes={
                'tag': lambda intent: (
                    tag_probe_calls.append(intent['intent_id'])
                    or {'exists': True, 'metadata': {'sha': SHA_A}}
                ),
            },
        )
        self.assertTrue(report_tag['mutated'])
        self.assertEqual(tag_probe_calls, [tag_intent_id])
        _, lease_after_tag, intents_after_tag = queue.read_snapshot()
        self.assertFalse(lease_after_tag['active'])
        self.assertEqual(intents_after_tag[tag_intent_id]['state'], 'Qualifying')
        self.assertEqual(intents_after_tag[tag_intent_id]['operations']['tag']['status'], 'completed')
        self.assertEqual(intents_after_tag[tag_intent_id]['commit_identities']['peeled_tag_sha'], SHA_A)

        # Case 2: Lease expires while `pin_pr` was in_progress and pin PR was opened ->
        # reconciler MUST advance directly to Completed in one probe, and dedup MUST NOT re-claim it.
        lease_pin = queue.acquire_lease('release-pin-8001-1', tag_intent_id, ttl_seconds=60)['lease']
        queue.transition_intent(
            tag_intent_id, 'Pinning',
            holder_id=lease_pin['holder_id'], fencing_epoch=lease_pin['fencing_epoch'],
            lease_token=lease_pin['lease_token'],
        )
        queue.mark_operation(
            tag_intent_id, 'pin_pr', 'in_progress',
            holder_id=lease_pin['holder_id'], fencing_epoch=lease_pin['fencing_epoch'],
            lease_token=lease_pin['lease_token'],
        )
        clock.advance(90)
        pin_probe_calls = []
        report_pin = rq.reconcile(
            queue,
            probes={
                'pin_pr': lambda intent: (
                    pin_probe_calls.append(intent['intent_id'])
                    or {'exists': True, 'metadata': {'number': 1512, 'url': 'https://github.com/example/pull/1512'}}
                ),
            },
        )
        self.assertTrue(report_pin['mutated'])
        self.assertEqual(pin_probe_calls, [tag_intent_id], 'pin_pr probe must not run twice on expired lease recovery')
        _, lease_after_pin, intents_after_pin = queue.read_snapshot()
        self.assertFalse(lease_after_pin['active'])
        self.assertEqual(intents_after_pin[tag_intent_id]['state'], 'Completed')
        self.assertEqual(intents_after_pin[tag_intent_id]['operations']['pin_pr']['status'], 'completed')
        self.assertEqual(intents_after_pin[tag_intent_id]['operations']['pin_pr']['number'], 1512)
        v_late = queue.deduplicate_release_trigger(
            'v0.16.0-rc.12', SHA_A, '8002', 'push_tag', repository=REPO, version='0.16.0-rc.12',
            active_run_checker=lambda _run_id: False,
        )
        self.assertTrue(v_late['duplicate_intent_trigger'])
        self.assertEqual(v_late['reason'], 'intent_already_completed')

    def test_cli_full_release_lifecycle_transitions_out_of_tagging_to_completed(self):
        with tempfile.TemporaryDirectory() as tmp:
            bare = Path(tmp) / 'state.git'
            subprocess.run(['git', 'init', '--bare', '-q', str(bare)], check=True)
            lease_file = Path(tmp) / 'lease.json'
            gh_out = Path(tmp) / 'github_output'
            self.assertEqual(rq.main([
                '--local-git', str(bare), '--repo', REPO, 'dedup-trigger',
                '--tag', 'v0.16.0-rc.10', '--sha', SHA_A, '--run-id', '7001',
                '--event', 'push_main', '--version', '0.16.0-rc.10',
                '--github-output', str(gh_out),
            ]), 0)
            out_map = dict(line.split('=', 1) for line in gh_out.read_text(encoding='utf-8').splitlines())
            self.assertEqual(out_map['duplicate_intent_trigger'], 'false')
            intent_id = out_map['intent_id']

            self.assertEqual(rq.main([
                '--local-git', str(bare), 'acquire-lease',
                '--holder-id', 'release-resolve-7001-1', '--intent-id', intent_id,
                '--lease-file', str(lease_file),
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'mark-operation',
                '--lease-file', str(lease_file), '--effect', 'tag', '--status', 'completed', '--sha', SHA_A,
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'transition',
                '--lease-file', str(lease_file), '--state', 'Qualifying', '--peeled-tag-sha', SHA_A,
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'heartbeat', '--lease-file', str(lease_file),
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'transition',
                '--lease-file', str(lease_file), '--state', 'Published',
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'mark-operation',
                '--lease-file', str(lease_file), '--effect', 'pin_pr', '--status', 'completed', '--pr-number', '1499',
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'transition',
                '--lease-file', str(lease_file), '--state', 'Completed',
            ]), 0)
            self.assertEqual(rq.main([
                '--local-git', str(bare), 'release-lease', '--lease-file', str(lease_file),
            ]), 0)

            queue = rq.ReleaseQueue(rq.LocalGitStateBackend(bare))
            _, lease, intents = queue.read_snapshot()
            self.assertFalse(lease['active'])
            self.assertEqual(intents[intent_id]['state'], 'Completed')
            self.assertEqual(intents[intent_id]['operations']['tag']['status'], 'completed')
            self.assertEqual(intents[intent_id]['operations']['pin_pr']['number'], 1499)

    def test_reconcile_noop_skips_write_and_cas_retry_does_not_duplicate_actions(self):
        fake = FakeGraphQLGitHub()
        clock = MutableClock()
        backend = rq.GitHubGraphQLStateBackend(REPO, api_caller=fake)
        queue = rq.ReleaseQueue(backend, clock=clock)
        first = queue.enqueue_intent('intent-noop', REPO, '0.16.0-rc.10')
        first_oid = first['oid']

        # Immediate reconcile with nothing expired/stalled -> zero CAS writes, mutated=False.
        report_noop = rq.reconcile(queue, stalled_threshold_seconds=120)
        self.assertFalse(report_noop['mutated'])
        self.assertEqual(report_noop['previous_oid'], first_oid)
        self.assertEqual(report_noop['current_oid'], first_oid)
        self.assertEqual(report_noop['actions'], [])

        # Expired lease + injected CAS conflict on first reconcile write -> actions appear ONCE.
        queue.acquire_lease('holder-stale', 'intent-noop', ttl_seconds=60)
        clock.advance(90)
        fake.inject_conflict_once = True
        report_retry = rq.reconcile(queue, stalled_threshold_seconds=120)
        self.assertTrue(report_retry['mutated'])
        expired_actions = [a for a in report_retry['actions'] if a['kind'] == 'expired_lease_reclaimed']
        self.assertEqual(len(expired_actions), 1, 'CAS retry must never duplicate reconcile actions')

    def test_github_probes_and_active_run_checker(self):
        responses = {
            ('GET', f'repos/{REPO}/actions/runs/5001'): {'status': 'in_progress'},
            ('GET', f'repos/{REPO}/actions/runs/5002'): {'status': 'completed'},
            ('GET', f'repos/{REPO}/git/ref/tags/v0.16.0-rc.10'): {
                'object': {'type': 'commit', 'sha': SHA_A}
            },
            ('GET', f'repos/{REPO}/releases/tags/v0.16.0-rc.10'): {
                'id': 777, 'draft': False, 'html_url': 'https://github.com/example/releases/tag/v0.16.0-rc.10'
            },
            ('GET', f'repos/{REPO}/pulls?head=PakhomovAlexander:release/pin-v0.16.0-rc.10&state=all&per_page=5'): [
                {'number': 1500, 'html_url': 'https://github.com/example/pull/1500'}
            ],
        }
        backend = rq.GitHubGraphQLStateBackend(
            REPO, api_caller=lambda m, e, _p=None: responses[(m, e)]
        )
        checker = rq.make_github_active_run_checker(backend)
        self.assertTrue(checker('5001'))
        self.assertFalse(checker('5002'))

        probes = rq.build_github_probes(backend)
        intent = {
            'tag': 'v0.16.0-rc.10',
            'version': '0.16.0-rc.10',
            'commit_identities': {'landed_sha': SHA_A},
        }
        self.assertEqual(probes['tag'](intent), {'exists': True, 'metadata': {'sha': SHA_A}})
        self.assertTrue(probes['release_publish'](intent)['exists'])
        self.assertEqual(probes['pin_pr'](intent)['metadata']['number'], 1500)

    def test_app_token_minting_is_single_repo_least_privilege(self):
        if shutil.which('openssl') is None:
            self.skipTest('openssl not available')
        with tempfile.TemporaryDirectory() as tmp:
            key_path = Path(tmp) / 'app.pem'
            subprocess.run(['openssl', 'genrsa', '-out', str(key_path), '2048'],
                           check=True, capture_output=True)
            pem = key_path.read_text(encoding='utf-8')
            recorded = []

            def fake_api(method, endpoint, payload=None):
                recorded.append((method, endpoint, payload))
                if endpoint.endswith('/installation'):
                    return {'id': 4242}
                if endpoint == 'app/installations/4242/access_tokens':
                    return {
                        'token': 'ghs_fixtureAppInstallToken12345',
                        'expires_at': '2026-12-23T21:00:00Z',
                        'permissions': payload['permissions'],
                    }
                raise AssertionError(endpoint)

            minted = rq.mint_github_app_token('123456', pem, REPO, api_caller=fake_api)
            self.assertTrue(minted['token'].startswith('ghs_'))
            _, _, token_payload = recorded[1]
            self.assertEqual(token_payload['repositories'], ['afactory'])
            self.assertEqual(token_payload['permissions'], {
                'contents': 'write',
                'pull_requests': 'write',
                'checks': 'write',
                'actions': 'read',
            })


class TestCandidateToTagTransition(unittest.TestCase):
    def _fixture(self, *, version='0.16.0-rc.10', context='release_pr', labels=(),
                 verified_matrix=None, commit_sha=SHA_A, landed_sha=SHA_A,
                 peeled_tag_sha=SHA_A, pr_head_sha=SHA_A, merge_group_sha=None,
                 synthetic_merge_sha=None, pr_numbers=(1475,), merge_group_members=()):
        plan = tc.resolve(list(labels), context, commit_sha, version)
        if verified_matrix is None:
            verified_matrix = {'Linux': plan['selected'], 'macOS': plan['selected']}
        qid = tc.build_qualification_identity(
            repository=REPO,
            version=version,
            commit_sha=commit_sha,
            tree_sha=TREE_A,
            commit_identities={
                'pr_head_sha': pr_head_sha,
                'synthetic_merge_sha': synthetic_merge_sha,
                'merge_group_sha': merge_group_sha,
                'landed_sha': None,
                'peeled_tag_sha': None,
            },
            candidate_context=context,
            labels=list(labels),
            pr_numbers=list(pr_numbers),
            merge_group_members=list(merge_group_members),
            harness_digest=HARNESS_DIGEST,
            devrec_digest=DEVREC_DIGEST,
            verified_matrix=verified_matrix,
            required_targets=TARGETS,
            catalog_sha256=plan['catalog_sha256'],
        )
        source_pr = {
            'repository': REPO,
            'number': 1475,
            'merge_commit_sha': landed_sha,
            'base': 'main',
            'head': 'release/v' + version,
            'merged_at': '2026-12-23T20:00:00Z',
        }
        binding = {
            'tag': 'v' + version,
            'version': version,
            'peeled_tag_sha': peeled_tag_sha,
            'landed_sha': landed_sha,
            'tree_sha': TREE_A,
            'source_pr': source_pr,
            'labels': list(labels),
            'harness_digest': HARNESS_DIGEST,
            'devrec_digest': DEVREC_DIGEST,
            'required_targets': TARGETS,
        }
        final_plan = tc.resolve(list(labels), 'tagged_release_pr', landed_sha, version)
        return qid, binding, final_plan

    def test_valid_rc_release_pr_superset_transition_accepted(self):
        # RC release_pr runs functional+e2e+uix; tagged_release_pr requires functional+uix (superset!).
        qid, binding, final_plan = self._fixture(version='0.16.0-rc.10', context='release_pr')
        self.assertEqual(final_plan['selected'], ['functional', 'uix'])
        verdict = rtp.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertTrue(verdict['reuse_attested'], verdict)
        self.assertEqual(verdict['candidate_context'], 'release_pr')
        self.assertEqual(verdict['final_context'], 'tagged_release_pr')

    def test_valid_stable_merge_group_transition_accepted(self):
        member = {
            'number': 1475, 'head_sha': SHA_B, 'head_ref': 'release/v0.16.0',
            'base_ref': 'main', 'labels': ['release:full'],
        }
        qid, binding, final_plan = self._fixture(
            version='0.16.0', context='merge_group', labels=['release:full'],
            pr_head_sha=SHA_B, merge_group_sha=SHA_A, merge_group_members=[member],
        )
        self.assertEqual(final_plan['selected'], ['functional', 'e2e', 'uix', 'perf'])
        verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertTrue(verdict['reuse_attested'], verdict)

    def test_same_tree_different_commit_sha_squash_or_rebase_rejected(self):
        # Negative Test Matrix #1: Same tree_sha, different landed SHA (--squash / --rebase).
        qid, binding, final_plan = self._fixture(commit_sha=SHA_A, landed_sha=SHA_B, peeled_tag_sha=SHA_B)
        verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertFalse(verdict['reuse_attested'])
        self.assertTrue(any('commit_sha_mismatch' in r for r in verdict['reasons']), verdict)

    def test_synthetic_merge_sha_never_promoted(self):
        with self.assertRaisesRegex(ValueError, 'synthetic_merge_sha'):
            self._fixture(commit_sha=SHA_SYNTH, synthetic_merge_sha=SHA_SYNTH,
                          pr_head_sha=SHA_SYNTH, landed_sha=SHA_SYNTH, peeled_tag_sha=SHA_SYNTH)

    def test_changed_release_labels_between_candidate_and_tag_rejected(self):
        qid, binding, _ = self._fixture(labels=[])
        binding['labels'] = ['release:full']
        final_plan = tc.resolve(['release:full'], 'tagged_release_pr', SHA_A, '0.16.0-rc.10')
        verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertFalse(verdict['reuse_attested'])
        self.assertTrue(any('release_labels_changed' in r for r in verdict['reasons']), verdict)

    def test_ambiguous_merge_group_membership_rejected(self):
        members = [
            {'number': 1475, 'head_sha': SHA_B, 'head_ref': 'release/v0.16.0-rc.10',
             'base_ref': 'main', 'labels': []},
            {'number': 1476, 'head_sha': SHA_C, 'head_ref': 'feat/unrelated',
             'base_ref': 'main', 'labels': []},
        ]
        qid, binding, final_plan = self._fixture(
            context='merge_group', merge_group_sha=SHA_A,
            pr_numbers=(1475, 1476), merge_group_members=members,
        )
        verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertFalse(verdict['reuse_attested'])
        self.assertTrue(any('ambiguous_merge_group_membership' in r for r in verdict['reasons']), verdict)

    def test_incomplete_platform_or_class_coverage_rejected(self):
        # Missing macOS platform coverage
        qid, binding, final_plan = self._fixture(verified_matrix={'Linux': ['functional', 'e2e', 'uix']})
        verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
        self.assertFalse(verdict['reuse_attested'])
        self.assertTrue(any('incomplete_platform_class_coverage' in r for r in verdict['reasons']), verdict)

        # Stable release missing e2e on macOS
        qid2, binding2, final_plan2 = self._fixture(
            version='0.16.0',
            verified_matrix={'Linux': ['functional', 'e2e', 'uix'], 'macOS': ['functional', 'uix']},
        )
        verdict2 = tc.verify_candidate_to_tag_transition(qid2, binding2, final_plan2)
        self.assertFalse(verdict2['reuse_attested'])
        self.assertTrue(any('incomplete_platform_class_coverage' in r for r in verdict2['reasons']), verdict2)

    def test_changed_harness_devrec_tree_or_targets_rejected(self):
        for field, bad_value, expected_code in (
            ('harness_digest', 'sha256:' + 'f' * 64, 'harness_digest_mismatch'),
            ('devrec_digest', 'sha256:' + 'f' * 64, 'devrec_digest_mismatch'),
            ('tree_sha', TREE_B, 'tree_sha_mismatch'),
            ('required_targets', ['x86_64-unknown-linux-musl'], 'required_targets_mismatch'),
            ('source_pr', None, 'missing_source_pr_provenance'),
        ):
            with self.subTest(field=field):
                qid, binding, final_plan = self._fixture()
                binding[field] = bad_value
                verdict = tc.verify_candidate_to_tag_transition(qid, binding, final_plan)
                self.assertFalse(verdict['reuse_attested'])
                self.assertTrue(any(expected_code in r for r in verdict['reasons']), verdict)


class TestTrustedProducerAndAttestation(unittest.TestCase):
    def _make_git_repo(self, directory):
        repo = Path(directory) / 'repo'
        repo.mkdir()
        env = {
            **os.environ,
            'GIT_AUTHOR_NAME': 'Test', 'GIT_AUTHOR_EMAIL': 'test@example.invalid',
            'GIT_COMMITTER_NAME': 'Test', 'GIT_COMMITTER_EMAIL': 'test@example.invalid',
        }

        def git(*args):
            return subprocess.check_output(['git', *args], cwd=repo, env=env, text=True).strip()

        git('init', '-q', '-b', 'main')
        for rel in (
            '.github/workflows/ci.yml',
            '.github/workflows/validate.yml',
            '.github/workflows/release.yml',
            '.github/workflows/attest-release.yml',
            '.github/workflows/reconcile-release.yml',
            '.github/actions/sccache-cache/action.yml',
            '.github/actions/cargo-cache/action.yml',
            '.config/devrec/.devrec/fragments/tests-scripts-fixture.json',
            'scripts/test-classes.py',
            'scripts/release-test-policy.py',
            'scripts/release_policy.py',
            'scripts/release-attestation.py',
            'scripts/release-queue.py',
            'scripts/devrec_records.py',
            'scripts/performance/cli.py',
            'scripts/performance/perflab/kernel_guard.py',
        ):
            p = repo / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(f'# trusted fixture {rel}\n', encoding='utf-8')
        (repo / 'Cargo.toml').write_text('[workspace.package]\nversion = "0.16.0-rc.10"\n', encoding='utf-8')
        git('add', '.')
        git('commit', '-qm', 'trusted main base')
        trusted_sha = git('rev-parse', 'HEAD')

        # Candidate commit changing only Cargo.toml version metadata (orchestration untouched).
        (repo / 'CHANGELOG.md').write_text('## [0.16.0-rc.10]\n', encoding='utf-8')
        git('add', '.')
        git('commit', '-qm', 'release candidate')
        candidate_sha = git('rev-parse', 'HEAD')
        candidate_tree = git('rev-parse', f'{candidate_sha}^{{tree}}')
        return repo, git, trusted_sha, candidate_sha, candidate_tree

    def _producer_inputs(self, tmp_dir, *, trusted_sha, candidate_sha, candidate_tree, version='0.16.0-rc.10'):
        import zipfile
        tar_dir = Path(tmp_dir) / 'tarballs'
        tar_dir.mkdir(exist_ok=True)
        zip_dir = Path(tmp_dir) / 'zips'
        zip_dir.mkdir(exist_ok=True)
        tag = 'v' + version
        artifacts_meta = []
        job_id_by_target = {}
        jobs = [
            {'id': 5001, 'name': 'base-lint-policy', 'status': 'completed', 'conclusion': 'success',
             'labels': ['ubuntu-24.04-8core']},
            {'id': 5002, 'name': 'check', 'status': 'completed', 'conclusion': 'success',
             'labels': ['ubuntu-latest']},
        ]
        for idx, target in enumerate(TARGETS, start=1):
            name = f'af-{tag}-{target}.tar.gz'
            body = f'binary payload for {target}\n'.encode('utf-8')
            (tar_dir / name).write_bytes(body)
            artifact_id = 8000 + idx
            zip_path = zip_dir / f'{artifact_id}.zip'
            with zipfile.ZipFile(zip_path, 'w') as zf:
                zf.writestr(name, body)
            outer_zip_sha = hashlib.sha256(zip_path.read_bytes()).hexdigest()
            jid = 5100 + idx
            job_id_by_target[target] = jid
            jobs.append({
                'id': jid,
                'name': f'build-release-bin ({target})',
                'status': 'completed',
                'conclusion': 'success',
                'labels': ['self-hosted', 'macOS', 'ARM64', 'macos-release'] if 'darwin' in target else ['ubuntu-24.04-8core'],
            })
            # Match real GitHub Actions v4+ API: digest and size_in_bytes describe the OUTER .zip!
            artifacts_meta.append({
                'id': artifact_id,
                'name': name,
                'expired': False,
                'size_in_bytes': zip_path.stat().st_size,
                'digest': 'sha256:' + outer_zip_sha,
                'workflow_run': {'id': 90001, 'head_sha': candidate_sha},
            })

        run_meta = {
            'id': 90001,
            'run_attempt': 1,
            'event': 'pull_request',
            'status': 'completed',
            'conclusion': 'success',
            'head_sha': candidate_sha,
            'head_branch': 'release/' + tag,
            'path': '.github/workflows/ci.yml',
            'repository': {'full_name': REPO},
            'head_repository': {'full_name': REPO},
            # Real GitHub records local reusable `./.github/workflows/validate.yml` with the
            # executed commit SHA (candidate_sha / PR merge commit), NOT main HEAD (trusted_sha).
            'referenced_workflows': [
                {'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge', 'sha': candidate_sha},
            ],
        }
        plan = tc.resolve([], 'release_pr', candidate_sha, version)
        qid = tc.build_qualification_identity(
            repository=REPO,
            version=version,
            commit_sha=candidate_sha,
            tree_sha=candidate_tree,
            commit_identities={
                'pr_head_sha': candidate_sha,
                'synthetic_merge_sha': None,
                'merge_group_sha': None,
                'landed_sha': None,
                'peeled_tag_sha': None,
            },
            candidate_context='release_pr',
            labels=[],
            pr_numbers=[1475],
            harness_digest=HARNESS_DIGEST,
            devrec_digest=DEVREC_DIGEST,
            verified_matrix={'Linux': plan['selected'], 'macOS': plan['selected']},
            required_targets=TARGETS,
            catalog_sha256=plan['catalog_sha256'],
        )
        tag_binding = {
            'tag': tag,
            'version': version,
            'peeled_tag_sha': candidate_sha,
            'landed_sha': candidate_sha,
            'tree_sha': candidate_tree,
            'source_pr': {
                'repository': REPO,
                'number': 1475,
                'merge_commit_sha': candidate_sha,
                'base': 'main',
                'head': 'release/' + tag,
                'merged_at': '2026-12-23T20:05:00Z',
            },
            'labels': [],
            'harness_digest': HARNESS_DIGEST,
            'devrec_digest': DEVREC_DIGEST,
            'required_targets': TARGETS,
        }
        final_plan = tc.resolve([], 'tagged_release_pr', candidate_sha, version)
        required_jobs = [j['name'] for j in jobs]
        return run_meta, {1: jobs}, required_jobs, artifacts_meta, job_id_by_target, tar_dir, zip_dir, qid, tag_binding, final_plan

    def test_end_to_end_issue_minisign_sign_and_verify_passes(self):
        if shutil.which('minisign') is None:
            self.skipTest('minisign not installed')
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, tag_binding, final_plan = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            statement = ra.issue_attestation(
                repository=REPO,
                run_metadata=run_meta,
                jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs,
                artifacts_metadata=artifacts_meta,
                qualification_identity=qid,
                trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest,
                tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir,
                job_id_by_target=job_map,
                repo_root=repo,
            )
            # Statement MUST record inner .tar.gz SHA-256 and byte length, never outer .zip digest/size.
            for art in statement['artifacts']:
                disk_tar = tar_dir / art['name']
                self.assertEqual(art['tarball_sha256'], ra.sha256_file(disk_tar))
                self.assertEqual(art['size_bytes'], disk_tar.stat().st_size)

            # Generate ephemeral minisign keypair and verify CLI end-to-end.
            sec_key = Path(tmp) / 'attest.key'
            pub_key = Path(tmp) / 'attest.pub'
            subprocess.run(['minisign', '-G', '-W', '-s', str(sec_key), '-p', str(pub_key)],
                           check=True, capture_output=True)
            att_path = Path(tmp) / 'attestation.json'
            att_path.write_bytes(ra.canonical_json_bytes(statement))
            sig_path = ra.sign_attestation_file(att_path, sec_key)

            binding_path = Path(tmp) / 'binding.json'
            plan_path = Path(tmp) / 'plan.json'
            out_path = Path(tmp) / 'github_output'
            binding_path.write_text(json.dumps(tag_binding), encoding='utf-8')
            plan_path.write_text(json.dumps(final_plan), encoding='utf-8')

            # Simulate post-merge verification when main has advanced past pre-merge trusted_sha
            # (candidate_sha != trusted_sha) while orchestration tree digest stays identical!
            expected_target_args = [arg for t in TARGETS for arg in ('--expected-target', t)]
            rc = ra.main([
                'verify',
                '--attestation', str(att_path),
                '--signature', str(sig_path),
                '--public-key', str(pub_key),
                '--remote-tag-binding', str(binding_path),
                '--final-tagged-plan', str(plan_path),
                '--repository', REPO,
                '--trusted-orchestration-sha', candidate_sha,
                '--expected-harness-digest', HARNESS_DIGEST,
                '--expected-devrec-digest', DEVREC_DIGEST,
                *expected_target_args,
                '--repo-root', str(repo),
                '--github-output', str(out_path),
                '--strict',
            ])
            self.assertEqual(rc, 0)
            self.assertIn('reuse_attested=true', out_path.read_text(encoding='utf-8'))

            # Negative: if main later mutates an orchestration file, post-merge verify MUST fail closed!
            (repo / '.github/workflows/validate.yml').write_text('name: Mutated Validate\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'mutate orchestration on main')
            mutated_main_sha = git('rev-parse', 'HEAD')
            out_path_mut = Path(tmp) / 'github_output_mut'
            rc_mut = ra.main([
                'verify',
                '--attestation', str(att_path),
                '--signature', str(sig_path),
                '--public-key', str(pub_key),
                '--remote-tag-binding', str(binding_path),
                '--final-tagged-plan', str(plan_path),
                '--repository', REPO,
                '--trusted-orchestration-sha', mutated_main_sha,
                '--expected-harness-digest', HARNESS_DIGEST,
                '--expected-devrec-digest', DEVREC_DIGEST,
                *expected_target_args,
                '--repo-root', str(repo),
                '--github-output', str(out_path_mut),
                '--strict',
            ])
            self.assertEqual(rc_mut, 1)
            self.assertIn('reuse_attested=false', out_path_mut.read_text(encoding='utf-8'))

            # Negative: tamper 1 byte of signed attestation -> CLI verify fails closed!
            att_path.write_text(att_path.read_text(encoding='utf-8') + ' ', encoding='utf-8')
            out_path2 = Path(tmp) / 'github_output2'
            rc_tampered = ra.main([
                'verify',
                '--attestation', str(att_path),
                '--signature', str(sig_path),
                '--public-key', str(pub_key),
                '--remote-tag-binding', str(binding_path),
                '--final-tagged-plan', str(plan_path),
                '--repository', REPO,
                '--trusted-orchestration-sha', candidate_sha,
                '--expected-harness-digest', HARNESS_DIGEST,
                '--expected-devrec-digest', DEVREC_DIGEST,
                *expected_target_args,
                '--repo-root', str(repo),
                '--github-output', str(out_path2),
                '--strict',
            ])
            self.assertEqual(rc_tampered, 1)
            self.assertIn('reuse_attested=false', out_path2.read_text(encoding='utf-8'))

    def test_verify_cli_computes_and_enforces_harness_devrec_and_targets_by_default(self):
        if shutil.which('minisign') is None:
            self.skipTest('minisign not installed')
        import io
        from unittest import mock
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, tag_binding, final_plan = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            statement = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
            )
            sec_key = Path(tmp) / 'attest.key'
            pub_key = Path(tmp) / 'attest.pub'
            subprocess.run(['minisign', '-G', '-W', '-s', str(sec_key), '-p', str(pub_key)],
                           check=True, capture_output=True)
            att_path = Path(tmp) / 'attestation.json'
            att_path.write_bytes(ra.canonical_json_bytes(statement))
            sig_path = ra.sign_attestation_file(att_path, sec_key)
            binding_path = Path(tmp) / 'binding.json'
            plan_path = Path(tmp) / 'plan.json'
            binding_path.write_text(json.dumps(tag_binding), encoding='utf-8')
            plan_path.write_text(json.dumps(final_plan), encoding='utf-8')

            base_argv = [
                'verify',
                '--attestation', str(att_path),
                '--signature', str(sig_path),
                '--public-key', str(pub_key),
                '--remote-tag-binding', str(binding_path),
                '--final-tagged-plan', str(plan_path),
                '--repository', REPO,
                '--trusted-orchestration-sha', candidate_sha,
                '--repo-root', str(repo),
                '--strict',
            ]
            matching_matrix = {'include': [{'target': t} for t in TARGETS]}

            # Default CLI path (no --expected-* flags) computes all three from --repo-root and succeeds when matching.
            out_ok = Path(tmp) / 'out_ok'
            with (mock.patch.object(ra, 'verify_exact_harness', return_value=HARNESS_DIGEST) as mock_h,
                  mock.patch.object(ra, 'compute_devrec_digest', return_value=DEVREC_DIGEST) as mock_d,
                  mock.patch.object(ra.release_policy, 'build_matrix', return_value=matching_matrix) as mock_m):
                rc_ok = ra.main([*base_argv, '--github-output', str(out_ok)])
            self.assertEqual(rc_ok, 0)
            self.assertIn('reuse_attested=true', out_ok.read_text(encoding='utf-8'))
            mock_h.assert_called_once_with(str(repo))
            mock_d.assert_called_once_with(str(repo))
            mock_m.assert_called_once_with(Path(repo))

            # Drift in ANY of harness_digest, devrec_digest, or build_matrix targets MUST fail closed on default CLI!
            drift_cases = (
                ('harness_drift', 'sha256:' + '9' * 64, DEVREC_DIGEST, matching_matrix, 'harness_digest_mismatch'),
                ('devrec_drift', HARNESS_DIGEST, 'sha256:' + '8' * 64, matching_matrix, 'devrec_digest_mismatch'),
                ('target_drift', HARNESS_DIGEST, DEVREC_DIGEST,
                 {'include': [{'target': TARGETS[0]}, {'target': 'riscv64gc-unknown-linux-musl'}]},
                 'required_targets_mismatch'),
            )
            for label, h_val, d_val, m_val, expected_reason in drift_cases:
                with self.subTest(case=label):
                    out_file = Path(tmp) / f'out_{label}'
                    stdout_buf = io.StringIO()
                    with (mock.patch.object(ra, 'verify_exact_harness', return_value=h_val),
                          mock.patch.object(ra, 'compute_devrec_digest', return_value=d_val),
                          mock.patch.object(ra.release_policy, 'build_matrix', return_value=m_val),
                          mock.patch.object(sys, 'stdout', stdout_buf)):
                        rc = ra.main([*base_argv, '--github-output', str(out_file)])
                    self.assertEqual(rc, 1)
                    self.assertIn('reuse_attested=false', out_file.read_text(encoding='utf-8'))
                    verdict = json.loads(stdout_buf.getvalue())
                    self.assertFalse(verdict['reuse_attested'])
                    self.assertTrue(any(expected_reason in r for r in verdict['reasons']), verdict)

    def test_altered_checkout_local_composite_action_and_policy_script_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, trusted_sha, candidate_sha, _tree = self._make_git_repo(tmp)
            _, entries = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            self.assertIn('.github/actions/sccache-cache/action.yml', entries)
            self.assertIn('.config/devrec/.devrec/fragments/tests-scripts-fixture.json', entries)
            self.assertIn('.github/workflows/ci.yml', entries)
            self.assertIn('scripts/test-classes.py', entries)
            # Batch git blob digest MUST match on-disk compute_orchestration_digest identically.
            git_digest, git_entries = ra.compute_git_orchestration_digest(repo, candidate_sha)
            disk_digest, disk_entries = ra.compute_orchestration_digest(repo)
            self.assertEqual(git_digest, disk_digest)
            self.assertEqual(git_entries, disk_entries)
            # Negative case: candidate PR alters checkout-local composite action without touching validate.yml!
            action = repo / '.github/actions/sccache-cache/action.yml'
            action.write_text('# malicious candidate action override\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'tamper local composite action')
            tampered_action_sha = git('rev-parse', 'HEAD')
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_orchestration_mutation'):
                ra.verify_candidate_orchestration_unchanged(repo, tampered_action_sha, trusted_sha)

            # Negative case: candidate PR adds a new action under .github/actions/
            git('reset', '--hard', trusted_sha)
            new_action = repo / '.github/actions/injected/action.yml'
            new_action.parent.mkdir(parents=True, exist_ok=True)
            new_action.write_text('runs:\n  using: composite\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'inject new composite action')
            injected_sha = git('rev-parse', 'HEAD')
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_orchestration_mutation'):
                ra.verify_candidate_orchestration_unchanged(repo, injected_sha, trusted_sha)

            # Negative case: candidate PR alters policy script scripts/test-classes.py
            git('reset', '--hard', trusted_sha)
            (repo / 'scripts/test-classes.py').write_text('# weakened policy\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'tamper policy script')
            tampered_policy_sha = git('rev-parse', 'HEAD')
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_orchestration_mutation'):
                ra.verify_candidate_orchestration_unchanged(repo, tampered_policy_sha, trusted_sha)

            # Negative case: candidate PR or main mutates DevRec record under .config/devrec/
            git('reset', '--hard', trusted_sha)
            (repo / '.config/devrec/.devrec/fragments/tests-scripts-fixture.json').write_text(
                '{"mutated": true}\n', encoding='utf-8'
            )
            git('add', '.')
            git('commit', '-qm', 'tamper devrec fragment')
            tampered_devrec_sha = git('rev-parse', 'HEAD')
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_orchestration_mutation'):
                ra.verify_candidate_orchestration_unchanged(repo, tampered_devrec_sha, trusted_sha)

    def test_substituted_producer_fork_workflow_artifact_and_tarball_tamper_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _, _ = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)

            # 1. Substituted repository
            bad_run = dict(run_meta, repository={'full_name': 'attacker/afactory'})
            with self.assertRaisesRegex(ra.AttestationError, 'substituted_producer_repo'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=bad_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 2. Fork PR producer
            fork_run = dict(run_meta, head_repository={'full_name': 'forker/afactory'})
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_fork_producer'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=fork_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 3. Substituted caller workflow
            bad_wf_run = dict(run_meta, path='.github/workflows/forged.yml')
            with self.assertRaisesRegex(ra.AttestationError, 'substituted_caller_workflow'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=bad_wf_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 3b. Executed reusable workflow commit (wf_sha) altered validate.yml -> rejected!
            (repo / '.github/workflows/validate.yml').write_text('name: Tampered Validate\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'tamper reusable workflow')
            tampered_wf_sha = git('rev-parse', 'HEAD')
            tampered_wf_run = dict(
                run_meta,
                referenced_workflows=[{
                    'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge',
                    'sha': tampered_wf_sha,
                }],
            )
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_orchestration_mutation'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=tampered_wf_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 4. Artifact substituted from a different workflow run ID
            bad_artifacts = [dict(a) for a in artifacts_meta]
            bad_artifacts[0] = dict(bad_artifacts[0], workflow_run={'id': 77777, 'head_sha': candidate_sha})
            with self.assertRaisesRegex(ra.AttestationError, 'substituted_artifact_producer'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=bad_artifacts,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 5a. Missing tarball_dir and artifact_zip_dir MUST fail closed (never copy outer .zip digest!)
            with self.assertRaisesRegex(ra.AttestationError, 'missing_tarball_dir'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=None,
                    artifact_zip_dir=None, job_id_by_target=job_map, repo_root=repo,
                )

            # 5b. Tampered extracted tarball bytes on disk relative to verified zip member
            first_tar = tar_dir / artifacts_meta[0]['name']
            orig_bytes = first_tar.read_bytes()
            first_tar.write_bytes(b'corrupted bytes')
            with self.assertRaisesRegex(ra.AttestationError, 'tarball_digest_mismatch'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )
            first_tar.write_bytes(orig_bytes)

            # 5c. Tampered outer .zip relative to GitHub API artifact.digest -> rejected!
            first_zip = zip_dir / f"{artifacts_meta[0]['id']}.zip"
            first_zip.write_bytes(b'corrupted outer zip')
            with self.assertRaisesRegex(ra.AttestationError, 'artifact_zip_digest_mismatch'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

    def test_synthetic_pr_merge_wf_sha_and_post_merge_main_advance_verification(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            # Case A: Clean synthetic PR merge commit when main has NOT advanced past PR base:
            # 2-parent merge of (trusted_sha, candidate_sha) has synth_merge_sha != candidate_sha
            # AND synth_merge_sha^{tree} == candidate_sha^{tree}.
            git('checkout', '-q', '-b', 'clean-synth-merge', trusted_sha)
            git('merge', '--no-ff', '-qm', 'clean synthetic PR merge commit', candidate_sha)
            clean_synth_sha = git('rev-parse', 'HEAD')
            self.assertNotEqual(clean_synth_sha, trusted_sha)
            self.assertNotEqual(clean_synth_sha, candidate_sha)
            self.assertEqual(git('rev-parse', f'{clean_synth_sha}^{{tree}}'), candidate_tree)

            # Case B: Main advances with an unrelated non-orchestration commit, then GitHub creates
            # a 2-parent synthetic PR merge commit whose tree DIVERGES from candidate_sha^{tree}!
            git('checkout', '-q', '-b', 'main-advance', trusted_sha)
            (repo / 'README.md').write_text('post-base main commit\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'main advance without orchestration change')
            main_advanced_sha = git('rev-parse', 'HEAD')
            git('merge', '--no-ff', '-qm', 'diverged synthetic PR merge commit', candidate_sha)
            diverged_synth_sha = git('rev-parse', 'HEAD')
            self.assertNotEqual(git('rev-parse', f'{diverged_synth_sha}^{{tree}}'), candidate_tree)

            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, tag_binding, final_plan = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            run_meta_clean_synth = dict(
                run_meta,
                referenced_workflows=[{
                    'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge',
                    'sha': clean_synth_sha,
                }],
            )
            run_meta_diverged_synth = dict(
                run_meta,
                referenced_workflows=[{
                    'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge',
                    'sha': diverged_synth_sha,
                }],
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)

            # Issuance and validate-producer SUCCEED when synthetic merge tree == candidate_sha^{tree}.
            statement = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta_clean_synth, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
            )
            run_json = Path(tmp) / 'run.json'
            run_json.write_text(json.dumps(run_meta_clean_synth), encoding='utf-8')
            rc_val = ra.main([
                'validate-producer',
                '--repository', REPO,
                '--run-metadata', str(run_json),
                '--trusted-orchestration-sha', trusted_sha,
                '--repo-root', str(repo),
            ])
            self.assertEqual(rc_val, 0)

            # Issuance and validate-producer MUST FAIL CLOSED when main advanced and
            # synthetic merge tree diverged from candidate_sha^{tree}!
            with self.assertRaisesRegex(ra.AttestationError, 'synthetic_merge_tree_mismatch'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta_diverged_synth, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )
            run_json_div = Path(tmp) / 'run_diverged.json'
            run_json_div.write_text(json.dumps(run_meta_diverged_synth), encoding='utf-8')
            with self.assertRaisesRegex(ra.AttestationError, 'synthetic_merge_tree_mismatch'):
                ra.main([
                    'validate-producer',
                    '--repository', REPO,
                    '--run-metadata', str(run_json_div),
                    '--trusted-orchestration-sha', trusted_sha,
                    '--repo-root', str(repo),
                ])

            # resolve_candidate_prs accepts executed_plan at clean_synth_sha, and rejects diverged_synth_sha!
            pr_api = lambda _ep: {
                'number': 1475,
                'labels': [],
                'head': {'sha': candidate_sha, 'ref': 'release/v0.16.0-rc.10', 'repo': {'full_name': REPO}},
                'base': {'ref': 'main', 'repo': {'full_name': REPO}},
            }
            clean_plan = tc.resolve([], 'release_pr', clean_synth_sha, '0.16.0-rc.10')
            pr_info_clean = ra.resolve_candidate_prs(
                dict(run_meta_clean_synth, pull_requests=[{'number': 1475}]),
                REPO, candidate_sha, api_get=pr_api, repo_root=repo, executed_plan=clean_plan,
            )
            self.assertEqual(pr_info_clean['pr_numbers'], [1475])

            diverged_plan = tc.resolve([], 'release_pr', diverged_synth_sha, '0.16.0-rc.10')
            with self.assertRaisesRegex(ra.AttestationError, 'synthetic_merge_tree_mismatch'):
                ra.resolve_candidate_prs(
                    dict(run_meta_diverged_synth, pull_requests=[{'number': 1475}]),
                    REPO, candidate_sha, api_get=pr_api, repo_root=repo, executed_plan=diverged_plan,
                )

            # Unrelated executed_plan SHA matching neither candidate_sha nor wf_sha MUST fail closed.
            unrelated_plan = tc.resolve([], 'release_pr', main_advanced_sha, '0.16.0-rc.10')
            with self.assertRaisesRegex(ra.AttestationError, 'executed_plan_sha_mismatch'):
                ra.resolve_candidate_prs(
                    dict(run_meta_clean_synth, pull_requests=[{'number': 1475}]),
                    REPO, candidate_sha, api_get=pr_api, repo_root=repo, executed_plan=unrelated_plan,
                )

            # Unfetched/unknown wf_sha MUST fail closed with uninspectable_orchestration_commit.
            unknown_wf_run = dict(
                run_meta,
                referenced_workflows=[{
                    'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge',
                    'sha': 'f' * 40,
                }],
            )
            with self.assertRaisesRegex(ra.AttestationError, 'uninspectable_orchestration_commit'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=unknown_wf_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # Post-merge verification succeeds when main advanced to main_advanced_sha != trusted_sha
            # with identical orchestration_tree_digest, and fails if orchestration later drifts.
            post_digest, _ = ra.compute_git_orchestration_digest(repo, main_advanced_sha)
            verdict_ok = ra.verify_attestation(
                statement, remote_tag_binding=tag_binding, final_tagged_plan=final_plan,
                expected_repository=REPO, expected_trusted_orchestration_sha=main_advanced_sha,
                expected_orchestration_digest=post_digest,
            )
            self.assertTrue(verdict_ok['reuse_attested'], verdict_ok)

            verdict_drift = ra.verify_attestation(
                statement, remote_tag_binding=tag_binding, final_tagged_plan=final_plan,
                expected_repository=REPO, expected_trusted_orchestration_sha=main_advanced_sha,
                expected_orchestration_digest='sha256:' + '9' * 64,
            )
            self.assertFalse(verdict_drift['reuse_attested'])
            self.assertTrue(any('orchestration_digest_mismatch' in r for r in verdict_drift['reasons']))

    def test_artifact_zip_only_mode_hashes_inner_tarball_and_rejects_corrupt_zip(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _, _ = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)

            # Passing tarball_dir=None with artifact_zip_dir verifies outer .zip digest and
            # computes tarball_sha256/size_bytes strictly from extracted inner .tar.gz!
            statement = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=None,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
            )
            meta_by_name = {a['name']: a for a in artifacts_meta}
            for art in statement['artifacts']:
                disk_tar = tar_dir / art['name']
                api_art = meta_by_name[art['name']]
                self.assertEqual(art['tarball_sha256'], ra.sha256_file(disk_tar))
                self.assertEqual(art['size_bytes'], disk_tar.stat().st_size)
                self.assertNotEqual('sha256:' + art['tarball_sha256'], api_art['digest'])
                self.assertNotEqual(art['size_bytes'], api_art['size_in_bytes'])

            # Corrupt zip bytes even with matching outer API digest MUST fail closed with corrupt_artifact_zip.
            corrupt_path = zip_dir / f"{artifacts_meta[0]['id']}.zip"
            corrupt_bytes = b'not a valid zip archive'
            corrupt_path.write_bytes(corrupt_bytes)
            bad_meta = [dict(a) for a in artifacts_meta]
            bad_meta[0] = dict(bad_meta[0], digest='sha256:' + hashlib.sha256(corrupt_bytes).hexdigest())
            with self.assertRaisesRegex(ra.AttestationError, 'corrupt_artifact_zip'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=bad_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=None,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

    def test_validate_producer_metadata_only_blocks_forks_before_git_fetch(self):
        with tempfile.TemporaryDirectory() as tmp:
            run_json = Path(tmp) / 'run.json'
            valid_run = {
                'id': 90001,
                'run_attempt': 1,
                'event': 'pull_request',
                'status': 'completed',
                'conclusion': 'success',
                'head_sha': SHA_A,
                'path': '.github/workflows/ci.yml',
                'repository': {'full_name': REPO},
                'head_repository': {'full_name': REPO},
                'referenced_workflows': [
                    {'path': f'{REPO}/.github/workflows/validate.yml@refs/pull/1475/merge', 'sha': SHA_B},
                ],
            }
            run_json.write_text(json.dumps(valid_run), encoding='utf-8')
            # Valid metadata succeeds without requiring any git repo or trusted SHA.
            self.assertEqual(
                ra.main(['validate-producer', '--metadata-only', '--repository', REPO, '--run-metadata', str(run_json)]),
                0,
            )
            # Fork PR metadata fails closed immediately before any git fetch.
            fork_run = dict(valid_run, head_repository={'full_name': 'attacker/afactory'})
            run_json.write_text(json.dumps(fork_run), encoding='utf-8')
            with self.assertRaisesRegex(ra.AttestationError, 'untrusted_fork_producer'):
                ra.main(['validate-producer', '--metadata-only', '--repository', REPO, '--run-metadata', str(run_json)])

    def test_forged_same_name_job_superseded_attempt_and_untrusted_runner_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _, _ = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)

            # 1. Forged duplicate same-name job in the same attempt
            dup_jobs = {1: [*jobs_by_attempt[1], dict(jobs_by_attempt[1][0], id=9999)]}
            with self.assertRaisesRegex(ra.AttestationError, 'forged_duplicate_job_name'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_meta, jobs_by_attempt=dup_jobs,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 2. Attempt 1 succeeded, attempt 2 same job failed -> B4 attempt-ledger invalidates attempt 1!
            run_attempt2 = dict(run_meta, run_attempt=2)
            jobs_attempt2 = {
                1: jobs_by_attempt[1],
                2: [dict(jobs_by_attempt[1][0], id=6001, conclusion='failure')],
            }
            with self.assertRaisesRegex(ra.AttestationError, 'job_not_successful'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=run_attempt2, jobs_by_attempt=jobs_attempt2,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 3. Untrusted runner label (e.g., self-hosted without macos-release or untrusted macos-pr)
            for bad_labels in (['self-hosted', 'linux'], ['self-hosted', 'macos-pr'], ['custom-evil']):
                with self.subTest(bad_labels=bad_labels):
                    bad_jobs = {1: [dict(jobs_by_attempt[1][0], labels=bad_labels), *jobs_by_attempt[1][1:]]}
                    with self.assertRaisesRegex(ra.AttestationError, 'untrusted_runner_label'):
                        ra.issue_attestation(
                            repository=REPO, run_metadata=run_meta, jobs_by_attempt=bad_jobs,
                            required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                            qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                            orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                            artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                        )

    def test_expired_and_revoked_attestation_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, tag_binding, final_plan = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            clock = MutableClock()
            statement = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                revocation_epoch=1, ttl_hours=2, clock=clock,
            )

            # Revoked epoch
            v_revoked = ra.verify_attestation(
                statement, remote_tag_binding=tag_binding, final_tagged_plan=final_plan,
                expected_repository=REPO, expected_trusted_orchestration_sha=trusted_sha,
                expected_orchestration_digest=orch_digest, min_revocation_epoch=2, clock=clock,
            )
            self.assertFalse(v_revoked['reuse_attested'])
            self.assertTrue(any('attestation_revoked' in r for r in v_revoked['reasons']))

            # Expired TTL
            clock.advance(3 * 3600)
            v_expired = ra.verify_attestation(
                statement, remote_tag_binding=tag_binding, final_tagged_plan=final_plan,
                expected_repository=REPO, expected_trusted_orchestration_sha=trusted_sha,
                expected_orchestration_digest=orch_digest, min_revocation_epoch=1, clock=clock,
            )
            self.assertFalse(v_expired['reuse_attested'])
            self.assertTrue(any('attestation_expired' in r for r in v_expired['reasons']))

    def test_verify_exact_harness_uses_supported_preflight_and_exact_env(self):
        # Contract test for Astra Major 9a190139: NEVER call nonexistent `--exact`.
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp)
            cli = fake_root / 'scripts/performance/cli.py'
            cli.parent.mkdir(parents=True)
            log_file = fake_root / 'invocation.json'
            cli.write_text(
                'import json, os, sys\n'
                'from pathlib import Path\n'
                f'Path({str(log_file)!r}).write_text(json.dumps({{"argv": sys.argv[1:], '
                '"exact_env": os.environ.get("AF_HARNESS_EXACT_RELEASE")}))\n'
                'assert "--exact" not in sys.argv, "nonexistent --exact option must never be invoked"\n'
                'assert sys.argv[1:] == ["harness-digest", "--preflight"]\n'
                'assert os.environ.get("AF_HARNESS_EXACT_RELEASE") == "true"\n'
                f'print({HARNESS_DIGEST!r})\n',
                encoding='utf-8',
            )
            digest = ra.verify_exact_harness(fake_root)
            self.assertEqual(digest, HARNESS_DIGEST)
            recorded = json.loads(log_file.read_text(encoding='utf-8'))
            self.assertEqual(recorded['argv'], ['harness-digest', '--preflight'])
            self.assertEqual(recorded['exact_env'], 'true')

            # Separate trusted --cli-root inspecting candidate --root runs with cwd=cli_root
            # and scrubs signing keys, GH_TOKEN, and OIDC request env vars!
            from unittest import mock
            candidate_root = Path(tmp) / 'candidate-wt'
            candidate_root.mkdir()
            cli.write_text(
                'import json, os, sys\n'
                'from pathlib import Path\n'
                f'Path({str(log_file)!r}).write_text(json.dumps({{"argv": sys.argv[1:], '
                '"cwd": os.getcwd(), '
                '"exact_env": os.environ.get("AF_HARNESS_EXACT_RELEASE"), '
                '"leaked": [k for k in ("MINISIGN_SECRET_KEY", "GH_TOKEN", "GITHUB_TOKEN", '
                '"ACTIONS_ID_TOKEN_REQUEST_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL") if k in os.environ]}))\n'
                'assert "--exact" not in sys.argv\n'
                'assert sys.argv[1:4] == ["harness-digest", "--preflight", "--root"]\n'
                'assert os.environ.get("AF_HARNESS_EXACT_RELEASE") == "true"\n'
                f'print({HARNESS_DIGEST!r})\n',
                encoding='utf-8',
            )
            with mock.patch.dict(os.environ, {
                'MINISIGN_SECRET_KEY': 'untrusted-secret-must-not-leak',
                'GH_TOKEN': 'ghs_secret_must_not_leak',
                'ACTIONS_ID_TOKEN_REQUEST_TOKEN': 'oidc_token_must_not_leak',
                'ACTIONS_ID_TOKEN_REQUEST_URL': 'https://oidc.example/token',
            }):
                digest2 = ra.verify_exact_harness(candidate_root, cli_root=fake_root)
            self.assertEqual(digest2, HARNESS_DIGEST)
            recorded2 = json.loads(log_file.read_text(encoding='utf-8'))
            self.assertEqual(recorded2['argv'], ['harness-digest', '--preflight', '--root', str(candidate_root.resolve())])
            self.assertEqual(Path(recorded2['cwd']).resolve(), fake_root.resolve())
            self.assertEqual(recorded2['leaked'], [])

    def test_derive_producer_job_inputs_retains_failed_jobs_and_maps_targets(self):
        jobs_by_attempt = {
            1: [
                {'id': 10, 'name': 'base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 101, 'name': 'class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 102, 'name': 'class uix (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 103, 'name': 'check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 11, 'name': 'base (macos-latest)', 'status': 'completed', 'conclusion': 'failure',
                 'labels': ['macos-latest']},
                {'id': 12, 'name': 'build-release-bin (aarch64-apple-darwin)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['self-hosted', 'macOS', 'ARM64', 'macos-release']},
                {'id': 13, 'name': 'build-release-bin (aarch64-unknown-linux-musl)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-24.04-8core']},
                {'id': 14, 'name': 'build-release-bin (x86_64-unknown-linux-musl)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-24.04-8core']},
            ],
        }
        req_jobs, job_map, matrix = ra.derive_producer_job_inputs(
            jobs_by_attempt, 1, TARGETS, ['functional', 'uix']
        )
        # Failed job AND missing required macOS validation jobs MUST all be in required_jobs.
        self.assertIn('base (macos-latest)', req_jobs)
        self.assertIn('class functional (macos-latest)', req_jobs)
        self.assertIn('class uix (macos-latest)', req_jobs)
        self.assertIn('check (macos-latest)', req_jobs)
        self.assertEqual(job_map['aarch64-apple-darwin'], 12)
        self.assertEqual(job_map['aarch64-unknown-linux-musl'], 13)
        self.assertEqual(job_map['x86_64-unknown-linux-musl'], 14)
        # Linux completed base + classes + check; macOS failed base -> macOS MUST NOT appear.
        self.assertEqual(matrix, {'Linux': ['functional', 'uix']})

    def test_derive_producer_job_inputs_rejects_false_green_nobuild_and_build_only_runs(self):
        build_jobs = [
            {'id': 201, 'name': 'build-release-bin (aarch64-apple-darwin)', 'status': 'completed', 'conclusion': 'success',
             'labels': ['self-hosted', 'macOS', 'ARM64', 'macos-release']},
            {'id': 202, 'name': 'build-release-bin (aarch64-unknown-linux-musl)', 'status': 'completed', 'conclusion': 'success',
             'labels': ['ubuntu-24.04-8core']},
            {'id': 203, 'name': 'build-release-bin (x86_64-unknown-linux-musl)', 'status': 'completed', 'conclusion': 'success',
             'labels': ['ubuntu-24.04-8core']},
        ]
        # 1. nobuild PR: only lint + check (ubuntu-latest) + build jobs -> must NEVER attest classes!
        nobuild_jobs = {
            1: [
                {'id': 1, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 2, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                *build_jobs,
            ]
        }
        with self.assertRaisesRegex(ra.AttestationError, 'no_verified_platform_classes'):
            ra.derive_producer_job_inputs(nobuild_jobs, 1, TARGETS, ['functional', 'e2e', 'uix'])

        # 2. merge_group with release: false (Linux validation passed + macOS build passed, NO macOS validation):
        # macOS MUST NOT be falsely marked verified, and required_jobs MUST require all macOS validation jobs.
        linux_only_jobs = {
            1: [
                {'id': 10, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 11, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 12, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 13, 'name': 'validation / class uix (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 14, 'name': 'validation / container-probes', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 15, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                *build_jobs,
            ]
        }
        req_jobs, _, matrix = ra.derive_producer_job_inputs(
            linux_only_jobs, 1, TARGETS, ['functional', 'e2e', 'uix']
        )
        self.assertEqual(matrix, {'Linux': ['e2e', 'functional', 'uix']})
        self.assertNotIn('macOS', matrix)
        for missing_macos in (
            'validation / base (macos-latest)',
            'validation / class functional (macos-latest)',
            'validation / class e2e (macos-latest)',
            'validation / class uix (macos-latest)',
            'validation / check (macos-latest)',
        ):
            self.assertIn(missing_macos, req_jobs)
        with self.assertRaisesRegex(ra.AttestationError, 'missing_required_job'):
            ra.verify_producing_jobs(linux_only_jobs, req_jobs, 1)

        # 3. Missing container-probes when e2e is selected -> e2e MUST NOT be verified!
        no_probes = {1: [j for j in linux_only_jobs[1] if j['name'] != 'validation / container-probes']}
        req_no_probes, _, matrix_no_probes = ra.derive_producer_job_inputs(
            no_probes, 1, TARGETS, ['functional', 'e2e', 'uix']
        )
        self.assertEqual(matrix_no_probes, {'Linux': ['functional', 'uix']})
        self.assertIn('validation / container-probes', req_no_probes)

        # 4. Missing telemetry smokes when perf is selected -> perf MUST NOT be verified!
        perf_without_smokes = {
            1: [
                *linux_only_jobs[1],
                {'id': 16, 'name': 'validation / class perf (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
            ]
        }
        req_perf, _, matrix_perf = ra.derive_producer_job_inputs(
            perf_without_smokes, 1, TARGETS, ['functional', 'e2e', 'uix', 'perf']
        )
        self.assertNotIn('perf', matrix_perf['Linux'])
        self.assertIn('validation / telemetry-build-smoke', req_perf)
        self.assertIn('validation / telemetry-runtime-smoke', req_perf)

        # 5. Full Linux + macOS validation with telemetry smokes -> both platforms verify all 4 classes!
        full_jobs = {
            1: [
                *perf_without_smokes[1],
                {'id': 17, 'name': 'validation / telemetry-build-smoke', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 18, 'name': 'validation / telemetry-runtime-smoke', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['ubuntu-latest']},
                {'id': 20, 'name': 'validation / base (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 21, 'name': 'validation / class functional (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 22, 'name': 'validation / class e2e (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 23, 'name': 'validation / class uix (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 24, 'name': 'validation / class perf (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 25, 'name': 'validation / check (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
            ]
        }
        req_full, _, matrix_full = ra.derive_producer_job_inputs(
            full_jobs, 1, TARGETS, ['functional', 'e2e', 'uix', 'perf']
        )
        self.assertEqual(
            matrix_full,
            {'Linux': ['e2e', 'functional', 'perf', 'uix'], 'macOS': ['e2e', 'functional', 'perf', 'uix']},
        )
        verified_full = ra.verify_producing_jobs(full_jobs, req_full, 1)
        self.assertEqual(len(verified_full), len(req_full))

        # 6. Fast-profile run where GitHub Actions reports unselected conditional telemetry smokes
        #    as conclusion='skipped' with empty labels -> MUST succeed; if perf IS selected or an
        #    unselected conditional job failed, verify_producing_jobs MUST still fail closed.
        fast_with_skipped_smokes = {
            1: [
                *linux_only_jobs[1],
                {'id': 20, 'name': 'validation / base (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 21, 'name': 'validation / class functional (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 22, 'name': 'validation / class e2e (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 23, 'name': 'validation / class uix (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 25, 'name': 'validation / check (macos-latest)', 'status': 'completed', 'conclusion': 'success',
                 'labels': ['macos-latest']},
                {'id': 26, 'name': 'validation / telemetry-build-smoke', 'status': 'completed', 'conclusion': 'skipped',
                 'labels': []},
                {'id': 27, 'name': 'validation / telemetry-runtime-smoke', 'status': 'completed', 'conclusion': 'skipped',
                 'labels': []},
            ]
        }
        req_fast, _, matrix_fast = ra.derive_producer_job_inputs(
            fast_with_skipped_smokes, 1, TARGETS, ['functional', 'e2e', 'uix']
        )
        self.assertNotIn('validation / telemetry-build-smoke', req_fast)
        self.assertNotIn('validation / telemetry-runtime-smoke', req_fast)
        self.assertEqual(
            matrix_fast,
            {'Linux': ['e2e', 'functional', 'uix'], 'macOS': ['e2e', 'functional', 'uix']},
        )
        verified_fast = ra.verify_producing_jobs(fast_with_skipped_smokes, req_fast, 1)
        self.assertEqual(len(verified_fast), len(req_fast))

        # Unselected conditional job with conclusion='failure' MUST still be retained and fail closed.
        fast_failed_unselected = {
            1: [
                *(j for j in fast_with_skipped_smokes[1] if j['id'] != 26),
                {'id': 26, 'name': 'validation / telemetry-build-smoke', 'status': 'completed', 'conclusion': 'failure',
                 'labels': ['ubuntu-latest']},
            ]
        }
        req_failed_unselected, _, _ = ra.derive_producer_job_inputs(
            fast_failed_unselected, 1, TARGETS, ['functional', 'e2e', 'uix']
        )
        self.assertIn('validation / telemetry-build-smoke', req_failed_unselected)
        with self.assertRaisesRegex(ra.AttestationError, 'job_not_successful'):
            ra.verify_producing_jobs(fast_failed_unselected, req_failed_unselected, 1)

    def test_resolve_candidate_prs_hydrates_labels_from_pulls_endpoint(self):
        # GitHub's GET /actions/runs/{id} returns pull_requests stubs WITHOUT `labels`.
        calls = []

        def pr_payload(num, *, labels, head_sha=SHA_A, head_ref='release/v0.16.0-rc.10',
                       base_ref='main', head_repo=REPO, base_repo=REPO):
            return {
                'number': num,
                'labels': [{'name': lbl} for lbl in labels],
                'head': {'sha': head_sha, 'ref': head_ref, 'repo': {'full_name': head_repo}},
                'base': {'ref': base_ref, 'repo': {'full_name': base_repo}},
            }

        def fake_api(endpoint):
            calls.append(endpoint)
            if endpoint == f'repos/{REPO}/pulls/1475':
                return pr_payload(1475, labels=['release:full'])
            if endpoint == f'repos/{REPO}/commits/{SHA_A}/pulls?per_page=100':
                return [{'number': 1475}]
            raise AssertionError(f'unexpected endpoint: {endpoint}')

        exec_plan_full = tc.resolve(['release:full'], 'release_pr', SHA_A, '0.16.0-rc.10')
        run_pr_stub = {
            'event': 'pull_request',
            'head_branch': 'release/v0.16.0-rc.10',
            'pull_requests': [{'number': 1475}],
        }
        info = ra.resolve_candidate_prs(
            run_pr_stub, REPO, SHA_A, api_get=fake_api, executed_plan=exec_plan_full
        )
        self.assertEqual(info['pr_numbers'], [1475])
        self.assertEqual(info['labels'], ['release:full'])
        self.assertEqual(calls, [f'repos/{REPO}/pulls/1475'])

        # Post-CI label mutation: CI executed fast plan ([]), then someone added `release:full` live -> REJECTED!
        exec_plan_fast = tc.resolve([], 'release_pr', SHA_A, '0.16.0-rc.10')
        with self.assertRaisesRegex(ra.AttestationError, 'post_ci_label_mutation'):
            ra.resolve_candidate_prs(
                run_pr_stub, REPO, SHA_A, api_get=fake_api, executed_plan=exec_plan_fast
            )

        # Catalog drift between CI executed_plan and trusted main catalog MUST fail closed on both PR and merge_group!
        stale_catalog = '0' * 64
        with self.assertRaisesRegex(ra.AttestationError, 'executed_plan_catalog_mismatch'):
            ra.resolve_candidate_prs(
                run_pr_stub, REPO, SHA_A, api_get=fake_api,
                executed_plan=exec_plan_full, expected_catalog_sha256=stale_catalog,
            )

        # Fork PR / wrong base / mismatched head_sha MUST fail closed!
        for err_pattern, bad_pr in (
            ('untrusted_pr_head_repo', pr_payload(1475, labels=[], head_repo='forker/afactory')),
            ('untrusted_pr_base_repo', pr_payload(1475, labels=[], base_repo='other/afactory')),
            ('untrusted_pr_base', pr_payload(1475, labels=[], base_ref='develop')),
            ('pr_head_sha_mismatch', pr_payload(1475, labels=[], head_sha=SHA_B)),
        ):
            with self.subTest(err_pattern=err_pattern):
                with self.assertRaisesRegex(ra.AttestationError, err_pattern):
                    ra.resolve_candidate_prs(
                        run_pr_stub, REPO, SHA_A,
                        api_get=lambda ep, obj=bad_pr: obj,
                        executed_plan=exec_plan_fast,
                    )

        # Ephemeral merge_group commit: /commits/{mg_sha}/pulls returns [] (real GitHub behavior),
        # so PR is resolved from head_branch (`gh-readonly-queue/main/pr-1475-...`) AND git lineage!
        def mg_api(endpoint):
            if endpoint == f'repos/{REPO}/commits/{SHA_B}/pulls?per_page=100':
                return []
            if endpoint == f'repos/{REPO}/pulls/1475':
                return pr_payload(1475, labels=[], head_sha=SHA_A)
            raise AssertionError(f'unexpected endpoint: {endpoint}')

        exec_plan_mg = tc.resolve([], 'merge_group', SHA_B, '0.16.0-rc.10')
        run_mg = {
            'event': 'merge_group',
            'head_branch': f'gh-readonly-queue/main/pr-1475-{SHA_C[:10]}',
            'pull_requests': [],
        }
        info_mg = ra.resolve_candidate_prs(
            run_mg, REPO, SHA_B, api_get=mg_api, executed_plan=exec_plan_mg
        )
        self.assertEqual(info_mg['pr_numbers'], [1475])
        self.assertEqual(info_mg['labels'], [])
        self.assertEqual(info_mg['merge_group_members'][0]['number'], 1475)

        # merge_group PR carrying `release:full` when merge_group CI executed fast plan ([]) -> REJECTED!
        def mg_full_api(endpoint):
            if endpoint == f'repos/{REPO}/commits/{SHA_B}/pulls?per_page=100':
                return []
            if endpoint == f'repos/{REPO}/pulls/1475':
                return pr_payload(1475, labels=['release:full'], head_sha=SHA_A)
            raise AssertionError(f'unexpected endpoint: {endpoint}')

        with self.assertRaisesRegex(ra.AttestationError, 'executed_plan_label_mismatch'):
            ra.resolve_candidate_prs(
                run_mg, REPO, SHA_B, api_get=mg_full_api, executed_plan=exec_plan_mg
            )

        # Executed plan SHA mismatch on merge_group and version mismatch on pull_request MUST fail closed!
        wrong_sha_mg_plan = tc.resolve([], 'merge_group', SHA_C, '0.16.0-rc.10')
        with self.assertRaisesRegex(ra.AttestationError, 'executed_plan_sha_mismatch'):
            ra.resolve_candidate_prs(
                run_mg, REPO, SHA_B, api_get=mg_api, executed_plan=wrong_sha_mg_plan
            )
        wrong_ver_pr_plan = tc.resolve(['release:full'], 'release_pr', SHA_A, '0.16.0-rc.11')
        with self.assertRaisesRegex(ra.AttestationError, 'executed_plan_version_mismatch'):
            ra.resolve_candidate_prs(
                run_pr_stub, REPO, SHA_A, api_get=fake_api, executed_plan=wrong_ver_pr_plan
            )
        # Non-main merge_group branch base and paginated PR list overflow MUST fail closed!
        bad_mg_base = {
            'event': 'merge_group',
            'head_branch': f'gh-readonly-queue/release-2/pr-1475-{SHA_C[:10]}',
            'pull_requests': [],
        }
        with self.assertRaisesRegex(ra.AttestationError, 'untrusted_merge_group_base'):
            ra.resolve_candidate_prs(
                bad_mg_base, REPO, SHA_B, api_get=mg_api, executed_plan=exec_plan_mg
            )
        with self.assertRaisesRegex(ra.AttestationError, 'pr_list_truncated'):
            ra.resolve_candidate_prs(
                {'event': 'pull_request', 'head_branch': 'release/v0.16.0-rc.10', 'pull_requests': []},
                REPO, SHA_A,
                api_get=lambda _ep: [{'number': i} for i in range(1, 101)],
                executed_plan=exec_plan_fast,
            )

        # Multi-PR merge_group commit lineage discovers ALL PRs in the batch!
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, trusted_sha, pr1_sha, _ = self._make_git_repo(tmp)
            git('checkout', '-q', '-b', 'pr2', trusted_sha)
            (repo / 'README.md').write_text('second pr\n', encoding='utf-8')
            git('add', '.')
            git('commit', '-qm', 'pr2')
            pr2_sha = git('rev-parse', 'HEAD')
            git('checkout', '-q', '--detach', trusted_sha)
            git('merge', '--no-ff', '-qm', 'merge pr1', pr1_sha)
            git('merge', '--no-ff', '-qm', 'merge pr2', pr2_sha)
            mg_sha = git('rev-parse', 'HEAD')

            def multi_mg_api(endpoint):
                if endpoint == f'repos/{REPO}/commits/{mg_sha}/pulls?per_page=100':
                    return []
                if endpoint == f'repos/{REPO}/commits/{pr1_sha}/pulls?per_page=100':
                    return [{'number': 1475}]
                if endpoint == f'repos/{REPO}/commits/{pr2_sha}/pulls?per_page=100':
                    return [{'number': 1476}]
                if endpoint.endswith('/pulls?per_page=100'):
                    return []
                if endpoint == f'repos/{REPO}/pulls/1475':
                    return pr_payload(1475, labels=[], head_sha=pr1_sha)
                if endpoint == f'repos/{REPO}/pulls/1476':
                    return pr_payload(1476, labels=[], head_sha=pr2_sha, head_ref='feat/other')
                raise AssertionError(f'unexpected endpoint: {endpoint}')

            run_multi_mg = {
                'event': 'merge_group',
                'head_branch': f'gh-readonly-queue/main/pr-1476-{trusted_sha[:10]}',
                'pull_requests': [],
            }
            multi_info = ra.resolve_candidate_prs(
                run_multi_mg, REPO, mg_sha, api_get=multi_mg_api,
                repo_root=repo, trusted_base_sha=trusted_sha,
            )
            self.assertEqual(multi_info['pr_numbers'], [1475, 1476])

    def test_extract_executed_validation_plan_verifies_outer_zip_digest(self):
        import zipfile
        with tempfile.TemporaryDirectory() as tmp:
            zip_dir = Path(tmp) / 'zips'
            zip_dir.mkdir()
            plan = tc.resolve(['release:fast'], 'release_pr', SHA_A, '0.16.0-rc.10')
            zip_path = zip_dir / '9501.zip'
            with zipfile.ZipFile(zip_path, 'w') as zf:
                zf.writestr('plan.json', json.dumps(plan))
            outer_digest = 'sha256:' + ra.sha256_file(zip_path)
            artifacts_meta = [{
                'id': 9501,
                'name': 'validation-plan-1',
                'expired': False,
                'digest': outer_digest,
                'workflow_run': {'id': 90001, 'head_sha': SHA_A},
            }]
            jobs = {1: [{'id': 10, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'}]}
            loaded = ra.extract_executed_validation_plan(
                artifacts_meta, jobs, 90001, SHA_A, current_attempt=1, artifact_zip_dir=zip_dir
            )
            self.assertEqual(loaded, plan)

            # Tampered outer zip digest MUST fail closed.
            zip_path.write_bytes(b'tampered zip')
            with self.assertRaisesRegex(ra.AttestationError, 'artifact_zip_digest_mismatch'):
                ra.extract_executed_validation_plan(
                    artifacts_meta, jobs, 90001, SHA_A, current_attempt=1, artifact_zip_dir=zip_dir
                )

    def test_reusable_workflow_auth_rejects_missing_sha_and_path_prefix_spoofing(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _, _ = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)

            # 1. Missing/empty reusable workflow sha MUST fail closed (never fail open).
            for missing_sha in (None, '', 'not-a-sha'):
                with self.subTest(missing_sha=missing_sha):
                    bad_run = dict(
                        run_meta,
                        referenced_workflows=[{
                            'path': f'{REPO}/.github/workflows/validate.yml@refs/heads/main',
                            'sha': missing_sha,
                        }],
                    )
                    with self.assertRaisesRegex(ra.AttestationError, 'missing_reusable_workflow_sha'):
                        ra.issue_attestation(
                            repository=REPO, run_metadata=bad_run, jobs_by_attempt=jobs_by_attempt,
                            required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                            qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                            orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                            artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                        )

            # 2. Path-prefix spoofing under same repo MUST fail closed!
            spoofed_run = dict(
                run_meta,
                referenced_workflows=[{
                    'path': f'{REPO}/spoof/.github/workflows/validate.yml@refs/heads/main',
                    'sha': trusted_sha,
                }],
            )
            with self.assertRaisesRegex(ra.AttestationError, 'foreign_or_spoofed_reusable_workflow'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=spoofed_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

            # 3. Foreign repository reusable workflow MUST fail closed!
            foreign_run = dict(
                run_meta,
                referenced_workflows=[{
                    'path': 'evil/repo/.github/workflows/validate.yml@refs/heads/main',
                    'sha': trusted_sha,
                }],
            )
            with self.assertRaisesRegex(ra.AttestationError, 'foreign_or_spoofed_reusable_workflow'):
                ra.issue_attestation(
                    repository=REPO, run_metadata=foreign_run, jobs_by_attempt=jobs_by_attempt,
                    required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                    qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                    orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                    artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
                )

    def test_download_verified_artifacts_fetches_by_id_verifies_sha256_and_flat_layout(self):
        if shutil.which('minisign') is None:
            self.skipTest('minisign not installed')
        import zipfile
        with tempfile.TemporaryDirectory() as tmp:
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _, _ = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            statement = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
            )
            sec_key = Path(tmp) / 'attest.key'
            pub_key = Path(tmp) / 'attest.pub'
            subprocess.run(['minisign', '-G', '-W', '-s', str(sec_key), '-p', str(pub_key)],
                           check=True, capture_output=True)
            att_path = Path(tmp) / 'attestation.json'
            att_path.write_bytes(ra.canonical_json_bytes(statement))
            sig_path = ra.sign_attestation_file(att_path, sec_key)

            by_id = {a['artifact_id']: a for a in statement['artifacts']}
            fetched_ids = []

            def good_fetcher(repo_name, artifact_id, zip_dest):
                self.assertEqual(repo_name, REPO)
                fetched_ids.append(artifact_id)
                name = by_id[artifact_id]['name']
                with zipfile.ZipFile(zip_dest, 'w') as zf:
                    zf.writestr(name, (tar_dir / name).read_bytes())

            dist_dir = Path(tmp) / 'dist'
            extracted = ra.download_verified_artifacts(
                attestation_path=att_path, signature_path=sig_path, public_key_path=pub_key,
                repository=REPO, tag='v0.16.0-rc.10', source_sha=candidate_sha,
                run_id=90001, output_dir=dist_dir, repo_root=ROOT, artifact_fetcher=good_fetcher,
            )
            self.assertEqual(sorted(fetched_ids), sorted(by_id.keys()))
            self.assertEqual(len(extracted), len(TARGETS))
            # Tarballs MUST sit flat directly under dist/ (matching Path('dist').glob('*.tar.gz')).
            self.assertEqual(
                sorted(p.name for p in dist_dir.glob('*.tar.gz')),
                sorted(a['name'] for a in statement['artifacts']),
            )
            self.assertEqual([p for p in dist_dir.iterdir() if p.is_dir()], [])

            # Negative 1: tampered tarball bytes rejected & removed!
            def tampered_fetcher(repo_name, artifact_id, zip_dest):
                name = by_id[artifact_id]['name']
                with zipfile.ZipFile(zip_dest, 'w') as zf:
                    zf.writestr(name, b'tampered tarball bytes')

            with self.assertRaisesRegex(ra.AttestationError, 'attested_tarball_digest_mismatch'):
                ra.download_verified_artifacts(
                    attestation_path=att_path, signature_path=sig_path, public_key_path=pub_key,
                    repository=REPO, tag='v0.16.0-rc.10', source_sha=candidate_sha,
                    run_id=90001, output_dir=dist_dir, repo_root=ROOT, artifact_fetcher=tampered_fetcher,
                )
            self.assertEqual(list(dist_dir.glob('*.tar.gz')), [])

            # Negative 2: nested subdirectory inside artifact zip rejected!
            def nested_fetcher(repo_name, artifact_id, zip_dest):
                name = by_id[artifact_id]['name']
                with zipfile.ZipFile(zip_dest, 'w') as zf:
                    zf.writestr(f'subdir/{name}', (tar_dir / name).read_bytes())

            with self.assertRaisesRegex(ra.AttestationError, 'unexpected_artifact_layout'):
                ra.download_verified_artifacts(
                    attestation_path=att_path, signature_path=sig_path, public_key_path=pub_key,
                    repository=REPO, tag='v0.16.0-rc.10', source_sha=candidate_sha,
                    run_id=90001, output_dir=dist_dir, repo_root=ROOT, artifact_fetcher=nested_fetcher,
                )

            # Negative 3: revoked epoch (min_revocation_epoch > statement.revocation_epoch) MUST fail closed!
            with self.assertRaisesRegex(ra.AttestationError, 'attestation_revoked'):
                ra.download_verified_artifacts(
                    attestation_path=att_path, signature_path=sig_path, public_key_path=pub_key,
                    repository=REPO, tag='v0.16.0-rc.10', source_sha=candidate_sha,
                    run_id=90001, output_dir=dist_dir, repo_root=ROOT, artifact_fetcher=good_fetcher,
                    min_revocation_epoch=2,
                )

            # Negative 4: expired attestation MUST fail closed in download_verified_artifacts!
            future_clock = MutableClock(ra.parse_iso(statement['expires_at']) + dt.timedelta(seconds=1))
            with self.assertRaisesRegex(ra.AttestationError, 'attestation_expired'):
                ra.download_verified_artifacts(
                    attestation_path=att_path, signature_path=sig_path, public_key_path=pub_key,
                    repository=REPO, tag='v0.16.0-rc.10', source_sha=candidate_sha,
                    run_id=90001, output_dir=dist_dir, repo_root=ROOT, artifact_fetcher=good_fetcher,
                    clock=future_clock,
                )

            # Negative 5: CLI download-verified-artifacts enforces --min-revocation-epoch!
            with self.assertRaisesRegex(ra.AttestationError, 'attestation_revoked'):
                ra.main([
                    'download-verified-artifacts',
                    '--attestation', str(att_path),
                    '--signature', str(sig_path),
                    '--public-key', str(pub_key),
                    '--repository', REPO,
                    '--tag', 'v0.16.0-rc.10',
                    '--source-sha', candidate_sha,
                    '--run-id', '90001',
                    '--min-revocation-epoch', '2',
                    '--output-dir', str(dist_dir),
                    '--repo-root', str(ROOT),
                ])

    def test_verify_candidate_devrec_digest_matches_head_and_rejects_drift(self):
        # Verify compute_git_devrec_digest on a real committed snapshot of this repo's DevRec policy
        # matches compute_devrec_digest, and rejects any DevRec policy drift in a candidate commit.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / 'devrec-repo'
            repo.mkdir()
            env = {
                **os.environ,
                'GIT_AUTHOR_NAME': 'Test', 'GIT_AUTHOR_EMAIL': 'test@example.invalid',
                'GIT_COMMITTER_NAME': 'Test', 'GIT_COMMITTER_EMAIL': 'test@example.invalid',
            }

            def git(*args):
                return subprocess.check_output(['git', *args], cwd=repo, env=env, text=True).strip()

            git('init', '-q', '-b', 'main')
            shutil.copytree(ROOT / '.config/devrec', repo / '.config/devrec')
            for rel in (
                '.github/workflows/ci.yml',
                '.github/workflows/validate.yml',
                'scripts/test-classes.py',
                'scripts/devrec_records.py',
            ):
                dst = repo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / rel, dst)
            git('add', '.')
            git('commit', '-qm', 'base devrec state')
            base_sha = git('rev-parse', 'HEAD')
            expected_digest = ra.compute_devrec_digest(repo)

            # Exact committed tree matches expected_digest.
            self.assertEqual(
                ra.verify_candidate_devrec_digest(repo, base_sha, expected_digest),
                expected_digest,
            )

            # Mutating a release-pr-input file (or DevRec record) in a later commit changes projected digest -> fails closed!
            (repo / 'scripts/test-classes.py').write_text(
                (repo / 'scripts/test-classes.py').read_text(encoding='utf-8') + '\n# drift\n',
                encoding='utf-8',
            )
            git('add', '.')
            git('commit', '-qm', 'drifted devrec input')
            drifted_sha = git('rev-parse', 'HEAD')
            with self.assertRaisesRegex(ra.AttestationError, 'candidate_devrec_digest_mismatch'):
                ra.verify_candidate_devrec_digest(repo, drifted_sha, expected_digest)

    def test_mint_github_app_token_uses_https_urllib_and_masks_output(self):
        import io
        from unittest import mock
        # Generate an ephemeral RSA private key for JWT signing without touching network.
        if shutil.which('openssl') is None:
            self.skipTest('openssl not installed')
        with tempfile.TemporaryDirectory() as tmp:
            key_path = Path(tmp) / 'app.pem'
            subprocess.run(['openssl', 'genrsa', '-out', str(key_path), '2048'],
                           check=True, capture_output=True)
            pem = key_path.read_text(encoding='utf-8')
            seen_requests = []

            class FakeResponse:
                def __init__(self, body):
                    self._body = json.dumps(body).encode('utf-8')

                def read(self):
                    return self._body

                def __enter__(self):
                    return self

                def __exit__(self, *exc):
                    return False

            def fake_urlopen(req, timeout=30):
                seen_requests.append((req.get_method(), req.full_url, dict(req.header_items())))
                if req.full_url.endswith(f'/repos/{REPO}/installation'):
                    return FakeResponse({'id': 4242})
                if req.full_url.endswith('/app/installations/4242/access_tokens'):
                    return FakeResponse({
                        'token': 'ghs_test_masked_token_9876543210',
                        'expires_at': '2026-12-26T22:00:00Z',
                        'permissions': rq.APP_TOKEN_PERMISSIONS,
                    })
                raise AssertionError(f'unexpected URL: {req.full_url}')

            # Ensure GH_TOKEN is absent to prove we never depend on `gh auth login`.
            env_without_gh = {k: v for k, v in os.environ.items() if k not in ('GH_TOKEN', 'GITHUB_TOKEN')}
            with mock.patch.dict(os.environ, env_without_gh, clear=True):
                with mock.patch.object(rq.urllib.request, 'urlopen', side_effect=fake_urlopen):
                    minted = rq.mint_github_app_token('12345', pem, REPO)

            self.assertEqual(minted['token'], 'ghs_test_masked_token_9876543210')
            self.assertEqual(len(seen_requests), 2)
            for _method, url, headers in seen_requests:
                self.assertTrue(url.startswith('https://api.github.com/'))
                self.assertTrue(headers['Authorization'].startswith('Bearer '))

            # Non-HTTPS API base must fail closed.
            with self.assertRaisesRegex(ValueError, 'must use https://'):
                rq.mint_github_app_token('12345', pem, REPO, api_base='http://insecure.example')

            # CLI mint-app-token MUST emit ::add-mask::<token> to stdout before writing GITHUB_OUTPUT.
            gh_out = Path(tmp) / 'github_output'
            stdout_buf = io.StringIO()
            with mock.patch.dict(os.environ, {'AF_RELEASE_APP_PRIVATE_KEY': pem}):
                with mock.patch.object(rq.urllib.request, 'urlopen', side_effect=fake_urlopen):
                    with mock.patch.object(sys, 'stdout', stdout_buf):
                        rc = rq.main([
                            '--repo', REPO, 'mint-app-token',
                            '--app-id', '12345', '--github-output', str(gh_out),
                        ])
            self.assertEqual(rc, 0)
            lines = stdout_buf.getvalue().splitlines()
            self.assertEqual(lines[0], '::add-mask::ghs_test_masked_token_9876543210')
            self.assertNotIn('ghs_test_masked_token_9876543210', '\n'.join(lines[1:]))
            self.assertIn('token=ghs_test_masked_token_9876543210\n', gh_out.read_text(encoding='utf-8'))

    def test_default_gh_api_surfaces_graphql_errors_on_nonzero_exit_for_cas_retry(self):
        from unittest import mock
        # Reproduce real `gh api graphql` behavior: exit code 1 with JSON `{"errors": [...]}` on stdout!
        fake = FakeGraphQLGitHub()
        fake.inject_conflict_once = True

        def fake_subprocess_run(cmd, input=None, capture_output=True, text=True, timeout=60):
            self.assertEqual(cmd[:3], ['gh', 'api', '--method'])
            method = cmd[3]
            endpoint = cmd[4]
            payload = json.loads(input) if input is not None else None
            resp = fake(method, endpoint, payload)
            has_errors = isinstance(resp, dict) and bool(resp.get('errors'))
            return subprocess.CompletedProcess(
                cmd,
                returncode=1 if has_errors else 0,
                stdout=json.dumps(resp),
                stderr='gh: beforeOid mismatch\n' if has_errors else '',
            )

        clock = MutableClock()
        backend = rq.GitHubGraphQLStateBackend(REPO)
        queue = rq.ReleaseQueue(backend, clock=clock)
        with mock.patch.object(rq.subprocess, 'run', side_effect=fake_subprocess_run):
            queue.enqueue_intent('intent-cas-real-gh', REPO, '0.16.0-rc.10')
            # First updateRefs exits 1 with GraphQL errors JSON -> MUST classify CASConflictError and retry!
            acquired = queue.acquire_lease('holder-real-gh', 'intent-cas-real-gh')
        self.assertEqual(acquired['lease']['fencing_epoch'], 1)
        update_calls = [
            p for _m, e, p in fake.calls
            if e == 'graphql' and 'UpdateReleaseStateRefCAS' in p['query']
        ]
        self.assertGreaterEqual(len(update_calls), 2, 'CASConflictError retry must execute under real gh exit=1')


    def test_sign_and_verify_supports_passphrase_encrypted_key_and_domain_key_separation(self):
        if shutil.which('minisign') is None:
            self.skipTest('minisign not installed')
        from unittest import mock
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp)
            att_path = p / 'attestation.json'
            att_path.write_text('{"schema": "af.release-validation-attestation/1"}\n', encoding='utf-8')

            # 1. Passphrase-encrypted key: missing passphrase fails closed without hanging;
            #    correct passphrase signs and verifies against both 2-line and 1-line pubkey files.
            enc_sec = p / 'enc.key'
            enc_pub = p / 'enc.pub'
            subprocess.run(
                ['minisign', '-G', '-s', str(enc_sec), '-p', str(enc_pub)],
                input='s3cr3t-pass\ns3cr3t-pass\n',
                check=True,
                capture_output=True,
                text=True,
            )
            with self.assertRaisesRegex(ra.AttestationError, 'minisign sign failed'):
                ra.sign_attestation_file(att_path, enc_sec)

            sig_path = ra.sign_attestation_file(att_path, enc_sec, passphrase='s3cr3t-pass')
            self.assertTrue(ra.verify_attestation_signature(att_path, enc_pub, sig_path))

            # 1-line base64 public key file (as written from GitHub Actions vars.AF_ATTESTATION_PUBLIC_KEY).
            b64_line = ra._extract_minisign_public_key_b64(enc_pub)
            one_line_pub = p / 'one-line.pub'
            one_line_pub.write_text(b64_line + '\n', encoding='utf-8')
            self.assertTrue(ra.verify_attestation_signature(att_path, one_line_pub, sig_path))

            # 2. Domain separation: signing with non-attestation trusted comment (e.g. SHA256SUMS release tag)
            #    MUST be rejected by verify_attestation_signature even under the same key!
            release_comment_sig = p / 'release-domain.minisig'
            subprocess.run(
                ['minisign', '-S', '-s', str(enc_sec), '-m', str(att_path),
                 '-x', str(release_comment_sig), '-t', 'af v0.16.0-rc.10'],
                input='s3cr3t-pass\n',
                check=True,
                capture_output=True,
                text=True,
            )
            with self.assertRaisesRegex(ra.AttestationError, 'attestation_trusted_comment_domain_mismatch'):
                ra.verify_attestation_signature(att_path, enc_pub, release_comment_sig)

            with self.assertRaisesRegex(ra.AttestationError, 'invalid_attestation_trusted_comment'):
                ra.sign_attestation_file(att_path, enc_sec, trusted_comment='af v0.16.0-rc.10', passphrase='s3cr3t-pass')

            # 3. Key separation: refusing attestation public key that matches production release.pub.
            with self.assertRaisesRegex(ra.AttestationError, 'forbidden_shared_release_key'):
                ra.verify_attestation_signature(
                    att_path, enc_pub, sig_path, forbidden_public_key_path=one_line_pub
                )

            # 4. CLI `sign --passphrase-env` passes passphrase via environment (never argv).
            repo, _git, trusted_sha, candidate_sha, candidate_tree = self._make_git_repo(tmp)
            run_meta, jobs_by_attempt, req_jobs, artifacts_meta, job_map, tar_dir, zip_dir, qid, _tb, _fp = (
                self._producer_inputs(tmp, trusted_sha=trusted_sha, candidate_sha=candidate_sha, candidate_tree=candidate_tree)
            )
            orch_digest, _ = ra.verify_candidate_orchestration_unchanged(repo, candidate_sha, trusted_sha)
            stmt = ra.issue_attestation(
                repository=REPO, run_metadata=run_meta, jobs_by_attempt=jobs_by_attempt,
                required_job_names=req_jobs, artifacts_metadata=artifacts_meta,
                qualification_identity=qid, trusted_orchestration_sha=trusted_sha,
                orchestration_tree_digest=orch_digest, tarball_dir=tar_dir,
                artifact_zip_dir=zip_dir, job_id_by_target=job_map, repo_root=repo,
            )
            stmt_path = p / 'stmt.json'
            stmt_path.write_bytes(ra.canonical_json_bytes(stmt))
            cli_sig = p / 'stmt.json.minisig'
            with mock.patch.dict(os.environ, {'TEST_ATTEST_PASS': 's3cr3t-pass'}):
                rc = ra.main([
                    'sign', '--attestation', str(stmt_path),
                    '--minisign-key', str(enc_sec),
                    '--passphrase-env', 'TEST_ATTEST_PASS',
                    '--signature-output', str(cli_sig),
                ])
            self.assertEqual(rc, 0)
            self.assertTrue(ra.verify_attestation_signature(stmt_path, enc_pub, cli_sig))

    def test_verify_candidate_harness_inventory_digest_reads_git_blob_and_rejects_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo, git, _trusted_sha, candidate_sha, _tree = self._make_git_repo(tmp)
            # Missing inventory.json fails closed.
            with self.assertRaisesRegex(ra.AttestationError, 'missing_candidate_harness_inventory'):
                ra.verify_candidate_harness_inventory_digest(repo, candidate_sha, HARNESS_DIGEST)

            inv = repo / 'fixtures/performance/kernel-measure/inventory.json'
            inv.parent.mkdir(parents=True, exist_ok=True)
            inv.write_text(
                json.dumps({'schema': 'af.perf-kernel-inventory/1', 'harness_digest': HARNESS_DIGEST}) + '\n',
                encoding='utf-8',
            )
            git('add', '.')
            git('commit', '-qm', 'add harness inventory')
            inv_sha = git('rev-parse', 'HEAD')

            self.assertEqual(
                ra.verify_candidate_harness_inventory_digest(repo, inv_sha, HARNESS_DIGEST),
                HARNESS_DIGEST,
            )
            with self.assertRaisesRegex(ra.AttestationError, 'candidate_harness_inventory_mismatch'):
                ra.verify_candidate_harness_inventory_digest(repo, inv_sha, 'sha256:' + '9' * 64)

    def test_fetch_paginated_github_collection_aggregates_past_100_and_enforces_total_count(self):
        from unittest import mock

        # 1. Default runner invokes `gh api --paginate --slurp` and aggregates multiple pages past 100.
        page1_jobs = [
            {'id': 1000 + i, 'name': f'helper-job-{i}', 'status': 'completed',
             'conclusion': 'success', 'labels': ['ubuntu-latest']}
            for i in range(100)
        ]
        page2_jobs = [
            {'id': 2001, 'name': 'late-failed-job', 'status': 'completed',
             'conclusion': 'failure', 'labels': ['ubuntu-latest']},
            {'id': 2002, 'name': 'helper-job-0', 'status': 'completed',
             'conclusion': 'success', 'labels': ['ubuntu-latest']},
        ]
        slurped_jobs = [
            {'total_count': 102, 'jobs': page1_jobs},
            {'total_count': 102, 'jobs': page2_jobs},
        ]
        seen_cmds = []

        def fake_check_output(cmd, text=True, timeout=120):
            seen_cmds.append(cmd)
            return json.dumps(slurped_jobs)

        with mock.patch.object(ra.subprocess, 'check_output', side_effect=fake_check_output):
            fetched = ra.fetch_run_attempt_jobs(REPO, 90001, 1)

        self.assertEqual(len(fetched), 102)
        self.assertEqual(
            seen_cmds[0],
            ['gh', 'api', '--paginate', '--slurp', f'repos/{REPO}/actions/runs/90001/attempts/1/jobs?per_page=100'],
        )
        # Forged duplicate job on page 2 is caught (never silently dropped past 100!).
        with self.assertRaisesRegex(ra.AttestationError, 'forged_duplicate_job_name'):
            ra.verify_producing_jobs({1: fetched}, ['helper-job-0', 'late-failed-job'], 1)
        # Failed job on page 2 (without duplicate) is caught (never silently dropped past 100!).
        with self.assertRaisesRegex(ra.AttestationError, 'job_not_successful'):
            ra.verify_producing_jobs({1: fetched[:-1]}, ['helper-job-0', 'late-failed-job'], 1)

        # 2. Artifacts past 100 entries across multiple pages are aggregated completely.
        page1_arts = [{'id': 3000 + i, 'name': f'extra-{i}'} for i in range(100)]
        page2_arts = [{'id': 4001, 'name': 'af-v0.16.0-rc.10-x86_64-unknown-linux-musl.tar.gz'}]
        arts = ra.fetch_run_artifacts(
            REPO,
            90001,
            api_paginate_slurp=lambda ep: [
                {'total_count': 101, 'artifacts': page1_arts},
                {'total_count': 101, 'artifacts': page2_arts},
            ],
        )
        self.assertEqual(len(arts), 101)
        self.assertEqual(arts[-1]['id'], 4001)

        # 3. Truncated response (len(items) != total_count) fails closed!
        with self.assertRaisesRegex(ra.AttestationError, 'api_pagination_count_mismatch'):
            ra.fetch_run_attempt_jobs(
                REPO, 90001, 1,
                api_paginate_slurp=lambda ep: [{'total_count': 102, 'jobs': page1_jobs}],
            )

        # 4. Mid-pagination total_count mutation fails closed!
        with self.assertRaisesRegex(ra.AttestationError, 'api_pagination_total_count_changed'):
            ra.fetch_run_artifacts(
                REPO, 90001,
                api_paginate_slurp=lambda ep: [
                    {'total_count': 101, 'artifacts': page1_arts},
                    {'total_count': 102, 'artifacts': page2_arts},
                ],
            )

        # 5. Page-shift duplicate item ID across pages fails closed!
        with self.assertRaisesRegex(ra.AttestationError, 'api_pagination_duplicate_item_id'):
            ra.fetch_run_artifacts(
                REPO, 90001,
                api_paginate_slurp=lambda ep: [
                    {'total_count': 2, 'artifacts': [{'id': 500, 'name': 'a'}]},
                    {'total_count': 2, 'artifacts': [{'id': 500, 'name': 'a'}]},
                ],
            )

        # 6. Envelope with mismatched total_count passed directly to verify_producing_jobs fails closed.
        with self.assertRaisesRegex(ra.AttestationError, 'api_pagination_count_mismatch'):
            ra.verify_producing_jobs(
                {1: {'total_count': 102, 'jobs': page1_jobs}},
                ['helper-job-0'],
                1,
            )

class TestWorkflowsAndAppTriggerContracts(unittest.TestCase):
    def test_reconcile_and_attest_workflows_enforce_b1_contracts(self):
        try:
            import yaml
        except ImportError:
            yaml = None

        reconcile_yml = (ROOT / '.github/workflows/reconcile-release.yml').read_text(encoding='utf-8')
        self.assertNotIn('workflow_dispatch:', reconcile_yml, 'reconcile-release must not expose secrets on workflow_dispatch')
        self.assertIn('environment: release-reconcile', reconcile_yml)
        self.assertIn('workflows: ["CI", "Release"]', reconcile_yml)
        self.assertIn("cron: '*/5 * * * *'", reconcile_yml)
        # Reconcile MUST NOT share release-executor-singleton with release.yml publish/pin jobs!
        self.assertIn('group: release-reconcile-singleton', reconcile_yml)
        self.assertNotIn('group: release-executor-singleton', reconcile_yml)
        self.assertIn('cancel-in-progress: false', reconcile_yml)
        self.assertIn('AF_RELEASE_APP_PRIVATE_KEY is missing in protected environment release-reconcile', reconcile_yml)
        self.assertIn('scripts/release-queue.py', reconcile_yml)
        self.assertIn('verify-chain', reconcile_yml)
        self.assertIn('reconcile', reconcile_yml)

        attest_yml = (ROOT / '.github/workflows/attest-release.yml').read_text(encoding='utf-8')
        # B1: Strictly workflow_run from main (never workflow_dispatch), least-privilege top-level permissions.
        self.assertNotIn('workflow_dispatch:', attest_yml)
        self.assertNotIn('secrets.MINISIGN_SECRET_KEY', attest_yml)
        self.assertIn('workflows: ["CI"]', attest_yml)
        self.assertIn('types: [completed]', attest_yml)
        self.assertIn('github.event.workflow_run.head_repository.full_name == github.repository', attest_yml)
        self.assertIn('ref: main', attest_yml)

        # B2: Strict 3-job VM isolation via pure stdlib section checks (always runs even without PyYAML).
        val_section = attest_yml.split('\n  validate-producer:\n', 1)[1].split('\n  verify-harness:\n', 1)[0]
        harness_section = attest_yml.split('\n  verify-harness:\n', 1)[1].split('\n  attest:\n', 1)[0]
        attest_section = attest_yml.split('\n  attest:\n', 1)[1]

        self.assertNotIn('secrets.', val_section)
        self.assertNotIn('git worktree add', val_section)
        self.assertNotIn('verify-harness', val_section)
        self.assertNotIn('id-token:', val_section)
        self.assertNotIn('attestations:', val_section)

        self.assertIn('needs: [validate-producer]', harness_section)
        self.assertNotIn('environment:', harness_section)
        self.assertNotIn('secrets.', harness_section)
        self.assertNotIn('id-token:', harness_section)
        self.assertNotIn('attestations:', harness_section)
        self.assertNotIn('actions:', harness_section)
        self.assertNotIn('pull-requests:', harness_section)
        self.assertIn('contents: read', harness_section)
        self.assertIn('unset ACTIONS_ID_TOKEN_REQUEST_TOKEN', harness_section)
        self.assertIn('git worktree add', harness_section)
        self.assertIn('scripts/release-attestation.py verify-harness --cli-root . --root', harness_section)

        self.assertIn('needs: [validate-producer, verify-harness]', attest_section)
        self.assertIn('environment: release-attestation', attest_section)
        self.assertNotIn('git worktree add', attest_section, 'signing job must never check out candidate worktree')
        self.assertNotIn('scripts/release-attestation.py verify-harness', attest_section)
        self.assertIn('att.verify_candidate_harness_inventory_digest', attest_section)

        # B3: Paginated GitHub API fetches with total_count verification (no raw unpaginated per_page=100 queries).
        self.assertIn('att.fetch_run_attempt_jobs', attest_section)
        self.assertIn('att.fetch_run_artifacts', attest_section)
        self.assertNotIn('/jobs?per_page=100', attest_yml)
        self.assertNotIn('/artifacts?per_page=100', attest_yml)

        if yaml is not None:
            reconcile_doc = yaml.safe_load(reconcile_yml)
            reconcile_on = reconcile_doc.get('on', reconcile_doc.get(True))
            self.assertNotIn('workflow_dispatch', reconcile_on)
            self.assertIn('workflow_run', reconcile_on)
            self.assertIn('schedule', reconcile_on)
            self.assertEqual(reconcile_doc['jobs']['reconcile'].get('environment'), 'release-reconcile')

            attest_doc = yaml.safe_load(attest_yml)
            attest_on = attest_doc.get('on', attest_doc.get(True))
            self.assertEqual(sorted(attest_on.keys()), ['workflow_run'])
            self.assertEqual(attest_doc['permissions'], {'contents': 'read'})
            jobs = attest_doc['jobs']
            self.assertEqual(list(jobs.keys()), ['validate-producer', 'verify-harness', 'attest'])
            self.assertEqual(jobs['validate-producer']['permissions'], {'contents': 'read', 'actions': 'read'})
            self.assertIsNone(jobs['validate-producer'].get('environment'))
            self.assertEqual(jobs['verify-harness']['needs'], ['validate-producer'])
            self.assertEqual(jobs['verify-harness']['permissions'], {'contents': 'read'})
            self.assertIsNone(jobs['verify-harness'].get('environment'))
            self.assertEqual(jobs['attest']['needs'], ['validate-producer', 'verify-harness'])
            self.assertEqual(jobs['attest'].get('environment'), 'release-attestation')
            self.assertEqual(jobs['attest']['permissions'], {
                'contents': 'read',
                'actions': 'read',
                'pull-requests': 'read',
                'attestations': 'write',
                'id-token': 'write',
            })

        # Producer/orchestration validation MUST precede git fetch, candidate worktree creation, and verify-harness!
        self.assertIn('scripts/release-attestation.py validate-producer', attest_yml)
        self.assertIn('--metadata-only', attest_yml)
        self.assertIn('git_fetch_origin()', attest_yml)
        self.assertLess(
            attest_yml.index('--metadata-only'),
            attest_yml.index('git_fetch_origin "$candidate_sha"'),
        )
        self.assertLess(
            attest_yml.index('scripts/release-attestation.py validate-producer'),
            attest_yml.index('git worktree add'),
        )
        self.assertLess(
            attest_yml.index('scripts/release-attestation.py validate-producer'),
            attest_yml.index('scripts/release-attestation.py verify-harness --cli-root . --root'),
        )
        # Candidate DevRec policy digest, synthetic merge tree equality, and executed plan catalog equality MUST be checked!
        self.assertIn('att.verify_candidate_devrec_digest', attest_yml)
        self.assertIn('att.verify_executed_tree_matches_candidate', attest_yml)
        self.assertIn('expected_catalog_sha256=', attest_yml)
        self.assertIn("executed_plan['catalog_sha256'] != plan['catalog_sha256']", attest_yml)
        # Dedicated AF_ATTESTATION_SIGNING_KEY MUST be isolated strictly in the final signing step (after issue),
        # fail closed if missing, support passphrase via --passphrase-env, and clean key_file in EXIT trap!
        sign_split = attest_yml.split('- name: Sign verified attestation statement', 1)
        self.assertEqual(len(sign_split), 2)
        pre_sign, sign_section = sign_split
        self.assertNotIn('secrets.AF_ATTESTATION_SIGNING_KEY', pre_sign)
        self.assertNotIn('secrets.AF_ATTESTATION_SIGNING_PASSPHRASE', pre_sign)
        self.assertIn('secrets.AF_ATTESTATION_SIGNING_KEY', sign_section)
        self.assertIn('secrets.AF_ATTESTATION_SIGNING_PASSPHRASE', sign_section)
        self.assertIn('--passphrase-env AF_ATTESTATION_SIGNING_PASSPHRASE', sign_section)
        self.assertIn('refusing unsigned attestation', sign_section)
        self.assertIn('exit 1', sign_section)
        self.assertIn('trap cleanup_key EXIT', sign_section)
        self.assertIn('rm -f "$key_file"', sign_section)
        self.assertIn('scripts/release-attestation.py sign', sign_section)
        self.assertIn('scripts/release-attestation.py issue', attest_yml)
        self.assertIn('--artifact-zip-dir', attest_yml)
        self.assertIn('att.verify_and_extract_artifact_zip', attest_yml)
        self.assertIn('att.extract_executed_validation_plan', attest_yml)
        self.assertIn('att.resolve_candidate_prs', attest_yml)
        self.assertNotIn("verified_matrix = {'Linux': plan['selected']}", attest_yml)
        self.assertIn('--job-id-by-target', attest_yml)
        self.assertIn('actions/attest-build-provenance', attest_yml)
        self.assertNotIn('--exact', attest_yml)

    def test_ci_and_release_workflows_have_event_specific_guards_and_no_blanket_actor_block(self):
        ci_yml = (ROOT / '.github/workflows/ci.yml').read_text(encoding='utf-8')
        self.assertIn('merge_group:', ci_yml)
        self.assertIn('types: [checks_requested]', ci_yml)
        # Never apply a blanket actor exclusion that would block App-created release/pin PR CI.
        self.assertNotIn("github.actor != 'af-release-bot[bot]'", ci_yml)

        validate_yml = (ROOT / '.github/workflows/validate.yml').read_text(encoding='utf-8')
        self.assertIn('elif [ "$EVENT_NAME" = merge_group ]; then', validate_yml)
        self.assertIn('--context merge_group --event "$GITHUB_EVENT_PATH"', validate_yml)

        release_yml = (ROOT / '.github/workflows/release.yml').read_text(encoding='utf-8')
        self.assertIn('duplicate_intent_trigger', release_yml)
        self.assertIn('intent_id:', release_yml)
        self.assertIn('reuse_attested', release_yml)
        self.assertIn('attested_run_id', release_yml)
        self.assertIn('group: release-executor-singleton', release_yml)
        self.assertIn('!cancelled()', release_yml)
        self.assertIn('AF_RELEASE_APP_ID', release_yml)
        self.assertIn('AF_RELEASE_APP_TOKEN', release_yml)
        resolve_section = release_yml.split('\n  resolve:\n', 1)[1].split('\n  check:\n', 1)[0]
        self.assertIn('AF_ATTESTATION_REVOCATION_EPOCH', resolve_section)
        self.assertIn('AF_ATTESTATION_PUBLIC_KEY', resolve_section)
        self.assertIn('resolve_attempt: ${{ github.run_attempt }}', resolve_section)
        self.assertIn('Install signature verifier for exact-SHA reuse', resolve_section)
        sign_section = release_yml.split('\n  sign-bundle:\n', 1)[1].split('\n  qualify-exact-payload:\n', 1)[0]
        self.assertIn('name: release-test-selection-${{ needs.resolve.outputs.resolve_attempt }}', sign_section)
        self.assertNotIn('name: release-test-selection-${{ github.run_attempt }}', sign_section)
        self.assertIn('download-verified-artifacts', sign_section)
        self.assertIn('AF_ATTESTATION_REVOCATION_EPOCH', sign_section)
        self.assertIn('AF_ATTESTATION_PUBLIC_KEY', sign_section)
        self.assertIn('--min-revocation-epoch', sign_section)
        self.assertNotIn('--public-key crates/af/keys/release.pub', sign_section)
        self.assertNotIn('gh run download "$ATTESTED_RUN_ID"', sign_section)
        self.assertLess(
            sign_section.index('Ensure signature verifier is available'),
            sign_section.index('download-verified-artifacts'),
            'minisign must be installed before verifying signed attestation for tarball reuse',
        )
        publish_section = release_yml.split('\n  publish:\n', 1)[1].split('\n  pin:\n', 1)[0]
        self.assertNotIn('name: release-test-selection-${{ github.run_attempt }}', publish_section)
        self.assertNotIn('--public-key crates/af/keys/release.pub', publish_section)
        self.assertNotIn('gh run download "$ATTESTED_RUN_ID"', publish_section)
        self.assertIn('acquire-lease', publish_section)
        self.assertIn('--state Signing', publish_section)
        self.assertIn('--state Publishing', publish_section)
        self.assertIn('--state Published', publish_section)
        self.assertIn('release-lease', publish_section)
        pin_section = release_yml.split('\n  pin:\n', 1)[1]
        self.assertIn('acquire-lease', pin_section)
        self.assertIn('--state Pinning', pin_section)
        self.assertIn('--state Completed', pin_section)
        self.assertIn('release-lease', pin_section)
        self.assertLess(
            pin_section.index('actions/checkout@'),
            pin_section.index('scripts/release-queue.py'),
            'pin job must checkout repository before invoking scripts/release-queue.py',
        )

        resolve_sh = (ROOT / 'scripts/resolve-release.sh').read_text(encoding='utf-8')
        self.assertLess(
            resolve_sh.index('dedup_release_intent push_main'),
            resolve_sh.index('if push_tag_ref; then'),
            'push_main must claim durable intent BEFORE pushing the tag',
        )
        self.assertIn('--state Qualifying', resolve_sh)
        self.assertIn('intent_id=$intent_id', resolve_sh)
        self.assertIn('AF_RELEASE_APP_TOKEN must not be GITHUB_TOKEN', resolve_sh)
        self.assertNotIn('crates/af/keys/release.pub', resolve_sh, 'resolve-release.sh must never default attestation verification to release.pub')

    def test_pin_release_sh_refuses_github_token_disguised_as_app_token(self):
        script = (ROOT / 'scripts/pin-release.sh').read_text(encoding='utf-8')
        self.assertIn('RELEASE_PIN_AUTH', script)
        self.assertIn('AF_RELEASE_APP_TOKEN', script)
        self.assertIn('must not be GITHUB_TOKEN', script)


if __name__ == '__main__':
    unittest.main()
