#!/usr/bin/env python3
"""Selection, inventory, release binding, aggregation and evidence contracts, offline."""
import copy
import hashlib
import importlib.util
import itertools
import json
import os
import re
import shutil
import stat
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location('testclasses', ROOT / 'scripts/test-classes.py')
tc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tc)
SHIPPED_QUARANTINE = tc.QUARANTINE
EMPTY_QUARANTINE = {'schema': 'af.test-quarantine/1', 'tests': {}}


def shipped_today(value):
    """The explicit today the shipped quarantine is checked on: its latest `since`, or the
    day before the first entry was written when it holds none. Never the clock."""
    days = []
    for entry in value.get('tests', {}).values() if isinstance(value, dict) else ():
        try:
            days.append(tc.dt.date.fromisoformat(entry['since']))
        except (KeyError, TypeError, ValueError):
            pass  # The guards refuse the malformed entry by name.
    return max(days, default=tc.dt.date(2026, 10, 29)).isoformat()


def devrec_env():
    offline = ({'CARGO_NET_OFFLINE': os.environ['CARGO_NET_OFFLINE']}
               if 'CARGO_NET_OFFLINE' in os.environ else {})
    return {'AF_DEVREC_TARGET_DIR': str(tc.devrec_records.target_base()),
            'CARGO': shutil.which(os.environ.get('CARGO', 'cargo')),
            'CARGO_HOME': os.environ.get('CARGO_HOME', str(Path.home() / '.cargo')),
            'RUSTUP_HOME': os.environ.get('RUSTUP_HOME', str(Path.home() / '.rustup')),
            **offline}


def copy_catalog_sources(root):
    shutil.copytree(ROOT / tc.devrec_records.STATE, root / tc.devrec_records.STATE)
    shutil.copytree(ROOT / 'scripts/vendor/devrec', root / 'scripts/vendor/devrec')
    shutil.copyfile(ROOT / 'scripts/devrec_records.py', root / 'scripts/devrec_records.py')
    shutil.copyfile(ROOT / 'rust-toolchain.toml', root / 'rust-toolchain.toml')


def copy_task_policy_sources(root, *, copy_schemas=True):
    for name in ('.af/code-policy.toml', '.af/report-policy.toml', '.af/task-catalog.toml',
                 'fixtures/issue-workflows/approved-code-policy.toml',
                 'fixtures/issue-workflows/approved-report-policy.toml',
                 'fixtures/issue-workflows/replacement-catalog.toml',
                 'schemas/code-task-policy-v1.json', 'schemas/task-catalog-v2.json',
                 'schemas/task-primitives-v1.json', 'schemas/task-provider-contracts-v1.json',
                 'schemas/task-planner-settings-v1.json'):
        if not copy_schemas and name.startswith('schemas/'):
            continue
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, path)
    for path in ('.af/task-packages', 'fixtures/issue-workflows/task-packages'):
        shutil.copytree(ROOT / path, root / path)


def copy_aflip_sources(root):
    shutil.copytree(ROOT / 'docs/aflip', root / 'docs/aflip')


def setUpModule():
    # Every test reads a test-local, empty quarantine file unless it is about quarantine, so
    # the suite passes whatever entries the shipped file holds. The `test-classes.py`
    # children these tests start from the repository read the shipped file on an explicit today.
    tmp = tempfile.TemporaryDirectory()
    unittest.addModuleCleanup(tmp.cleanup)
    local = Path(tmp.name) / 'test-quarantine.json'
    tc.write(local, EMPTY_QUARANTINE)
    today = shipped_today(tc.read(SHIPPED_QUARANTINE))
    for patch in (mock.patch.object(tc, 'QUARANTINE', local),
                  mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': today})):
        patch.start()
        unittest.addModuleCleanup(patch.stop)


class Selection(unittest.TestCase):
    def test_live_native_probe_refuses_zero_tests_and_has_current_catalog_authority(self):
        tc.audit_source()
        make = (ROOT / 'Makefile').read_text()
        target = make.split('review-kernel-container-probes:\n', 1)[1].split('\n\n', 1)[0]
        self.assertIn('python3 scripts/nextest-gate.py --repeat 1 --workspace --locked --profile ci '
                      '--run-ignored only --no-tests fail -E ', target)
        self.assertNotIn('cargo nextest run', target)
        self.assertEqual(target.splitlines()[:2], [
            '\tcargo test --locked -p af-sandbox --test container_probes -- --ignored',
            '\tcargo test --locked -p af-sandbox '
            'container::tests::a_timed_out_container_is_removed_before_execution_returns '
            '-- --ignored --exact'])
        self.assertIn('--no-tests fail', target)
        self.assertNotIn('task_campaign_review', target)
        name = 'task_review_execute_checks::a_container_check_executes_on_the_native_task_host'
        self.assertIn('test(=' + name + ')', target)
        self.assertEqual(tc.catalog()['ignored']['af-runtime::it ' + name], 'live-container')
        source = (ROOT / 'crates/af-runtime/tests/it/task_review_execute_checks.rs').read_text()
        self.assertIn('fn ' + name.split('::')[-1] + '()', source)


    def test_defaults_and_profiles(self):
        self.assertEqual(tc.resolve(context='pr')['selected'], tc.FAST)
        self.assertEqual(tc.resolve(context='release')['selected'], list(tc.CLASSES))
        self.assertEqual(tc.resolve()['selected'], list(tc.CLASSES))
        self.assertEqual(tc.resolve(context='gate')['selected'], tc.FAST)
        self.assertEqual(tc.resolve(context='release_pr')['selected'], tc.FAST)
        self.assertEqual(tc.event_context({'pull_request': {'base': {'ref': 'af-gate/task/base'}}}), 'gate')
        self.assertEqual(tc.event_context({'pull_request': {'base': {'ref': 'main'}}}), 'pr')
        self.assertEqual(tc.event_context({'pull_request': {'head': {'ref': 'release/v1.2.3'}}}), 'release_pr')
        self.assertEqual(tc.resolve(['release:fast'], 'release')['selected'], tc.FAST)
        self.assertEqual(tc.resolve(['test:functional', 'test:e2e'], 'pr')['selected'], ['functional', 'e2e'])
        self.assertEqual(tc.resolve(['test:perf'], 'pr')['selected'], ['perf'])
        self.assertEqual(tc.resolve(['no-perf'], 'pr')['selected'], tc.FAST)
        self.assertEqual(tc.resolve(['release:full'], 'pr')['selected'], list(tc.CLASSES))

    def test_exhaustive_allowlists_and_exclusions(self):
        for flags in itertools.product((0, 1, 2), repeat=4):
            labels = [f'test:{c}' if f == 1 else f'no-{c}' for c, f in zip(tc.CLASSES, flags) if f]
            positive = {c for c, f in zip(tc.CLASSES, flags) if f == 1}
            negative = {c for c, f in zip(tc.CLASSES, flags) if f == 2}
            for context in ('pr', 'gate', 'release_pr', 'release', 'local'):
                expected = (positive or set(tc.FAST if context in ('pr', 'gate', 'release_pr') else tc.CLASSES)) - negative
                with self.subTest(labels=labels, context=context):
                    if expected:
                        self.assertEqual(set(tc.resolve(labels, context)['selected']), expected)
                    else:
                        with self.assertRaises(ValueError):
                            tc.resolve(labels, context)

    def test_conflicts_unknown_and_full_refusals(self):
        for labels in [['test:foo'], ['no-foo'], ['release:foo'], ['release:fast', 'release:full'],
                       *[[f'test:{c}', f'no-{c}'] for c in tc.CLASSES],
                       *[['release:full', f'no-{c}'] for c in tc.CLASSES],
                       ['release:full', 'test:functional']]:
            for context in ('pr', 'gate', 'release_pr', 'release', 'local'):
                with self.subTest(labels=labels, context=context), self.assertRaises(ValueError):
                    tc.resolve(labels, context)

    def test_gate_pr_cli_defaults_labels_and_measurement_selection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            event, output, gh = root / 'event.json', root / 'plan.json', root / 'github-output'
            for labels, selected in [([], tc.FAST), (['no-perf'], tc.FAST),
                                     (['no-uix'], ['functional', 'e2e']),
                                     (['test:perf'], ['perf']),
                                     (['release:full'], list(tc.CLASSES))]:
                event.write_text(json.dumps({'pull_request': {
                    'labels': [{'name': label} for label in labels],
                    'head': {'ref': 'af-gate/task/head'}, 'base': {'ref': 'af-gate/task/base'}}}))
                subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                                '--context', 'pr', '--event', str(event), '--output', str(output)],
                               check=True, capture_output=True)
                plan = tc.read(output)
                self.assertEqual(plan['selected'], selected)
                self.assertEqual(plan['context'], 'gate')
                if 'perf' not in selected:
                    self.assertEqual(plan['classes']['perf']['state'], 'NOT RUN')
                gh.write_text('')
                subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'),
                                'measurement-scope', '--event', str(event),
                                '--event-name', 'pull_request', '--github-output', str(gh)],
                               check=True, capture_output=True)
                self.assertEqual(gh.read_text(), 'exempt=' + str('perf' not in selected).lower() + '\n')

    def test_event_data_is_not_shell(self):
        label = 'harmless; $(touch SHOULD_NOT_EXIST)\noutput=oops'
        self.assertEqual(tc.resolve([label], 'pr')['selected'], tc.FAST)
        with self.assertRaises(ValueError):
            tc.resolve(['test:perf\nselected=[]'])
        with tempfile.TemporaryDirectory() as tmp:
            event = Path(tmp) / 'event.json'
            output = Path(tmp) / 'plan.json'
            gh = Path(tmp) / 'github-output'
            event.write_text(json.dumps({'pull_request': {'labels': [{'name': label}]}}))
            subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                            '--context', 'pr', '--event', str(event), '--output', str(output),
                            '--github-output', str(gh)], check=True, capture_output=True)
            self.assertEqual(len(gh.read_text().splitlines()), 4)
            self.assertFalse((ROOT / 'SHOULD_NOT_EXIST').exists())


class Release(unittest.TestCase):
    sha = 'a' * 40

    def binding(self, labels=('release:fast',)):
        return {'schema': tc.BINDING, 'sha': self.sha, 'version': '1.2.3',
                'source_pr': {'repository': 'owner/repo', 'number': 335,
                              'merge_commit_sha': self.sha, 'base': 'main',
                              'head': 'release/v1.2.3', 'merged_at': '2026-10-25T11:36:48Z'},
                'plan': tc.resolve(labels, 'release_pr', self.sha, '1.2.3')}

    def test_captured_tag_rerun_is_immutable(self):
        binding = self.binding()
        self.assertEqual(tc.release_plan(json.dumps(binding), self.sha, '1.2.3')['selected'], tc.FAST)
        binding['source_pr'] = None
        with self.assertRaises(ValueError):
            tc.release_plan(json.dumps(binding), self.sha, '1.2.3')

    def test_direct_manual_tags_default_full(self):
        for annotation in ('', 'v1.2.3', 'manual release'):
            self.assertEqual(tc.release_plan(annotation, self.sha, '1.2.3')['selected'], list(tc.CLASSES))

    def test_binding_context_requires_matching_provenance(self):
        binding = self.binding([])
        binding['plan'] = tc.resolve([], 'release', self.sha, '1.2.3')
        with self.assertRaisesRegex(ValueError, 'release plan binding mismatch'):
            tc.release_plan(json.dumps(binding), self.sha, '1.2.3')
        binding['source_pr'] = None
        self.assertEqual(tc.release_plan(json.dumps(binding), self.sha, '1.2.3')['profile'], 'full')
        binding['plan'] = tc.resolve([], 'release_pr', self.sha, '1.2.3')
        with self.assertRaisesRegex(ValueError, 'release plan binding mismatch'):
            tc.release_plan(json.dumps(binding), self.sha, '1.2.3')

    def test_prior_contract_versions_fail_closed(self):
        binding = self.binding([])
        binding['schema'] = 'af.release-tests/2'
        with self.assertRaisesRegex(ValueError, 'invalid release selection annotation'):
            tc.release_plan(json.dumps(binding), self.sha, '1.2.3')
        plan = tc.resolve()
        plan['schema'] = 'af.test-plan/2'
        with self.assertRaisesRegex(ValueError, 'unsupported test plan'):
            tc.validate_plan(plan)

    def test_release_pr_context_and_bound_plan_are_admitted_by_cli(self):
        plan = self.binding([])['plan']
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'plan.json'
            command = [sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                       '--sha', self.sha, '--version', '1.2.3', '--output', str(output)]
            for args in (['--context', 'release_pr'], ['--bound', json.dumps(plan)]):
                subprocess.run([*command, *args], check=True, capture_output=True)
                self.assertEqual(tc.read(output), plan)

    def test_bound_plan_rejects_an_explicit_mismatched_version(self):
        plan = self.binding([])['plan']
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'plan.json'
            result = subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                                     '--bound', json.dumps(plan), '--sha', self.sha,
                                     '--version', '1.2.4', '--output', str(output)],
                                    capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('bound release plan does not name this version', result.stderr)
            self.assertFalse(output.exists())

    def test_tagged_e2e_rule_takes_precedence_over_release_pr_labels(self):
        for labels, version, expected in (
                (['no-e2e'], '1.2.3', tc.FAST),
                (['test:uix'], '1.2.3', ['e2e', 'uix']),
                (['release:full'], '1.2.3-rc.1', ['functional', 'uix', 'perf']),
                (['test:e2e', 'test:uix'], '1.2.3-rc.1', ['uix'])):
            with self.subTest(labels=labels, version=version):
                plan = tc.resolve(labels, 'tagged_release_pr', self.sha, version)
                self.assertEqual(tc.validate_plan(plan)['selected'], expected)
        with self.assertRaisesRegex(ValueError, 'empty test selection'):
            tc.resolve(['test:e2e'], 'tagged_release_pr', self.sha, '1.2.3-rc.1')

    def test_stale_annotation_and_tampered_plan_fail_closed(self):
        binding = self.binding()
        for sha, version in [('b' * 40, '1.2.3'), (self.sha, '1.2.4')]:
            with self.assertRaises(ValueError):
                tc.release_plan(json.dumps(binding), sha, version)
        for key, value in [('base', 'other'), ('head', 'release/v1.2.4'), ('merged_at', ''),
                           ('merge_commit_sha', 'b' * 40), ('number', True)]:
            bad = copy.deepcopy(binding)
            bad['source_pr'][key] = value
            with self.assertRaises(ValueError):
                tc.release_plan(json.dumps(bad), self.sha, '1.2.3')
        binding['plan']['selected'] = []
        with self.assertRaises(ValueError):
            tc.release_plan(json.dumps(binding), self.sha, '1.2.3')
        with self.assertRaises(ValueError):
            tc.release_plan(tc.BINDING, self.sha, '1.2.3')

    def test_release_labels_change_without_source_mutation(self):
        from unittest import mock
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp)
            manifest = fixture / 'Cargo.toml'
            manifest.write_text('[workspace.package]\nversion = "1.2.3"\n')
            before = manifest.read_bytes()
            event = {'pull_request': {'head': {'ref': 'release/v1.2.3'}}}
            with mock.patch.object(tc, 'ROOT', fixture):
                for labels in (['release:fast'], ['release:full'], ['test:functional', 'test:e2e']):
                    tc.check_release_pr(event)
                    self.assertTrue(tc.resolve(labels, 'release_pr')['selected'])
                event['pull_request']['head']['ref'] = 'release/v1.2.4'
                with self.assertRaises(ValueError):
                    tc.check_release_pr(event)
            self.assertEqual(before, manifest.read_bytes())
            self.assertEqual(list(fixture.iterdir()), [manifest])



class ReleaseProof(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location('release_proof', ROOT / 'scripts/release-validation-proof.py')
        self.proof = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.proof)
        self.sha = 'a' * 40

    def test_explicit_profiles_bind_exact_sha_version_and_catalog(self):
        for profile, selected in [('fast', tc.FAST), ('full', list(tc.CLASSES))]:
            plan = self.proof.proof_plan(self.sha, '1.2.3', 'workflow_dispatch', profile)
            self.assertEqual(plan, tc.resolve(['release:' + profile], 'release', self.sha, '1.2.3'))
            self.assertEqual(plan['selected'], selected)
            self.assertEqual(plan['classes']['perf']['state'], 'NOT RUN' if profile == 'fast' else 'SELECTED')
        for event, profile, sha, version in [('push', 'fast', self.sha, '1.2.3'),
                                              ('workflow_dispatch', '', self.sha, '1.2.3'),
                                              ('workflow_dispatch', 'fast', 'main', '1.2.3'),
                                              ('workflow_dispatch', 'full', self.sha, '')]:
            with self.assertRaises(ValueError):
                self.proof.proof_plan(sha, version, event, profile)

    def test_pr_opt_in_is_exact_and_ordinary_labels_cannot_reduce_proof(self):
        for labels in ([], ['test:functional'], ['release:fast', 'release:full']):
            with self.assertRaises(ValueError):
                self.proof.proof_plan(self.sha, '1.2.3', 'pull_request', event={
                    'pull_request': {'labels': [{'name': label} for label in labels]}})
        for profile in ('fast', 'full'):
            event = {'pull_request': {'labels': [{'name': 'release:' + profile},
                                                {'name': 'no-e2e'}, {'name': 'test:functional'}]}}
            self.assertEqual(self.proof.proof_plan(self.sha, '1.2.3', 'pull_request', event=event),
                             tc.resolve(['release:' + profile], 'release', self.sha, '1.2.3'))

    def test_entrypoint_retains_exact_plan_and_emits_it_only_after_simulation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'Cargo.toml').write_text('[workspace.package]\nversion = "1.2.3"\n')
            output = root / 'evidence'
            github_output = root / 'github-output'
            github_output.touch()
            summary = root / 'summary'
            environment = {'GITHUB_SHA': self.sha, 'GITHUB_EVENT_NAME': 'workflow_dispatch',
                           'GITHUB_OUTPUT': str(github_output), 'GITHUB_STEP_SUMMARY': str(summary)}
            arguments = ['proof', '--profile', 'fast', '--output', str(output)]
            # The resolver simulation has its own real Git integration suite. Here exercise
            # the actual CLI handoff and exact checkout binding, without rerunning it nested.
            with mock.patch.dict(os.environ, environment), mock.patch.object(self.proof, 'ROOT', root), \
                    mock.patch.object(sys, 'argv', arguments), \
                    mock.patch.object(self.proof.subprocess, 'check_output', return_value=self.sha + '\n'), \
                    mock.patch.object(self.proof.tc, 'audit_source'), \
                    mock.patch.object(self.proof, 'simulate', return_value={'tests_run': 22}) as simulate:
                self.proof.main()
                plan = tc.read(output / 'plan.json')
                self.assertEqual(plan, tc.resolve(['release:fast'], 'release', self.sha, '1.2.3'))
                line = github_output.read_text().strip()
                self.assertEqual(json.loads(line.split('=', 1)[1]), plan)
                self.assertEqual(tc.read(output / 'local-binding-results.json')['sha'], self.sha)
                self.assertIn('perf: NOT RUN', summary.read_text())
                self.assertIn('No release publication executed or timed', summary.read_text())
                simulate.assert_called_once_with(output)
                github_output.write_text('')
                simulate.side_effect = ValueError('fixture failed')
                with self.assertRaisesRegex(ValueError, 'fixture failed'):
                    self.proof.main()
                self.assertEqual(github_output.read_text(), '')
                simulate.reset_mock()
                with mock.patch.dict(os.environ, {'GITHUB_SHA': 'b' * 40}):
                    with self.assertRaisesRegex(ValueError, 'checkout differs'):
                        self.proof.main()
                simulate.assert_not_called()

    def test_workflow_keeps_read_only_opt_in_and_shared_release_gates(self):
        text = (ROOT / '.github/workflows/release-validation-proof.yml').read_text()
        trigger = text.split('\njobs:\n', 1)[0]
        self.assertIn("paths:\n      - '.github/workflows/release-validation-proof.yml'", trigger)
        self.assertIn('types: [opened, synchronize, reopened, labeled, unlabeled]', trigger)
        self.assertIn('options: [fast, full]', trigger)
        self.assertIn('permissions:\n  contents: read', trigger)
        for forbidden in ('pull_request_target', 'secrets:', 'secrets.', 'write',
                          'release.yml', 'release.sh', 'git push', 'signing'):
            # The comment describes the boundary; inspect executable YAML only.
            self.assertNotIn(forbidden, '\n'.join(line for line in text.splitlines()
                                                  if not line.startswith('#')))
        self.assertIn('persist-credentials: false', text)
        self.assertIn('PROOF_PROFILE: ${{ inputs.profile }}', text)
        self.assertIn('uses: ./.github/workflows/validate.yml', text)
        self.assertIn('release: true', text)
        self.assertIn('test_plan: ${{ needs.proof.outputs.test_plan }}', text)
        self.assertIn('needs: [proof, validate]', text)
        self.assertIn('always() &&', text)
        self.assertIn('test "$PROOF_RESULT" = success', text)
        self.assertIn('test "$VALIDATION_RESULT" = success', text)
        self.assertIn('if-no-files-found: error', text)
        self.assertIn('local-binding-results.json', text)
        # Every external action uses the same full SHA already reviewed in validation.
        import re
        validation = (ROOT / '.github/workflows/validate.yml').read_text()
        actions = re.findall(r'uses: ([^\s]+@[^\s]+)', text)
        self.assertTrue(actions)
        for action in actions:
            self.assertRegex(action, r'@[a-f0-9]{40}$')
            self.assertIn('uses: ' + action, validation)
        self.assertIn('os: ${{ fromJSON(inputs.release &&', validation)
        self.assertIn('["ubuntu-latest", "macos-latest"]', validation)
        for dependency in ('base', 'classes', 'container-probes', 'telemetry-build-smoke',
                           'telemetry-runtime-smoke'):
            self.assertIn(dependency, validation.split('  lint:', 1)[1].split('    steps:', 1)[0])


class LabelSetup(unittest.TestCase):
    def test_make_release_defaults_fast_and_preserves_full_override(self):
        for args, expected in [([], 'fast'), (['PROFILE=full'], 'full')]:
            result = subprocess.run(['make', '-n', 'release', 'VERSION=1.2.3', 'COMPAT=unchanged',
                                     *args], cwd=ROOT, check=True, capture_output=True, text=True)
            self.assertIn('--profile "' + expected + '"', result.stdout)

    def load_labels(self):
        spec = importlib.util.spec_from_file_location('labels', ROOT / 'scripts/test-labels.py')
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_definitions_match_resolver_and_documentation(self):
        definitions = self.load_labels().definitions()
        expected = {f'test:{c}' for c in tc.CLASSES} | {f'no-{c}' for c in tc.CLASSES}
        expected |= {'release:fast', 'release:full'}
        self.assertEqual({row[0] for row in definitions}, expected)
        self.assertEqual(len(definitions), 10)
        documentation = (ROOT / 'docs/test-classes.md').read_text()
        for name, color, description in definitions:
            self.assertIn(name, documentation)
            self.assertRegex(color, '^[0-9A-F]{6}$')
            self.assertTrue(description)

    def test_dry_run_and_idempotent_apply_commands_with_fake_gh(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log = root / 'gh.jsonl'
            gh = root / 'gh'
            gh.write_text('#!' + sys.executable + '\nimport sys,json\n'
                          + f'with open({str(log)!r}, "a") as f: f.write(json.dumps(sys.argv[1:])+"\\n")\n')
            gh.chmod(0o755)
            env = dict(os.environ, PATH=str(root) + os.pathsep + os.environ['PATH'])
            command = [sys.executable, str(ROOT / 'scripts/test-labels.py'), '--repo', 'fixture/repo']
            dry = subprocess.run(command, env=env, capture_output=True, text=True, check=True)
            self.assertEqual(len(dry.stdout.splitlines()), 10)
            self.assertFalse(log.exists())
            for _ in range(2):
                subprocess.run([*command, '--apply'], env=env, check=True)
            calls = [json.loads(line) for line in log.read_text().splitlines()]
            self.assertEqual(calls[:10], calls[10:])
            self.assertEqual(calls[:10], [row[1:] for row in self.load_labels().commands('fixture/repo')])
            self.assertTrue(all(row[:2] == ['label', 'create'] and '--force' in row for row in calls))

    def test_release_shell_delegates_to_the_shared_developer_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            shutil.copy2(ROOT / 'scripts/release.sh', scripts / 'release.sh')
            dev = root / 'dev'
            dev.write_text('#!' + sys.executable + '\nimport json,sys\nprint(json.dumps(sys.argv[1:]))\n')
            dev.chmod(0o755)
            result = subprocess.run(['bash', str(scripts / 'release.sh'), '--repo', 'fixture/repo',
                                     '--profile', 'full'], capture_output=True, text=True, check=True)
            self.assertEqual(json.loads(result.stdout),
                             ['release', 'rc', '--repo', 'fixture/repo', '--profile', 'full'])


    def test_release_linux_builds_pin_ubuntu24_for_static_qemu_execution(self):
        text = (ROOT / '.github/workflows/release.yml').read_text()
        build = text[text.index('  build:'):text.index('  publish:')]
        from release_policy import build_matrix
        self.assertIn('matrix: ${{ fromJSON(needs.resolve.outputs.build_matrix) }}', build)
        matrix = {(row['target'], row['os'], row['cross']) for row in build_matrix(ROOT)['include']}
        self.assertLessEqual({
            ('aarch64-apple-darwin', 'macos-latest', 'none'),
            ('x86_64-unknown-linux-musl', 'ubuntu-24.04', 'zig'),
            ('aarch64-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu')}, matrix)
        self.assertIn("if: matrix.cross == 'zig-qemu'", build)
        self.assertIn('sudo apt-get install -y --no-install-recommends qemu-user-static', build)
        self.assertIn('scripts/release_policy.py --write-package-runner "$run" "$target" "$RUNNER_LABEL" "$CROSS"', build)
        self.assertIn('scripts/release-smoke.sh "$run" "$RUNNER_TEMP/smoke"', build)
        self.assertIn('ref: ${{ github.sha }}', build)
        self.assertIn('"release_key": "embedded"', build)

    def test_release_resolver_has_only_the_required_api_read_permission_and_runner_token(self):
        text = (ROOT / '.github/workflows/release.yml').read_text()
        resolver = text[text.index('  resolve:'):text.index('  # This also provides')]
        self.assertIn('      contents: write # to create the tag', resolver)
        self.assertIn('      pull-requests: read', resolver)
        self.assertIn('          GH_TOKEN: ${{ github.token }}', resolver)
        self.assertIn('          GH_REPO: ${{ github.repository }}', resolver)
        self.assertNotIn('pull-requests: write', text)
        self.assertNotIn('freeze-release-policy', (ROOT / 'scripts/release.sh').read_text())
        self.assertNotIn('release-test-policy:', (ROOT / 'Makefile').read_text())

    def test_shared_resolver_accepts_release_prs_and_requires_plans_for_publication(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        step = workflow.split('      - name: Resolve exact class selection\n', 1)[1]
        step = step.split('\n      - name:', 1)[0]
        recipe = '\n'.join(line[10:] for line in step.split('        run: |\n', 1)[1].splitlines())
        version = tc.re.search(r'^version = "([^"]+)"$', (ROOT / 'Cargo.toml').read_text(), tc.re.M).group(1)
        for event_name, bound_plan, error in (
            ('pull_request', '', None),
            ('push', '', 'Release validation requires a bound plan'),
            ('pull_request', '{}', 'unsupported test plan'),
        ):
            with self.subTest(event_name=event_name, bound_plan=bound_plan), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                (root / 'scripts').symlink_to(ROOT / 'scripts', target_is_directory=True)
                event = root / 'event.json'
                event.write_text(json.dumps({'pull_request': {'labels': [{'name': 'release:fast'}],
                                 'head': {'ref': 'release/v' + version}, 'base': {'ref': 'main'}}}))
                output = root / 'github-output'
                output.touch()
                result = subprocess.run(['bash', '-c', recipe], cwd=root, capture_output=True, text=True,
                                        env={**os.environ, 'EVENT_NAME': event_name, 'RELEASE': 'true',
                                             'BOUND_PLAN': bound_plan, 'GITHUB_EVENT_PATH': str(event),
                                             'GITHUB_OUTPUT': str(output)})
                plan = root / 'target/test-classes/plan.json'
                if error:
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(error, result.stderr)
                    self.assertFalse(plan.exists())
                    self.assertEqual(output.read_text(), '')
                else:
                    self.assertEqual(result.returncode, 0, result.stderr)
                    retained = tc.read(plan)
                    self.assertEqual(retained['context'], 'release_pr')
                    self.assertEqual(retained['version'], version)
                    outputs = dict(line.split('=', 1) for line in output.read_text().splitlines())
                    self.assertEqual(json.loads(outputs['plan']), retained)
                    self.assertEqual(json.loads(outputs['selected']), ['functional', 'e2e', 'uix'])
                    self.assertEqual(outputs['e2e'], 'true')
                    self.assertEqual(outputs['perf'], 'false')

    def test_label_only_release_pr_events_select_ci_without_a_metadata_commit(self):
        version = tc.re.search(r'^version = "([^"]+)"$', (ROOT / 'Cargo.toml').read_text(), tc.re.M).group(1)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            event = root / 'event.json'
            output = root / 'plan.json'
            gh = root / 'github-output'
            for labels, selected in [([], tc.FAST), (['release:fast'], tc.FAST),
                                     (['release:full'], list(tc.CLASSES)), (['test:perf'], ['perf'])]:
                event.write_text(json.dumps({'pull_request': {'labels': [{'name': label} for label in labels],
                                 'head': {'ref': 'release/v' + version}, 'base': {'ref': 'main'}}}))
                subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                                '--context', 'pr', '--event', str(event), '--output', str(output)],
                               check=True, capture_output=True)
                self.assertEqual(tc.read(output)['selected'], selected)
                self.assertEqual(tc.read(output)['context'], 'release_pr')
                self.assertEqual(tc.read(output)['version'], version)
                gh.write_text('')
                subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'),
                                'measurement-scope', '--event', str(event),
                                '--event-name', 'pull_request', '--github-output', str(gh)],
                               check=True, capture_output=True)
                self.assertEqual(gh.read_text(), 'exempt=' + str('perf' not in selected).lower() + '\n')
            self.assertFalse((ROOT / '.config/release-tests.json').exists())


class SealedEvidence(unittest.TestCase):
    def test_gate_test_fold_keeps_bounds_counts_outcomes_and_refuses_malformed_runs(self):
        spec = importlib.util.spec_from_file_location('cistep', ROOT / 'scripts/ci-step.py')
        producer = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(producer)
        spec = importlib.util.spec_from_file_location('nextestgate', ROOT / 'scripts/nextest-gate.py')
        nextest = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(nextest)

        def run(failed=(), flaky=(), rerun='not_needed', count=None, threads=4):
            return {'schema': 'af.check-report/1', 'record': 'tests',
                    'test_threads': threads, 'failed_count': len(failed) if count is None else count,
                    'failed': list(failed), 'flaky': [{'name': n, 'parallel': 'failed',
                    'isolated': 'passed'} for n in flaky], 'rerun': rerun}

        with tempfile.TemporaryDirectory() as tmp:
            source, target = Path(tmp) / 'runs.jsonl', Path(tmp) / 'report.jsonl'
            # Standalone make test keeps its direct report; only verify.sh redirects runs.
            with mock.patch.dict(os.environ, {'AF_CHECK_REPORT': str(target),
                                              'AF_GATE_TEST_REPORT': ''}):
                nextest.report_tests(4, [], [], 'not_needed')
                self.assertEqual(json.loads(target.read_text()), run())
                target.unlink()
            with mock.patch.dict(os.environ, {'AF_CHECK_REPORT': str(target)}):
                producer.finish_tests(source)  # No nextest run, no invented test evidence.
                self.assertFalse(target.exists())
                for runs, expected in [
                    ([], None),
                    ([run()], run()),
                    ([run(), run(threads=8), run()], run()),
                    ([run(['x', 'x'], ['f'], 'isolated'),
                      run(['x', 'y'], ['f', 'g'], 'over_bound')],
                     run(['x', 'y'], ['f', 'g'], 'over_bound')),
                    ([run(['x', 'x'], rerun='over_bound', count=150),
                      run(['x', 'y'], rerun='isolated')],
                     run(['x', 'y'], rerun='over_bound', count=151)),
                    ([run(rerun='not_run'), run()], run(rerun='not_run')),
                    ([run([str(n) for n in range(70)], rerun='isolated'),
                      run([str(n) for n in range(50, 120)], rerun='isolated')],
                     run([str(n) for n in range(100)], rerun='isolated', count=120)),
                    ([run(flaky=[str(n) for n in range(25)], rerun='isolated'),
                      run(flaky=['other'], rerun='isolated')],
                     run(flaky=[str(n) for n in range(25)], rerun='isolated')),
                ]:
                    with self.subTest(runs=runs):
                        target.unlink(missing_ok=True)
                        source.write_text(''.join(json.dumps(r) + '\n' for r in runs))
                        producer.finish_tests(source)
                        self.assertEqual([json.loads(line) for line in target.read_text().splitlines()]
                                         if target.exists() else [],
                                         [expected] if expected is not None else [])
                invalid = [dict(run(), schema='wrong'), dict(run(), extra=True),
                           run(threads=0), run(threads=True), run(threads=65537),
                           run(count=1), run(['x'], rerun='not_needed'),
                           run(['bad\nname'], rerun='isolated'),
                           run(flaky=['f']), run(rerun='isolated'),
                           run(rerun='over_bound'), run(rerun=[]),
                           run(['x'], rerun='over_bound', count=2 ** 32)]
                malformed = [json.dumps(value) + '\n' for value in invalid]
                malformed += ['{', '{}\n', json.dumps(run()).replace(
                              '"test_threads": 4', '"test_threads": 0, "test_threads": 4'),
                              '\n' * 257, ' ' * (256 * 1024 + 1),
                              json.dumps(run(['x'], rerun='over_bound', count=2 ** 32 - 1))
                              + '\n' + json.dumps(run(['y'], rerun='isolated')) + '\n']
                for contents in malformed:
                    with self.subTest(contents=contents[:120]):
                        target.write_text('keep earlier step records\n')
                        source.write_text(contents)
                        with self.assertRaises(ValueError):
                            producer.finish_tests(source)
                        self.assertEqual(target.read_text(), 'keep earlier step records\n')

    def test_verify_folds_class_tests_into_one_record_and_keeps_streaming_steps(self):
        # Actual gate wrapper and report producers, with inexpensive class payloads. The
        # build step must already be visible before tests start; failed gates publish too.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py', 'ci-step.py',
                         'nextest-gate.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            plan = root / 'plan.json'
            tc.write(plan, tc.resolve(['release:fast'], context='gate'))
            (root / 'Makefile').write_text(
                'test-build:\n\tpython3 scripts/ci-step.py --stage build test-build python3 -c pass\n'
                'check-classes: test-build\n\tpython3 payload.py\n'
                'check: test-build check-classes\n')
            (root / 'payload.py').write_text(r'''
import importlib.util, json, os, pathlib, sys
def module(name):
    spec = importlib.util.spec_from_file_location(name, 'scripts/' + name + '.py')
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value
step, gate = module('ci-step'), module('nextest-gate')
report = pathlib.Path(os.environ['AF_CHECK_REPORT'])
records = [json.loads(line) for line in report.read_text().splitlines()]
assert [(r['record'], r['stage']) for r in records] == [('step', 'build')], records
mode = os.environ['MODE']
if mode == 'preflight':
    step.report_step('stop', 'preflight', None, ['python3', 'payload.py'], 19)
    sys.exit(19)
for kind in ('functional', 'e2e', 'uix'):
    failed = [('af::it', 'broken')] if mode == 'failed' and kind == 'e2e' else []
    flaky = [('af::it', 'crowded')] if kind == 'functional' else []
    gate.report_tests(4, failed, flaky, 'isolated' if failed or flaky else 'not_needed')
    step.report_step('rust-' + kind, 'tests', None, ['python3', 'payload.py'],
                     100 if failed else 0)
    if failed:
        sys.exit(100)
if mode == 'malformed':
    with open(os.environ['AF_GATE_TEST_REPORT'], 'a') as stream:
        stream.write('{}\n')
''')
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'CARGO_', 'GH_', 'GITHUB_', 'MAKE'))}
            report = root / 'check.jsonl'
            env.update(AF_CHECK_REPORT=str(report), AF_GATE_TARGET_DIR=str(root / 'output'))
            for mode in ('passed', 'failed', 'preflight', 'malformed'):
                with self.subTest(mode=mode):
                    report.unlink(missing_ok=True)
                    result = subprocess.run(['bash', 'scripts/verify.sh', '--test-plan', str(plan)],
                                            cwd=root, env=dict(env, MODE=mode),
                                            capture_output=True, text=True, timeout=20)
                    self.assertEqual(result.returncode,
                                     {'passed': 0, 'failed': 2, 'preflight': 2, 'malformed': 1}[mode],
                                     result.stdout + result.stderr)
                    records = [json.loads(line) for line in report.read_text().splitlines()]
                    tests = [r for r in records if r['record'] == 'tests']
                    steps = [r for r in records if r['record'] == 'step']
                    self.assertEqual(steps[0]['stage'], 'build')
                    if mode in ('preflight', 'malformed'):
                        self.assertEqual(tests, [])
                        if mode == 'preflight':
                            self.assertEqual(steps[-1]['exit_code'], 19)
                        else:
                            self.assertIn('cannot finish test report', result.stderr)
                        continue
                    self.assertEqual(len(tests), 1, records)
                    self.assertEqual([r['label'] for r in steps], ['test-build',
                                     'rust-functional', 'rust-e2e'] +
                                     (['rust-uix'] if mode == 'passed' else []))
                    self.assertEqual(tests[0], {
                        'schema': 'af.check-report/1', 'record': 'tests', 'test_threads': 4,
                        'failed_count': int(mode == 'failed'),
                        'failed': ['af::it broken'] if mode == 'failed' else [],
                        'flaky': [{'name': 'af::it crowded', 'parallel': 'failed',
                                   'isolated': 'passed'}], 'rerun': 'isolated'})

    def test_verify_wrapper_keeps_ownership_and_forwards_explicit_selection(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py', 'ci-step.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            shutil.copy2(ROOT / 'scripts/test-classes.py', scripts / 'test-classes.py')
            for source in (ROOT / 'scripts').glob('test-*.py'):
                if source.name != 'test-classes.py':
                    shutil.copy2(source, scripts / source.name)
            (root / '.config').mkdir()
            copy_catalog_sources(root)
            # Copy bytes, not sealed 0444 permissions: the reconfiguration cases below rewrite this file.
            shutil.copyfile(ROOT / '.config/task-gate.json', root / '.config/task-gate.json')
            tc.write(root / '.config/test-quarantine.json', EMPTY_QUARANTINE)
            (root / 'schemas').mkdir()
            for name in tc.schema_documents():
                shutil.copy2(ROOT / 'schemas' / name, root / 'schemas' / name)
            for source in (ROOT / 'crates').glob('*/tests/it/main.rs'):
                destination = root / source.relative_to(ROOT)
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(source, destination)
            (root / 'Makefile').write_text((ROOT / 'Makefile').read_text())
            workflow = root / '.github/workflows/validate.yml'
            workflow.parent.mkdir(parents=True)
            shutil.copy2(ROOT / '.github/workflows/validate.yml', workflow)
            tools = root / 'bin'
            tools.mkdir()
            make = tools / 'make'
            make.write_text(f'#!{sys.executable}\nimport json, os, pathlib, sys\n'
                            'sf = os.environ.get("AF_TASK_GATE_SKIP_STEPS_FILE", "")\n'
                            'pathlib.Path(os.environ["CALLS"]).write_text(json.dumps({\n'
                            '"args": sys.argv[1:], "run": os.environ["AF_GATE_NEXTEST_RUN"],\n'
                            '"target": os.environ["AF_GATE_NEXTEST_TARGET"],\n'
                            '"skip_file": sf,\n'
                            '"skip_release_steps": pathlib.Path(sf).read_text().strip() if sf else "",\n'
                            '"metrics": os.environ["AF_CI_METRICS"]}))\n'
                            'sys.exit(int(os.environ["STATUS"]))\n')
            make.chmod(0o755)
            plan = root / 'selected plan.json'
            tc.write(plan, tc.resolve(['test:uix']))
            calls = root / 'calls.json'
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'CARGO_', 'GH_', 'GITHUB_'))}
            target = root / 'owned output'
            env.update(PATH=str(tools) + os.pathsep + env['PATH'],
                       AF_GATE_TARGET_DIR=str(target), CALLS=str(calls), STATUS='0',
                       **devrec_env())
            for args, expected in [([], ['check']),
                                   (['--profile', 'full'], ['check']),
                                   (['--test-plan', str(plan)], ['check-classes', f'TEST_PLAN={plan}'])]:
                for status in (0, 23):
                    env['STATUS'] = str(status)
                    result = subprocess.run(['bash', str(scripts / 'verify.sh'), *args], cwd=root,
                                            env=env, capture_output=True, text=True, timeout=10)
                    self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                    observed = tc.read(calls)
                    self.assertEqual(observed['args'], expected)
                    self.assertEqual(observed['target'], str(target))
                    self.assertEqual(Path(observed['run']).parent, target / 'nextest-reports')
                    self.assertEqual(observed['metrics'], observed['run'] + '/ci-metrics.jsonl')
            env['STATUS'] = '0'
            result = subprocess.run(['bash', str(scripts / 'verify.sh'), '--profile', 'fast'],
                                    cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            observed = tc.read(calls)
            fast_plan = Path(observed['run']) / 'test-plan.json'
            self.assertEqual(observed['args'], ['test-build', 'check-classes',
                                                f'TEST_PLAN={fast_plan}'])
            self.assertEqual(observed['skip_file'], '')
            self.assertEqual(observed['skip_release_steps'], '')
            self.assertEqual(observed['metrics'], observed['run'] + '/ci-metrics.jsonl')
            self.assertEqual({key: tc.read(fast_plan)[key]
                              for key in ('profile', 'context', 'selected')},
                             {'profile': 'fast', 'context': 'gate',
                              'selected': ['functional', 'e2e', 'uix']})
            expected_task_plan, expected_skip = tc.task_gate(
                path=root / '.config/task-gate.json',
                makefile=(root / 'Makefile').read_text())
            result = subprocess.run(['bash', str(scripts / 'verify.sh'), '--profile', 'task'],
                                    cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            observed = tc.read(calls)
            task_plan = Path(observed['run']) / 'test-plan.json'
            self.assertEqual(observed['args'], ['task-local-check', f'TEST_PLAN={task_plan}'])
            self.assertEqual(observed['skip_file'], observed['run'] + '/skip-release-steps.txt')
            self.assertEqual(observed['skip_release_steps'], ' '.join(expected_skip))
            self.assertEqual({key: tc.read(task_plan)[key]
                              for key in ('profile', 'context', 'selected')},
                             {'profile': expected_task_plan['profile'], 'context': 'gate',
                              'selected': expected_task_plan['selected']})
            for gate_doc, want_profile, want_selected, want_skip in (
                ({'schema': 'af.task-gate/1',
                  'labels': ['release:fast', 'no-e2e'],
                  'exclude_release_steps': ['dev-release-tests']},
                 'custom', ['functional', 'uix'], 'dev-release-tests'),
                ({'schema': 'af.task-gate/1',
                  'labels': ['release:fast'],
                  'exclude_release_steps': []},
                 'fast', ['functional', 'e2e', 'uix'], ''),
            ):
                tc.write(root / '.config/task-gate.json', gate_doc)
                audit = subprocess.run([sys.executable, str(scripts / 'test-classes.py'), 'audit'],
                                       cwd=root, env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(audit.returncode, 0, audit.stdout + audit.stderr)
                result = subprocess.run(['bash', str(scripts / 'verify.sh'), '--profile', 'task'],
                                        cwd=root, env=env, capture_output=True, text=True, timeout=10)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                observed = tc.read(calls)
                task_plan = Path(observed['run']) / 'test-plan.json'
                self.assertEqual(observed['args'], ['task-local-check', f'TEST_PLAN={task_plan}'])
                self.assertEqual(observed['skip_release_steps'], want_skip)
                self.assertEqual({key: tc.read(task_plan)[key]
                                  for key in ('profile', 'context', 'selected')},
                                 {'profile': want_profile, 'context': 'gate',
                                  'selected': want_selected})
            custom_gate = root / 'custom-gate.json'
            tc.write(custom_gate, {'schema': 'af.task-gate/1',
                                   'labels': ['test:functional'],
                                   'exclude_release_steps': ['dev-release-tests', 'af-pin-tests']})
            result = subprocess.run(['bash', str(scripts / 'verify.sh'),
                                     '--gate-config', str(custom_gate),
                                     '--include-release-step', 'af-pin-tests'],
                                    cwd=root, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            observed = tc.read(calls)
            custom_plan = Path(observed['run']) / 'test-plan.json'
            self.assertEqual(observed['args'], ['test-build', 'task-gate-check',
                                                f'TEST_PLAN={custom_plan}'])
            self.assertEqual(observed['skip_release_steps'], 'dev-release-tests')
            self.assertEqual(tc.read(custom_plan)['selected'], ['functional'])
            calls.unlink()
            for args in (['--unknown'], ['--profile'], ['--profile', 'perf'],
                         ['--gate-config'], ['--gate-config', str(root / 'absent')],
                         ['--profile', 'task', '--unknown'],
                         ['--profile', 'task', '--label'],
                         ['--test-plan'], ['--test-plan', str(root / 'absent')]):
                result = subprocess.run(['bash', str(scripts / 'verify.sh'), *args], cwd=root,
                                        env=env, capture_output=True, timeout=10)
                self.assertEqual(result.returncode, 2)
                self.assertIn(b'usage: scripts/verify.sh', result.stderr)
                self.assertFalse(calls.exists())
            self.assertFalse((root / 'target').exists())

    def test_full_gate_build_precedes_python_tests_with_real_step_receipts(self):
        # Keep the actual wrapper, Make graph and receipt writer. Only expensive payloads
        # are stand-ins; never run a nested real gate from this preflight regression.
        aflip_steps = {
            'aflip-registry': ['python3', '-I', '-B', 'docs/aflip/aflip.py', 'check', '--json'],
            'aflip-registry-tests': ['python3', '-I', '-B', 'docs/aflip/test_aflip.py', '-v'],
        }
        preflight = [*aflip_steps, 'ci-disk', 'adr-catalog', 'task-preflight', 'prereqs',
                     'gate-owner', 'nextest-gate', 'stress-proof',
                     'test-time-report', 'provider-auth-host', 'pi-host', 'task-wake-probes', 'pr-report', 'pr-lines',
                     'test-classes', 'test-catalog', 'workspace-fixtures', 'performance-schemas',
                     'performance-kernel-harness']
        lint = ['fmt', 'lint', 'lint-diagnostic-features']
        tests = ['test', 'scenario-github-adapter', 'scenario-git-workspace', 'scenario-merge-watch',
                 'performance-lab', 'workspace-fixture-benchmark', 'test-perf-trace', 'test-perf-calibration']
        release = ['contract-inventory', 'contract-inventory-tests', 'release-harness', 'release-contract', 'release-contract-tests', 'dev-release-tests', 'release-resolution', 'changelog-notes-tests', 'changelog-notes',
                   'quarantine-scan-tests', 'af-pin-tests', 'af-pin', 'telemetry-contract']
        expected = [(label, 'preflight') for label in preflight]
        expected += [(label, 'lint') for label in lint] + [('test-build', 'build')]
        expected += [(label, 'tests') for label in tests]
        expected += [(label, 'release') for label in release]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            shutil.copy2(ROOT / 'Makefile', root / 'Makefile')
            copy_aflip_sources(root)
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py', 'ci-step.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            # All command paths required by the full Make entry must exist in the fixture.
            payloads = ['contract-inventory.py', 'test-contract-inventory.py', 'test-ci-disk.py', 'test-adr.py', 'test-task-preflight.py', 'test-prereqs.py', 'test-gate-owner.py',
                        'test-nextest-gate.py', 'test-stress-proof.py',
                        'test-test-time-report.py',
                        'test-provider-auth-host.py', 'test-scenario-github-adapter.py', 'test-scenario-git-workspace.py',
                        'test-scenario-merge-watch.py', 'test-pi-host.py', 'test-task-wake-probe.py', 'test-check-pr-report.py',
                        'test-pr-lines.py', 'test-class-python.py', 'test-classes.py',
                        'test-performance.py', 'test-workspace-fixtures.py', 'test-workspace-fixture-benchmark.py',
                        'performance/schemas.py', 'performance/cli.py',
                        'nextest-gate.py', 'changelog-notes.py', 'af-pin.py',
                        'test-changelog-notes.py', 'test-test-quarantine.py',
                        'release-contract.py', 'test-release-contract.py', 'test-dev-release.py']
            for name in payloads:
                path = scripts / name
                path.parent.mkdir(exist_ok=True)
                path.write_text('pass\n')
            (scripts / 'test-classes.py').write_text(
                'import os, pathlib, subprocess, sys\n'
                'if sys.argv[1] == "plan":\n'
                '    pathlib.Path(sys.argv[sys.argv.index("--output") + 1]).write_text("{}")\n'
                'elif sys.argv[1] == "execute":\n'
                '    for kind in ("functional", "e2e", "uix"):\n'
                '        subprocess.run([sys.executable, "scripts/ci-step.py", "--stage",\n'
                '                        "tests", "class-" + kind, sys.executable, "-c", "pass"],\n'
                '                       check=True)\n')
            (scripts / 'nextest-gate.py').write_text(
                'import json, os, pathlib, sys\n'
                'with pathlib.Path(os.environ["COMMAND_LOG"]).open("a") as f:\n'
                '    f.write(json.dumps(["native", *sys.argv[1:]]) + "\\n")\n')
            tools = root / 'bin'
            tools.mkdir()
            (tools / 'python3').symlink_to(sys.executable)
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\nimport json, os, pathlib, sys\n'
                             'with pathlib.Path(os.environ["COMMAND_LOG"]).open("a") as f:\n'
                             '    f.write(json.dumps(["cargo", *sys.argv[1:]]) + "\\n")\n'
                             'sys.exit(int(os.environ["BUILD_STATUS"]) if '
                             'sys.argv[1:] == ["test", "--locked", "--no-run"] else 0)\n')
            cargo.chmod(0o755)
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST', 'MAKE', 'TEST_'))}
            report = root / 'check.jsonl'
            metrics = root / 'metrics.jsonl'
            commands = root / 'commands.jsonl'
            env.update(PATH=str(tools) + os.pathsep + env['PATH'],
                       AF_GATE_TARGET_DIR=str(root / 'output'), AF_CHECK_REPORT=str(report),
                       AF_CI_METRICS=str(metrics), COMMAND_LOG=str(commands))
            for runner in ('nextest', 'cargo'):
                for entry, status in (('check', 0), ('check', 19), ('test', 0),
                                      ('fast', 0), ('fast', 19)):
                    with self.subTest(runner=runner, entry=entry, build_status=status):
                        report.unlink(missing_ok=True)
                        metrics.unlink(missing_ok=True)
                        commands.unlink(missing_ok=True)
                        env.update(TEST_RUNNER=runner, BUILD_STATUS=str(status))
                        command = (['bash', str(scripts / 'verify.sh'),
                                    *(['--profile', 'fast'] if entry == 'fast' else [])]
                                   if entry != 'test' else ['make', 'test'])
                        result = subprocess.run(command, cwd=root, env=env,
                                                capture_output=True, text=True, timeout=20)
                        self.assertEqual(result.returncode == 0, status == 0,
                                         result.stdout + result.stderr)
                        invoked = [json.loads(line) for line in commands.read_text().splitlines()]
                        probes = [c for c in invoked if c[0] == 'native' or 'af-sandbox' in c]
                        if entry == 'check' and not status:
                            self.assertEqual(probes, [
                                ['cargo', 'test', '--locked', '-p', 'af-sandbox', '--test',
                                 'container_probes', '--', '--ignored'],
                                ['cargo', 'test', '--locked', '-p', 'af-sandbox',
                                 'container::tests::a_timed_out_container_is_removed_before_execution_returns',
                                 '--', '--ignored', '--exact'],
                                ['native', '--repeat', '1', '--workspace', '--locked', '--profile',
                                 'ci', '--run-ignored', 'only', '--no-tests', 'fail', '-E',
                                 'binary_id(=af-runtime::it) & '
                                 'test(=task_review_execute_checks::a_container_check_executes_on_the_native_task_host)']])
                        else:
                            # In particular, standalone `make test` has no live probes in
                            # either runner mode, and a failed build never reaches them.
                            self.assertEqual(probes, [])
                        records = [json.loads(line) for line in report.read_text().splitlines()]
                        if entry == 'fast':
                            wanted = [('test-build', 'build')]
                            if not status:
                                wanted += [(label, 'release') for label in release]
                                wanted += [(label, 'preflight') for label in
                                           (*aflip_steps, 'gate-owner', 'test-classes', 'test-catalog')]
                                wanted += [(label, 'lint') for label in lint]
                                wanted += [(f'class-{kind}', 'tests') for kind in
                                           ('functional', 'e2e', 'uix')]
                        else:
                            wanted = (expected[:len(preflight) + len(lint) + 1] if status
                                      else expected if entry == 'check'
                                      else [('test-build', 'build'), ('test', 'tests')])
                        self.assertEqual([(r['label'], r['stage']) for r in records], wanted)
                        aflip_commands = {r['label']: r['command'] for r in records
                                          if r['label'] in aflip_steps}
                        reached_preflight = entry == 'check' or (entry == 'fast' and not status)
                        self.assertEqual(aflip_commands, aflip_steps if reached_preflight else {})
                        build = next(r for r in records if r['label'] == 'test-build')
                        self.assertEqual(build['command'], ['cargo', 'test', '--locked', '--no-run'])
                        self.assertEqual(build['exit_code'], status)
                        timed = [json.loads(line) for line in metrics.read_text().splitlines()]
                        self.assertEqual([r['label'] for r in timed],
                                         [r['label'] for r in records])
                        if status:
                            self.assertFalse(any(r['stage'] == 'tests' for r in records))
                            self.assertFalse(any(r['label'].startswith('class-') for r in records))
                            self.assertFalse(any(r['label'].startswith('class-') for r in timed))
                            continue
                        self.assertTrue(all(r['exit_code'] == 0 for r in records))
                        if entry == 'fast':
                            self.assertEqual(timed[0]['command'],
                                             ['cargo', 'test', '--locked', '--no-run'])
                            self.assertEqual(records[0]['stage'], 'build')
                            self.assertLess(0, next(i for i, r in enumerate(records)
                                                    if r['stage'] == 'tests'))
                            continue
                        rust = next(r for r in records if r['label'] == 'test')
                        # nextest starts through the quarantine exclusion (ADR-0268).
                        wanted = (['python3', 'scripts/test-classes.py', 'nextest-gate', '--']
                                  if runner == 'nextest' else ['cargo', 'test'])
                        self.assertEqual(rust['command'][:len(wanted)], wanted)
                        if entry == 'check':
                            python = next(r for r in records if r['label'] == 'performance-lab')
                            self.assertEqual(python['command'], ['python3', 'scripts/test-performance.py'])
                            self.assertLess(records.index(build), records.index(python))

    def test_selected_build_receipts_cover_all_variants_before_any_suite(self):
        # Real native wrapper, Make graph, class runner and receipt writer; only Cargo
        # and suite payloads are stand-ins. This also exercises hosted direct-class entry.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shutil.copy2(ROOT / 'Makefile', root / 'Makefile')
            copy_aflip_sources(root)
            shutil.copyfile(ROOT / 'rust-toolchain.toml', root / 'rust-toolchain.toml')
            shutil.copytree(ROOT / 'scripts', root / 'scripts')
            for directory in ('.config', 'schemas', '.github'):
                shutil.copytree(ROOT / directory, root / directory)
            copy_task_policy_sources(root, copy_schemas=False)
            # AF snapshots are read-only; this disposable fixture rewrites copied files.
            for path in root.rglob('*'):
                if path.is_file() and not path.is_symlink():
                    path.chmod(stat.S_IMODE(path.stat().st_mode) | stat.S_IWUSR)
            # The fixture inventory holds none of the shipped file's identities.
            tc.write(root / '.config/test-quarantine.json', EMPTY_QUARANTINE)
            scripts = root / 'scripts'
            for name in ('test-class-python.py', 'changelog-notes.py', 'af-pin.py',
                         'release-contract.py', 'performance/schemas.py', 'performance/cli.py', 'test-performance.py', 'contract-inventory.py'):
                (scripts / name).write_text('pass\n')
            tools = root / 'bin'
            tools.mkdir()
            (tools / 'python3').symlink_to(sys.executable)
            inventory = {'rust-suites': {
                'af-contracts': {'testcases': {'functional': {'ignored': False},
                                              'perf_trace::perf_case': {'ignored': False}}},
                'af-process': {'testcases': {'e2e_case': {'ignored': False}}},
                'af::it': {'testcases': {'cli_surface::uix_case': {'ignored': False}}},
                'af-runtime::perf_probe': {'testcases': {
                    'calibration_build_case': {'ignored': False}}}}}
            # A realistic generated class filter exceeds the strict per-argument bound.
            inventory['rust-suites']['af-contracts']['testcases'].update(
                {f'functional_case_{n:03}': {'ignored': False} for n in range(100)})
            tc.write(root / 'inventory.json', inventory)
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\n' + r"""
import json, os, pathlib, sys
if sys.argv[1:3] == ['nextest', 'list']:
    args = sys.argv[1:]
    variant = ('trace' if 'af-contracts/perf-trace,af-contracts/perf-calibration' in args
               else 'calibration' if '--features' in args else 'default')
    report = pathlib.Path(os.environ['AF_CHECK_REPORT'])
    records = [json.loads(line) for line in report.read_text().splitlines()]
    with open(os.environ['BUILDS'], 'a') as stream:
        stream.write(json.dumps({'variant': variant, 'records': records}) + '\n')
    print(pathlib.Path('inventory.json').read_text())
    print('compiler diagnostic', file=sys.stderr)
    if os.environ['FAIL_VARIANT'] == variant:
        sys.exit(19)
""")
            cargo.chmod(0o755)
            (scripts / 'nextest-gate.py').write_text("""
import json, os, pathlib, sys, xml.etree.ElementTree as ET
args = sys.argv[1:]
if '--filterset-file' in args:
    expression = pathlib.Path(args[args.index('--filterset-file') + 1]).read_text()
else:
    expression = ('binary_id(=af-runtime::it) & '
                  'test(=task_review_execute_checks::a_container_check_executes_on_the_native_task_host)')
    assert args == ['--repeat', '1', '--workspace', '--locked', '--profile', 'ci', '--run-ignored', 'only',
                    '--no-tests', 'fail', '-E', expression], args
if '--run-ignored' in args:
    cases = [('af-runtime::it',
              'task_review_execute_checks::a_container_check_executes_on_the_native_task_host')]
elif '--features' in args:
    cases = ([('af-contracts', 'perf_trace::perf_case')] if 'test(perf_)' in expression
             else [('af-runtime::perf_probe', 'calibration_build_case')])
elif 'af-process' in expression:
    cases = [('af-process', 'e2e_case')]
elif 'af::it' in expression:
    cases = [('af::it', 'cli_surface::uix_case')]
elif 'functional' in expression:
    names = json.loads(pathlib.Path('inventory.json').read_text())['rust-suites']['af-contracts']['testcases']
    cases = [('af-contracts', name) for name in names if name.startswith('functional')]
    assert len(expression) > 1024
else:
    cases = [('af-contracts', 'perf_trace::perf_case'),
             ('af-runtime::perf_probe', 'calibration_build_case')]
root = ET.Element('testsuites')
suite = ET.SubElement(root, 'testsuite')
for binary, name in cases:
    ET.SubElement(suite, 'testcase', classname=binary, name=name, time='0.01')
path = (pathlib.Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'store/ci/junit.xml'
        if os.getenv('AF_GATE_NEXTEST_RUN') else pathlib.Path('target/nextest/ci/junit.xml'))
path.parent.mkdir(parents=True, exist_ok=True)
ET.ElementTree(root).write(path, encoding='unicode')
""")
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST', 'MAKE', 'TEST_'))}
            report, builds = root / 'check.jsonl', root / 'builds.jsonl'
            env.update(PATH=str(tools) + os.pathsep + env['PATH'],
                       AF_GATE_TARGET_DIR=str(root / 'output'), AF_CHECK_REPORT=str(report),
                       BUILDS=str(builds), **devrec_env())
            full = list(tc.CLASSES)
            scenarios = [('native', selected, selected[0], failed)
                         for selected in (['functional'], ['perf'], full)
                         for failed in (('none', 'default', 'trace', 'calibration')
                                        if 'perf' in selected else ('none', 'default'))]
            scenarios += [('task', ['perf'], 'perf', 'none'),
                          ('release', ['perf'], 'perf', 'none')]
            # Hosted jobs retain the full plan in receipts but compile only their class.
            # A broken perf variant cannot block any hosted non-perf job.
            scenarios += [('hosted', full, kind, failed) for kind in tc.CLASSES
                          for failed in ('none', 'default', 'trace', 'calibration')]
            for entry, selected, kind, failed in scenarios:
                with self.subTest(entry=entry, selected=selected, kind=kind, failed=failed):
                    report.unlink(missing_ok=True)
                    builds.unlink(missing_ok=True)
                    shutil.rmtree(root / 'output', ignore_errors=True)
                    out = root / 'output/hosted'
                    labels = ['test:' + c for c in selected]
                    if entry == 'task':
                        plan, _ = tc.task_gate(labels=labels)
                        self.assertFalse((root / '.git').exists())
                    elif entry == 'release':
                        plan = tc.resolve(labels, 'tagged_release_pr', 'a' * 40, '1.2.3-rc.1')
                    else:
                        plan = tc.resolve(labels)
                    tc.write(root / 'plan.json', plan)
                    env['FAIL_VARIANT'] = failed
                    env['AF_HARNESS_EXACT_RELEASE'] = str(entry == 'release').lower()
                    if entry == 'task':
                        command = ['bash', 'scripts/verify.sh', '--profile', 'task', '--label', 'test:perf']
                    elif entry == 'native':
                        command = ['bash', 'scripts/verify.sh', '--test-plan', str(root / 'plan.json')]
                    else:
                        command = [sys.executable, 'scripts/test-classes.py', 'run', '--plan',
                                   str(root / 'plan.json'), '--class', kind, '--output', str(out)]
                    result = subprocess.run(command, cwd=root, env=env, capture_output=True,
                                            text=True, timeout=60)
                    includes_perf = 'perf' in selected if entry != 'hosted' else kind == 'perf'
                    required = ['default', 'trace', 'calibration'] if includes_perf else ['default']
                    failed_required = failed in required
                    self.assertEqual(result.returncode == 0, not failed_required,
                                     result.stdout + result.stderr)
                    records = [json.loads(line) for line in report.read_text().splitlines()]
                    compiled = [json.loads(line) for line in builds.read_text().splitlines()]
                    # Every real class runner step obeys the unchanged strict report fields.
                    for record in records:
                        self.assertRegex(record['label'], r'^[A-Za-z0-9][A-Za-z0-9_-]{0,127}$')
                        self.assertTrue(0 < len(record['command']) <= 64)
                        for argument in record['command']:
                            self.assertLessEqual(len(argument), 1024)
                            self.assertFalse(any(ord(c) < 32 or 127 <= ord(c) <= 159
                                                 for c in argument))
                    # No class-build receipt is emitted before its last feature variant.
                    # The Task route has already recorded the shared test-build.
                    variants = required
                    if failed_required:
                        variants = variants[:variants.index(failed) + 1]
                    self.assertEqual([r['variant'] for r in compiled[:len(variants)]], variants)
                    for r in compiled[:len(variants)]:
                        prior_builds = [s['label'] for s in r['records'] if s['stage'] == 'build']
                        self.assertEqual(prior_builds, ['test-build'] if entry == 'task' else [])
                    build = next(r for r in records if r['label'] == 'class-build')
                    self.assertEqual(build['stage'], 'build')
                    if failed_required:
                        self.assertNotEqual(build['exit_code'], 0)
                        # execute's outer class interval records its failure too;
                        # it must not hide a suite start or claim class success.
                        test_steps = [r for r in records if r['stage'] == 'tests']
                        self.assertTrue(all(r['label'] == 'class-' + selected[0]
                                            and r['exit_code'] != 0 for r in test_steps))
                        self.assertFalse(list((root / 'output').rglob('receipt.json')))
                        self.assertFalse(any(r['stage'] == 'build' and r['exit_code'] == 0
                                             for r in records))
                        continue
                    if entry == 'hosted':
                        self.assertEqual([r['variant'] for r in compiled], required)
                    class_harness = [r['command'][-1] for r in records
                                     if r['label'] == 'performance-kernel-harness'
                                     and r['stage'] == 'tests']
                    mode = '--development-preflight' if entry == 'task' else '--preflight'
                    self.assertEqual(class_harness, [mode] if includes_perf else [])
                    self.assertEqual(build['exit_code'], 0)
                    suites = [r for r in records if r['stage'] == 'tests']
                    self.assertTrue(suites)
                    self.assertTrue(all(records.index(r) > records.index(build) for r in suites))
                    self.assertIn('compiler diagnostic', result.stderr)
                    inventories = list((root / 'output').rglob('nextest-list.json'))
                    self.assertTrue(inventories)
                    self.assertTrue(all(tc.read(p) == inventory for p in inventories))
                    receipts = list((root / 'output').rglob('receipt.json'))
                    self.assertEqual(len(receipts), len(selected) if entry in ('native', 'task') else 1)
                    for receipt in receipts:
                        self.assertEqual(tc.read(receipt)['plan'], plan)
                    for p in (root / 'output').rglob('feature-*-list.json'):
                        self.assertEqual(tc.read(p), inventory)

    def test_class_workflow_uses_runner_temp_only_on_linux_and_children_inherit_it(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        classes = workflow.split('\n  classes:\n', 1)[1].split('\n  container-probes:\n', 1)[0]
        entry = classes.split('      - name: Run exactly the selected class\n', 1)[1]
        entry = entry.split('\n      - name:', 1)[0]
        recipe = entry.split('        run: |\n', 1)[1]
        recipe = '\n'.join(line[10:] for line in recipe.splitlines())
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            shutil.copyfile(ROOT / 'scripts/ci-step.py', scripts / 'ci-step.py')
            # Keep the real workflow shell and timing wrapper; replace only the class payload.
            # Its child creates a real temp file, like the subprocess sandboxes in class tests.
            child = ('import json, os, pathlib, tempfile\n'
                     'with tempfile.TemporaryFile() as stream:\n'
                     '    print(json.dumps({"tmpdir": os.getenv("TMPDIR"), '
                     '"temp_root": str(pathlib.Path(tempfile.gettempdir()).resolve())}))\n')
            (scripts / 'test-classes.py').write_text(
                'import json, os, pathlib, subprocess, sys\n'
                f'child = subprocess.check_output([sys.executable, "-c", {child!r}], text=True)\n'
                'pathlib.Path(os.environ["PROBE_OUTPUT"]).write_text(json.dumps({'
                '"args": sys.argv[1:], "tmpdir": os.getenv("TMPDIR"), '
                '"child": json.loads(child)}))\n')
            tools = root / 'bin'
            tools.mkdir()
            (tools / 'python3').symlink_to(sys.executable)
            runner_temp, ambient = root / 'runner temp', root / 'ambient temp'
            runner_temp.mkdir()
            ambient.mkdir()
            for platform, inherited in itertools.product(('Linux', 'macOS'), (None, str(ambient))):
                with self.subTest(platform=platform, inherited=inherited):
                    env = {k: v for k, v in os.environ.items()
                           if not k.startswith(('AF_', 'GITHUB_', 'RUNNER_')) and k != 'TMPDIR'}
                    probe, metrics = root / 'probe.json', root / 'metrics.jsonl'
                    metrics.unlink(missing_ok=True)
                    env.update(PATH=str(tools) + os.pathsep + env['PATH'],
                               RUNNER_OS=platform, RUNNER_TEMP=str(runner_temp),
                               TEST_CLASS='functional', AF_CI_METRICS=str(metrics),
                               PROBE_OUTPUT=str(probe))
                    if inherited is not None:
                        env['TMPDIR'] = inherited
                    result = subprocess.run(['bash', '-e', '-c', recipe], cwd=root, env=env,
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    observed = tc.read(probe)
                    expected = str(runner_temp) if platform == 'Linux' else inherited
                    self.assertEqual(observed['tmpdir'], expected)
                    self.assertEqual(observed['child']['tmpdir'], expected)
                    if expected is not None:
                        self.assertEqual(observed['child']['temp_root'], str(Path(expected).resolve()))
                    self.assertEqual(observed['args'], ['run', '--plan', 'target/test-classes/plan.json',
                                     '--class', 'functional', '--output', 'target/class-evidence'])
                    record, = [json.loads(line) for line in metrics.read_text().splitlines()]
                    self.assertEqual((record['label'], record['exit_code']), ('class-functional', 0))

    def test_fresh_base_workflow_entry_records_timing_without_a_target_directory(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        base = workflow.split('\n  base:\n', 1)[1].split('\n  classes:\n', 1)[0]
        entry = base.split('      - name: Always-on format, lint, policy and binary smoke\n', 1)[1]
        entry = entry.split('\n      - name:', 1)[0]
        metrics_path = tc.re.search(r'^          AF_CI_METRICS: (.+)$', entry, tc.re.M).group(1)
        recipe = entry.split('        run: |\n', 1)[1]
        recipe = '\n'.join(line[10:] for line in recipe.splitlines())
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / 'source'
            scripts = source / 'scripts'
            scripts.mkdir(parents=True)
            shutil.copyfile(ROOT / 'Makefile', source / 'Makefile')
            copy_aflip_sources(source)
            for name in ('ci-step.py', 'test-class-python.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            # Keep the real workflow/Make/timing entrypoints; stand in for the expensive payloads.
            sample = ('import unittest\nclass Case(unittest.TestCase):\n'
                      '    def test_recorded(self): self.assertTrue(True)\nunittest.main()\n')
            for name in ('test-test-classes.py', 'test-release-resolve.py', 'test-af-pin.py', 'test-gate-owner.py',
                         'test-changelog-notes.py', 'test-test-quarantine.py', 'test-release-contract.py', 'test-dev-release.py', 'test-contract-inventory.py'):
                (scripts / name).write_text(sample)
            for name in ('test-classes.py', 'changelog-notes.py', 'af-pin.py', 'release-contract.py', 'test-performance.py', 'contract-inventory.py'):
                (scripts / name).write_text('pass\n')
            (scripts / 'performance').mkdir(exist_ok=True)
            (scripts / 'performance/cli.py').write_text('pass\n')
            (scripts / 'release-smoke.sh').write_text('[ "$1" = target/debug/af ]\n')
            tools = root / 'bin'
            tools.mkdir()
            (tools / 'python3').symlink_to(sys.executable)
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\nimport json, os, pathlib, sys\n'
                             'if sys.argv[1] == "fmt":\n'
                             '    assert sys.argv[1:] == ["fmt", "--all", "--", "--check"]\n'
                             '    assert not pathlib.Path("target").exists()\n'
                             'with open(os.environ["FAKE_CARGO_CALLS"], "a") as stream:\n'
                             '    stream.write(json.dumps(sys.argv[1:]) + "\\n")\n')
            cargo.chmod(0o755)
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST'))}
            calls = root / 'cargo-calls.jsonl'
            env.update(PATH=str(tools) + os.pathsep + env['PATH'], AF_CI_METRICS=metrics_path,
                       FAKE_CARGO_CALLS=str(calls))
            self.assertFalse((source / 'target').exists())
            result = subprocess.run(['bash', '-e', '-c', recipe], cwd=source, env=env,
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            records = [json.loads(line) for line in (source / metrics_path).read_text().splitlines()]
            self.assertEqual([r['label'] for r in records], ['fmt', 'lint', 'lint-diagnostic-features',
                             'contract-inventory', 'contract-inventory-tests', 'release-harness', 'release-contract', 'release-contract-tests', 'dev-release-tests', 'release-resolution',
                             'changelog-notes-tests', 'changelog-notes', 'quarantine-scan-tests', 'af-pin-tests', 'af-pin',
                             'telemetry-contract', 'aflip-registry', 'aflip-registry-tests',
                             'gate-owner', 'test-classes', 'test-catalog', 'cli-smoke', 'release-smoke'])
            self.assertTrue(all(r['schema'] == 'af.ci-step/1' and r['exit_code'] == 0
                                and r['elapsed_seconds'] >= 0 and r['started_at'] for r in records))
            self.assertEqual([json.loads(line)[0] for line in calls.read_text().splitlines()],
                             ['fmt', 'clippy', 'clippy', 'run'])

    def test_real_make_recording_paths_write_only_external_gate_outputs(self):
        # A chmod seal is meaningful only as the unprivileged gate user; never skip this proof.
        self.assertNotEqual(os.geteuid(), 0, 'run policy tests as the unprivileged gate user')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / 'sealed source'
            scripts = source / 'scripts'
            scripts.mkdir(parents=True)
            shutil.copy2(ROOT / 'Makefile', source / 'Makefile')
            copy_aflip_sources(source)
            for name in ('ci-step.py', 'test-class-python.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            # Exercise all real Make recipes that invoke the recorder with tiny unittest inputs.
            sample = ('import unittest\nclass Case(unittest.TestCase):\n'
                      '    def test_recorded(self): self.assertTrue(True)\nunittest.main()\n')
            for name in ('test-test-classes.py', 'test-release-resolve.py', 'test-af-pin.py', 'test-gate-owner.py',
                         'test-changelog-notes.py', 'test-test-quarantine.py', 'test-release-contract.py', 'test-dev-release.py', 'test-contract-inventory.py'):
                (scripts / name).write_text(sample)
            for name in ('test-classes.py', 'changelog-notes.py', 'af-pin.py', 'release-contract.py', 'test-performance.py', 'contract-inventory.py'):
                (scripts / name).write_text('pass\n')
            (scripts / 'performance').mkdir(exist_ok=True)
            (scripts / 'performance/cli.py').write_text('pass\n')
            before = {str(p.relative_to(source)): p.read_bytes() for p in source.rglob('*') if p.is_file()}
            files = [p for p in source.rglob('*') if p.is_file()]
            for p in files:
                p.chmod(0o444)
            directories = [source, *(p for p in source.rglob('*') if p.is_dir())]
            for directory in directories:
                directory.chmod(0o555)
            try:
                with self.assertRaises(PermissionError):
                    (source / 'forbidden').write_text('no')
                output = root / 'external gate output'
                output.mkdir()
                env = {k: v for k, v in os.environ.items()
                       if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}
                metrics = output / 'timings/ci-metrics.jsonl'
                env.update(AF_GATE_NEXTEST_RUN=str(output), CARGO_TARGET_DIR=str(root / 'external target'),
                           AF_CI_METRICS=str(metrics))
                result = subprocess.run(['make', 'base-check'], cwd=source, env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(len(list((output / 'base-evidence').glob('*.xml'))), 9)
                records = [json.loads(line) for line in metrics.read_text().splitlines()]
                self.assertEqual(len(records), 18)
                self.assertTrue(all(r['exit_code'] == 0 for r in records))
                after = {str(p.relative_to(source)): p.read_bytes() for p in source.rglob('*') if p.is_file()}
                self.assertEqual(before, after)
                self.assertFalse((source / 'target').exists())
                self.assertEqual(list(source.rglob('__pycache__')), [])
            finally:
                for directory in directories:
                    directory.chmod(0o755)
                for p in files:
                    p.chmod(0o644)


class Catalog(unittest.TestCase):
    def test_build_scope_does_not_relax_plan_or_class_admission(self):
        from unittest import mock

        plan = tc.resolve(['test:functional'])
        tampered = copy.deepcopy(plan)
        tampered['selected'].append('perf')
        with mock.patch.object(tc.subprocess, 'run') as cargo:
            for value, kind, scope in ((plan, 'perf', 'class'), (plan, 'perf', 'plan'),
                                       (tampered, 'functional', 'class'),
                                       (tampered, 'functional', 'plan'),
                                       (plan, 'functional', 'unknown')):
                with self.subTest(kind=kind, scope=scope), self.assertRaises(ValueError):
                    tc.build_inventory(value, kind, Path('unused'), scope)
            cargo.assert_not_called()

    def test_gate_owner_is_always_on_and_precedes_selected_cargo_inventory(self):
        cat = tc.catalog()
        self.assertEqual(cat['scripts']['test-gate-owner.py'], 'functional')
        self.assertIn('test-gate-owner.py', cat['always_on_scripts'])
        self.assertEqual(cat['hosted_checks'], {'container-probes': 'e2e', 'telemetry-build-smoke': 'perf',
                                                'telemetry-runtime-smoke': 'perf'})
        source = (ROOT / 'scripts/test-classes.py').read_text()
        runner = source[source.index('def run_class('):source.index('def main(')]
        self.assertLess(runner.index("'test-gate-owner.py'"), runner.index("'build-inventory'"))
        recipes = (ROOT / 'Makefile').read_text()
        self.assertIn('gate-owner python3 scripts/test-gate-owner.py', recipes.split('preflight-check:', 1)[1])
        self.assertIn('test-gate-owner.py', recipes.split('base-check: release-check', 1)[1])
        self.assertEqual((ROOT / 'scripts/verify.sh').read_text().splitlines()[-1],
                         'exec python3 "$scripts_dir/gate-owner.py" bash "$scripts_dir/verify-body.sh" "$@"')

    def test_unclassified_hosted_validation_job_refuses_audit(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'Makefile').write_text((ROOT / 'Makefile').read_text())
            workflow = root / '.github/workflows/validate.yml'
            workflow.parent.mkdir(parents=True)
            source = (ROOT / '.github/workflows/validate.yml').read_text()
            cat = tc.catalog()
            cat.update(scripts={}, utilities=[], always_on_scripts=[])
            with mock.patch.object(tc, 'ROOT', root), mock.patch.object(tc, 'schema_parity'):
                workflow.write_text(source)
                tc.audit_source(cat)
                workflow.write_text(source + '\n  unclassified-smoke:\n    runs-on: ubuntu-latest\n')
                with self.assertRaisesRegex(ValueError, 'hosted validation job catalog drift'):
                    tc.audit_source(cat)

    def test_source_and_representative_fixture_partition(self):
        tc.audit_source()
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        entries = tc.partition(fixture)
        self.assertEqual({e['class'] for e in entries}, set(tc.CLASSES))
        self.assertEqual(len(entries), sum(len(s['testcases']) for s in fixture['rust-suites'].values()))
        for c in tc.CLASSES:
            expression = tc.filterset(entries, [c])
            self.assertIn('binary_id(', expression)
        self.assertEqual(tc.classify('af::it', 'perf_kernel_measure::guarded_kernel_experiments_refuse_every_tampered_harness'), 'perf')
        self.assertEqual(tc.classify('af::it', 'perf_kernel_measure::guarded_kernel_experiments_measure_one_judged_sample'), 'perf')
        self.assertEqual(tc.classify('af::it', 'cli_surface::usage_errors_name_only_the_failing_command'), 'uix')
        self.assertEqual(tc.classify('af::it', 'project::workflow'), 'e2e')
        self.assertEqual(tc.classify('af::bin/af', 'tui::tests::navigation'), 'uix')

    def test_main_cluster_and_telemetry_assignments_are_exact_e2e_records(self):
        catalog = tc.catalog()
        names = (
            'cluster_metadata::native_admission_direct_task_survives_compute_loss',
            'cluster_metadata::native_admission_direct_task_records_rejection',
            'cluster_metadata::native_admission_candidate_upload_requires_replica_quorum',
            'cluster_metadata::native_admission_work_and_gate_require_verified_bytes_and_fence_dispatch',
            'telemetry_bench::telemetry_final_child_cannot_open_external_account_authority_extra_paths',
        )
        for name in names:
            with self.subTest(name=name):
                self.assertEqual(catalog['exact']['af::it ' + name], 'e2e')
                self.assertEqual(tc.classify('af::it', name, catalog), 'e2e')

    def test_unknown_module_binary_and_overlap_refused(self):
        for b, n in [('new::binary', 'test'), ('af::it', 'new_module::test')]:
            with self.assertRaises(ValueError):
                tc.classify(b, n)
        cat = tc.catalog()
        cat['overrides']['af::bin/af']['tui::tests::'] = 'functional'
        with self.assertRaises(ValueError):
            tc.classify('af::bin/af', 'tui::tests::navigation', cat)

    def test_a_new_empty_binary_requires_catalog_review(self):
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        fixture['rust-suites']['unreviewed::empty'] = {'status': 'listed', 'testcases': {}}
        with self.assertRaisesRegex(ValueError, 'unclassified test binary'):
            tc.partition(fixture)

    def test_unreviewed_ignored_test_and_schema_drift_fail(self):
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        first = next(iter(fixture['rust-suites'].values()))
        next(iter(first['testcases'].values()))['ignored'] = True
        with self.assertRaises(ValueError):
            tc.partition(fixture)
        tc.schema_parity()
        for schema in tc.schema_documents().values():
            self.assertFalse(schema['additionalProperties'])


class Quarantine(unittest.TestCase):
    # Every guard reads this date, never the clock.
    today = '2026-10-29'
    held = 'af::it cli_surface::usage_errors_name_only_the_failing_command'

    def entry(self, **fields):
        value = {'state': 'quarantined', 'since': '2026-10-20', 'expires': '2026-11-03',
                 'evidence': ['gate-flake-1', 'gate-flake-2'], 'issue': 466}
        value.update(fields)
        return {k: v for k, v in value.items() if v is not None}

    def held_file(self, tests):
        """A test-local quarantine file in place of the shipped one, and an explicit today."""
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        path = Path(tmp.name) / 'test-quarantine.json'
        tc.write(path, {'schema': 'af.test-quarantine/1', 'tests': tests})
        for patch in (mock.patch.object(tc, 'QUARANTINE', path),
                      mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': self.today})):
            patch.start()
            self.addCleanup(patch.stop)

    def inventory(self):
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        suites = fixture['rust-suites']
        for name in ('cli_surface::help_lists_every_command', 'cli_surface::version_prints_one_line'):
            suites['af::it']['testcases'][name] = {'ignored': False}
        suites['af-process::cancellation']['testcases']['cancellation_after_exit_is_a_noop'] = {
            'ignored': False}
        return fixture

    @staticmethod
    def selects(expression, binary, name):
        for clause in expression.split(' | '):
            prefix = f'(binary_id(={binary}) & test(/'
            if clause.startswith(prefix):
                return tc.re.match(clause[len(prefix):-len('/))')], name) is not None
        return False

    def test_the_shipped_file_passes_every_guard_and_an_empty_file_selects_what_the_catalog_does(self):
        self.assertIn('test-quarantine-v1.json', tc.schema_documents())
        shipped = tc.read(SHIPPED_QUARANTINE)
        today = shipped_today(shipped)
        if not shipped['tests']:
            self.assertEqual(today, self.today)
        with mock.patch.object(tc, 'QUARANTINE', SHIPPED_QUARANTINE), \
                mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': today}):
            # The shape, entry, feature-selector, expiry and #[ignore] guards.
            held = tc.quarantine()
            self.assertEqual(held, shipped['tests'])
            # The catalog guard: each held identity resolves to a catalogued class.
            with mock.patch.object(sys, 'argv', ['test-classes.py', 'audit']):
                tc.main()  # The `test-catalog` step of make check.
            # partition's #[ignore] and policy-drift guards, on the fixture inventory plus every
            # held identity. Its absent-identity guard needs the real `cargo nextest list`
            # inventory, which the class runner partitions; this offline test has none.
            fixture = self.inventory()
            for identity in held:
                binary, name = identity.split(' ')
                fixture['rust-suites'].setdefault(binary, {'testcases': {}})['testcases'][name] = {
                    'ignored': False}
            entries = tc.partition(fixture)
            self.assertEqual({e['binary'] + ' ' + e['test'] for e in entries if e['class'] == 'quarantine'},
                             set(held))
        # An empty quarantine selects exactly what the catalog alone selects, in every plan.
        self.held_file({})
        fixture = self.inventory()
        entries = tc.partition(fixture)
        self.assertEqual(entries, tc.partition(fixture, held={}))
        self.assertTrue(all(e['class'] in tc.CLASSES for e in entries))
        plans = [tc.resolve(), tc.resolve(['release:fast'], 'gate'), tc.resolve(['release:full'], 'pr'),
                 *(tc.resolve(['test:' + c]) for c in tc.CLASSES)]
        for plan in plans:
            with self.subTest(selected=plan['selected']):
                self.assertEqual(tc.filterset(entries, plan['selected']),
                                 tc.filterset(tc.partition(fixture, held={}), plan['selected']))

    def test_a_quarantined_test_leaves_the_fast_and_full_filters_but_its_siblings_stay(self):
        other = 'af-process::cancellation cancellation_before_spawn_cannot_execute_the_command'
        self.held_file({self.held: self.entry(), other: self.entry(state='flaky', issue=None)})
        entries = tc.partition(self.inventory())
        classes = {e['binary'] + ' ' + e['test']: e['class'] for e in entries}
        self.assertEqual(classes[self.held], 'quarantine')
        self.assertEqual(classes[other], 'quarantine')
        self.assertNotIn('quarantine', tc.CLASSES)
        for plan in (tc.resolve(['release:fast'], 'gate'), tc.resolve(['release:full'], 'pr')):
            self.assertNotIn('quarantine', plan['selected'])
            expression = tc.filterset(entries, plan['selected'])
            with self.subTest(profile=plan['profile']):
                self.assertFalse(self.selects(expression, 'af::it', self.held.split(' ')[1]))
                self.assertFalse(self.selects(expression, *other.split(' ')))
                for binary, name in [('af::it', 'cli_surface::help_lists_every_command'),
                                     ('af::it', 'cli_surface::version_prints_one_line'),
                                     ('af-process::cancellation', 'cancellation_after_exit_is_a_noop'),
                                     ('af-contracts::schema_parity',
                                      'a_gate_cleanup_is_one_closed_transition_referencing_no_artifact')]:
                    self.assertTrue(self.selects(expression, binary, name), (binary, name))
        full = tc.filterset(entries, list(tc.CLASSES))
        self.assertTrue(self.selects(full, 'af::it',
                                     'perf_kernel_measure::guarded_kernel_experiments_refuse_every_tampered_harness'))
        # The class report counts no quarantined case in any class row or timing.
        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / 'junit.xml'
            junit.write_text('<testsuites><testsuite name="af::it">'
                             '<testcase classname="af::it" name="cli_surface::usage_errors_name_only_the_failing_command"'
                             ' time="9"><failure/></testcase>'
                             '<testcase classname="af::it" name="cli_surface::version_prints_one_line" time="1"/>'
                             '</testsuite></testsuites>')
            value = tc.report(tc.resolve(['release:full'], 'pr'), [junit], inventory=entries)
        self.assertEqual(value['classes']['uix']['count'], 1)
        self.assertEqual(value['classes']['uix']['failed'], 0)
        self.assertEqual(value['classes']['uix']['test_seconds'], 1)
        self.assertEqual(sum(row['inventory_count'] for row in value['classes'].values()), len(entries) - 2)

    def refusal(self, tests, *needles, inventory=None):
        self.held_file(tests)
        with self.assertRaises(ValueError) as caught:
            if inventory is None:
                with mock.patch.object(sys, 'argv', ['test-classes.py', 'audit']):
                    tc.main()  # The `test-catalog` step of make check.
            else:
                tc.partition(inventory)
        for needle in (*needles, 'fix: '):
            self.assertIn(needle, str(caught.exception))

    def test_each_guard_refuses_naming_the_entry_and_the_fix(self):
        cases = [
            ({self.held: self.entry(owner='me')}, "unknown field ['owner']"),
            ({self.held: self.entry(state='skipped')}, "state 'skipped'"),
            ({self.held: self.entry(state=None)}, "missing field ['state']"),
            ({self.held: self.entry(since='2026-10-32')}, '`since`'),
            ({self.held: self.entry(expires='03.11.2026')}, '`expires`'),
            ({self.held: self.entry(expires='2026-10-20')}, 'is not after since'),
            ({self.held: self.entry(expires='2026-11-04')}, 'at most 14 days'),
            ({self.held: self.entry(evidence=[])}, 'evidence'),
            ({self.held: self.entry(evidence=['no spaces'])}, 'evidence'),
            ({self.held: self.entry(issue=0)}, 'issue 0'),
            ({self.held: self.entry(issue=True)}, 'issue True'),
            ({self.held: self.entry(since='2026-10-14', expires='2026-10-28')},
             'expired on 2026-10-28 (today is 2026-10-29)'),
            ({'af::it perf_kernel_measure::guarded_kernel_experiments_measure_one_judged_sample': self.entry()},
             'an #[ignore] test cannot be quarantined'),
            ({'af::it no_such_module::a_test': self.entry()}, 'unclassified module'),
            ({'af::it': self.entry()}, 'nextest identity'),
        ]
        for tests, needle in cases:
            with self.subTest(needle=needle):
                self.refusal(tests, '.config/test-quarantine.json: ' + next(iter(tests)), needle)
        # Today is the last valid day; a date after since is required, not the clock.
        self.held_file({self.held: self.entry(since='2026-10-15', expires='2026-10-29')})
        self.assertEqual(list(tc.quarantine()), [self.held])
        # The window is checked as a difference, so the last representable dates still pass
        # or refuse with the entry's message.
        self.held_file({self.held: self.entry(since='9999-12-20', expires='9999-12-21')})
        self.assertEqual(list(tc.quarantine()), [self.held])
        self.refusal({self.held: self.entry(since='9999-12-01', expires='9999-12-31')},
                     '.config/test-quarantine.json: ' + self.held, 'at most 14 days')

    def test_the_file_shape_and_the_entry_bound_are_guarded(self):
        for value in ({'schema': 'af.test-quarantine/2', 'tests': {}}, {'schema': 'af.test-quarantine/1'},
                      {'schema': 'af.test-quarantine/1', 'tests': {}, 'extra': 1}):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'unsupported test quarantine.*fix:'):
                tc.quarantine(today=tc.dt.date(2026, 10, 29), value=value)
        many = {f'af::it cli_surface::case_{i}': self.entry() for i in range(21)}
        self.refusal(many, '21 entries, at most 20', 'cli_surface::case_0')
        twenty = dict(list(many.items())[:20])
        self.held_file(twenty)
        self.assertEqual(len(tc.quarantine()), 20)
        with mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': '29.10.2026'}), \
                self.assertRaisesRegex(ValueError, 'AF_TEST_QUARANTINE_TODAY'):
            tc.quarantine()

    def test_inventory_guards_refuse_absent_and_ignored_identities(self):
        absent = 'af::it cli_surface::renamed_away'
        self.refusal({absent: self.entry()}, '.config/test-quarantine.json: ' + absent,
                     'not in the test inventory', inventory=self.inventory())
        fixture = self.inventory()
        fixture['rust-suites']['af::it']['testcases'][self.held.split(' ')[1]]['ignored'] = True
        self.refusal({self.held: self.entry()}, '.config/test-quarantine.json: ' + self.held,
                     'an #[ignore] test cannot be quarantined', inventory=fixture)

    def test_a_feature_only_identity_is_refused_as_outside_the_default_feature_inventory(self):
        feature_only = ('af-runtime::perf_probe calibration_build::'
                        'calibration_build_probe_injects_once_inside_the_region_and_keeps_its_oracle')
        needles = ('covers the default-feature inventory only',
                   'fix the test, or exclude it from its feature selector by hand')
        self.refusal({feature_only: self.entry()}, '.config/test-quarantine.json: ' + feature_only,
                     'calibration feature build', *needles)
        # At partition time too, before the generic absent-identity guard could name it.
        self.refusal({feature_only: self.entry()}, *needles, inventory=self.inventory())
        self.assertNotIn('not in the test inventory', str(self.held_refusal(feature_only)))
        trace = 'af-contracts perf_trace::tests::a_recorder_test'
        self.refusal({trace: self.entry()}, '.config/test-quarantine.json: ' + trace,
                     'trace feature build', *needles)

    def held_refusal(self, identity):
        self.held_file({identity: self.entry()})
        with self.assertRaises(ValueError) as caught:
            tc.partition(self.inventory())
        return caught.exception

    @staticmethod
    def excluded(arguments, binary, name):
        # The exclusion is one `not (...)` over exact `binary_id` and `test` equalities.
        expression = arguments[arguments.index('-E') + 1]
        held = tc.re.findall(r'\(binary_id\(=([^)]+)\) & test\(=([^)]+)\)\)', expression)
        assert expression == 'not (' + ' | '.join(f'(binary_id(={b}) & test(={n}))' for b, n in held) + ')'
        return (binary, name) in held

    def test_the_full_gate_route_runs_nextest_without_the_quarantined_test(self):
        # The ordinary full selection keeps its quarantine exclusion. The separate live
        # proof runs only the exact ignored native test, once, after the full prerequisites.
        dry = subprocess.run(['make', '-n', 'check', 'TEST_THREADS=4'], cwd=ROOT, capture_output=True,
                             text=True, check=True).stdout
        route = 'scripts/test-classes.py nextest-gate -- --locked --profile ci --test-threads 4'
        self.assertIn(route, dry)
        self.assertEqual(dry.count(route), 1)
        self.assertEqual(dry.count('scripts/nextest-gate.py'), 1)
        self.assertIn('--repeat 1 --workspace --locked --profile ci --run-ignored only '
                      '--no-tests fail', dry)
        argv = ['test-classes.py', *route.split(' ')[1:]]
        caller = argv[argv.index('--') + 1:]

        def run(tests):
            self.held_file(tests)
            with mock.patch.object(sys, 'argv', argv), mock.patch.object(tc.os, 'execv') as execv:
                self.assertEqual(tc.main(), 0)
            executable, command = execv.call_args.args
            self.assertEqual(command[:2], [executable, str(ROOT / 'scripts/nextest-gate.py')])
            return command[2:]

        self.assertEqual(run({}), caller)  # An empty quarantine changes nothing.
        sibling = 'af::it cli_surface::help_lists_every_command'
        arguments = run({self.held: self.entry()})
        self.assertEqual(arguments[:-2], caller)
        self.assertTrue(self.excluded(arguments, *self.held.split(' ')))
        self.assertFalse(self.excluded(arguments, *sibling.split(' ')))
        with self.assertRaisesRegex(ValueError, 'only filter; fix: '):
            tc.gate_arguments([*caller, '-E', 'all()'], {self.held: self.entry()})
        self.held_file({self.held: self.entry(since='2026-10-01', expires='2026-10-10')})
        with mock.patch.object(sys, 'argv', argv), mock.patch.object(tc.os, 'execv') as execv, \
                self.assertRaisesRegex(ValueError, 'expired on 2026-10-10'):
            tc.main()
        execv.assert_not_called()


class Gates(unittest.TestCase):
    def good(self, plan):
        return {'resolve': {'result': 'success', 'outputs': {'plan': json.dumps(plan, separators=(',', ':'))}},
                'base': {'result': 'success'}, 'classes': {'result': 'success'},
                'container-probes': {'result': 'success' if 'e2e' in plan['selected'] else 'skipped'},
                'telemetry-build-smoke': {'result': 'success' if 'perf' in plan['selected'] else 'skipped'},
                'telemetry-runtime-smoke': {'result': 'success' if 'perf' in plan['selected'] else 'skipped'}}

    def test_all_required_results_fail_closed(self):
        plan = tc.resolve(['release:full'], 'pr')
        good = self.good(plan)
        tc.aggregate(plan, good)
        for key in good:
            for state in ('failure', 'cancelled', 'skipped', ''):
                bad = copy.deepcopy(good); bad[key]['result'] = state
                with self.subTest(key=key, state=state), self.assertRaises(ValueError):
                    tc.aggregate(plan, bad)
            bad = copy.deepcopy(good); del bad[key]
            with self.assertRaises(ValueError):
                tc.aggregate(plan, bad)
        bad = copy.deepcopy(good); bad['resolve']['outputs'] = {}
        with self.assertRaises(ValueError):
            tc.aggregate(plan, bad)
        plan = tc.resolve(['test:perf'], 'pr')
        tc.aggregate(plan, self.good(plan))

    def test_telemetry_smoke_requires_actual_success_only_when_perf_selected(self):
        plans = [tc.resolve(labels, 'pr') for labels in
                 ([], ['no-perf'], ['release:fast'], ['test:perf'], ['release:full'])]
        plans += [tc.resolve(context=context) for context in ('local', 'gate', 'release_pr', 'release')]
        for plan in plans:
            expected = 'success' if 'perf' in plan['selected'] else 'skipped'
            for job in ('telemetry-build-smoke', 'telemetry-runtime-smoke'):
                for state in ('success', 'skipped', 'failure', 'cancelled', ''):
                    needs = self.good(plan)
                    needs[job]['result'] = state
                    with self.subTest(plan=plan, job=job, state=state):
                        if state == expected:
                            tc.aggregate(plan, needs)
                        else:
                            with self.assertRaises(ValueError):
                                tc.aggregate(plan, needs)
                needs = self.good(plan)
                del needs[job]
                with self.assertRaises(ValueError):
                    tc.aggregate(plan, needs)

    def test_tagged_fast_gates_use_the_e2e_selection_on_both_platforms(self):
        platforms = ['Linux', 'macOS']
        for version, e2e in [('1.2.3-rc.1', False), ('1.2.3', True)]:
            with self.subTest(version=version), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                plan = tc.resolve(['release:fast'], 'tagged_release_pr', Release.sha, version)
                output = root / 'outputs'
                subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                                '--bound', json.dumps(plan), '--sha', Release.sha,
                                '--output', str(root / 'plan.json'), '--github-output', str(output)],
                               check=True, capture_output=True)
                self.assertIn(f'e2e={str(e2e).lower()}', output.read_text().splitlines())
                needs = self.good(plan)
                tc.aggregate(plan, needs)
                if e2e:
                    for state in ({}, {'result': 'failure'}, {'result': 'skipped'}):
                        with self.assertRaisesRegex(ValueError, 'container-probes must be success'):
                            tc.aggregate(plan, dict(needs, **{'container-probes': state}))
                for platform in platforms:
                    for kind in plan['selected']:
                        tc.write(root / platform / kind / 'receipt.json', {
                            'schema': tc.RECEIPT, 'plan': plan, 'platform': platform,
                            'class': kind, 'status': 'success'})
                tc.receipts(plan, root, platforms)
                if e2e:
                    for platform in platforms:
                        path = root / platform / 'e2e/receipt.json'
                        receipt = tc.read(path)
                        path.unlink()
                        with self.assertRaisesRegex(ValueError, 'missing class receipts'):
                            tc.receipts(plan, root, platforms)
                        tc.write(path, dict(receipt, status='failure'))
                        with self.assertRaisesRegex(ValueError, 'invalid/duplicate class receipt'):
                            tc.receipts(plan, root, platforms)
                        tc.write(path, receipt)

    def test_selected_platform_receipts_are_exact_and_complete(self):
        plan = tc.resolve(['test:uix'])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ValueError):
                tc.receipts(plan, root, ['Linux', 'macOS'])
            receipt = {'schema': tc.RECEIPT, 'plan': plan,
                       'platform': 'Linux', 'class': 'uix', 'status': 'success'}
            tc.write(root / 'linux/receipt.json', receipt)
            tc.receipts(plan, root, ['Linux'])
            for mutation in [{'status': 'cancelled'}, {'class': 'perf'}, {'unexpected': 1},
                             {'schema': 'af.test-class-receipt/2'},
                             {'plan': tc.resolve(['test:perf'])}]:
                bad = dict(receipt, **mutation)
                tc.write(root / 'linux/receipt.json', bad)
                with self.assertRaises(ValueError):
                    tc.receipts(plan, root, ['Linux'])
            tc.write(root / 'linux/receipt.json', receipt)
            tc.write(root / 'duplicate/receipt.json', receipt)
            with self.assertRaises(ValueError):
                tc.receipts(plan, root, ['Linux'])


class Metrics(unittest.TestCase):
    def test_cli_report_and_aggregate_keep_build_evidence_out_of_class_totals(self):
        plan = tc.resolve(['release:full'], 'pr')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tc.write(root / 'plan.json', plan)
            tc.write(root / 'needs.json', Gates().good(plan))
            env = dict(os.environ)
            env.pop('GITHUB_STEP_SUMMARY', None)

            def cli(*args):
                return subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'),
                                       *args], cwd=root, env=env, capture_output=True, text=True)

            def metric(label, seconds, stage='tests'):
                return {'schema': 'af.ci-step/1', 'stage': stage, 'label': label,
                        'elapsed_seconds': seconds, 'exit_code': 0,
                        'started_at': '2026-10-27T00:00:00+00:00'}

            def steps(path, records):
                path.write_text('\n'.join(map(json.dumps, records)) + '\n')

            def report(path, output):
                return cli('report', '--plan', 'plan.json', '--steps', str(path),
                           '--source-run', 'synthetic-cli-regression', '--source-sha', 'none',
                           '--output', str(output))

            def aggregate():
                return cli('aggregate', '--plan', 'plan.json', '--needs', 'needs.json',
                           '--evidence', str(root / 'artifacts'), '--platforms', 'Linux')

            combined = []
            for kind, seconds in zip(tc.CLASSES, (5, 0, 7, 11)):
                artifact = root / 'artifacts' / ('validation-class-Linux-' + kind)
                evidence = artifact / 'class-evidence'
                tc.write(evidence / 'receipt.json', {'schema': tc.RECEIPT,
                         'plan': plan, 'platform': 'Linux', 'class': kind, 'status': 'success'})
                path = artifact / 'class-metrics.jsonl'
                output = evidence / 'report.json'
                inner = [metric('class-build', 2, 'build'), metric('class-' + kind + '-inner', 1)]
                # Hosted run reports before the outer wrapper has written its own receipt.
                steps(path, inner)
                result = report(path, output)
                self.assertEqual(result.returncode, 0, result.stderr)
                value = tc.read(output)
                self.assertEqual(value['ci_steps'], inner)
                self.assertIsNone(value['classes'][kind]['step_seconds'])
                self.assertIsNone(value['class_runner_seconds'])
                self.assertIsNone(value['parallel_class_critical_path_seconds'])
                records = inner + [metric('class-' + kind, seconds)]
                combined.extend(records)
                steps(path, records)
                result = report(path, output)
                self.assertEqual(result.returncode, 0, result.stderr)
                value = tc.read(output)
                self.assertEqual(value['ci_steps'], records)
                self.assertEqual(set(value['classes']), set(tc.CLASSES))
                self.assertEqual(value['classes'][kind]['step_seconds'], seconds)
                self.assertIsNone(value['class_runner_seconds'])  # Other selected jobs are absent.

            steps(root / 'combined.jsonl', combined)
            result = report(root / 'combined.jsonl', root / 'combined.json')
            self.assertEqual(result.returncode, 0, result.stderr)
            value = tc.read(root / 'combined.json')
            self.assertEqual(value['ci_steps'], combined)
            self.assertEqual(value['class_runner_seconds'], 23)
            self.assertEqual(value['parallel_class_critical_path_seconds'], 11)

            result = aggregate()
            self.assertEqual(result.returncode, 0, result.stderr)
            value = tc.read(root / 'target/test-classes/validation-metrics.json')['platforms']['Linux']
            self.assertEqual(value['observed_runner_command_seconds'], 23)
            self.assertEqual(value['parallel_class_critical_path_seconds'], 11)
            self.assertEqual(value['observed_command_envelope_seconds'], 11)
            self.assertEqual(value['classes']['e2e']['command_seconds'], 0)
            self.assertEqual(value['classes']['e2e']['runner_cost_share'], 0)
            self.assertAlmostEqual(value['classes']['functional']['runner_cost_share'], 5 / 23)

            artifact = root / 'artifacts/validation-class-Linux-functional'
            path = artifact / 'class-metrics.jsonl'
            output = artifact / 'class-evidence/report.json'
            inner = [metric('class-build', 2, 'build')]
            for invalid in (-1, 'NaN', 'Infinity'):
                with self.subTest(invalid=invalid):
                    steps(path, inner + [metric('class-functional', invalid)])
                    result = report(path, output)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('invalid duration', result.stderr)
                    result = aggregate()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('invalid duration', result.stderr)
            for records in (inner, inner + [metric('class-functional', 5)] * 2,
                            inner + [dict(metric('class-functional', 5), exit_code=1)]):
                steps(path, records)
                result = aggregate()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('missing/failed outer class metric', result.stderr)
            steps(path, inner + [metric('class-functional', 5)])
            (artifact / 'class-evidence/receipt.json').unlink()
            result = aggregate()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('missing class receipts', result.stderr)

    def test_perf_smoke_cost_is_separate_but_extends_observed_envelope(self):
        plan = tc.resolve(['test:perf'])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact = root / 'validation-class-Linux-perf-1'
            evidence = artifact / 'class-evidence'
            tc.write(evidence / 'receipt.json', {'platform': 'Linux', 'class': 'perf'})
            tc.write(evidence / 'report.json', {'plan': plan, 'classes': {'perf': {'passed': 1}}})
            outer = {'label': 'class-perf', 'started_at': '2026-10-25T00:00:00+00:00',
                     'elapsed_seconds': 5, 'exit_code': 0}
            (artifact / 'class-metrics.jsonl').write_text(json.dumps(outer) + '\n')
            smoke = root / 'validation-telemetry-smoke-1'
            smoke.mkdir()
            (smoke / 'telemetry-smoke-metrics.jsonl').write_text(json.dumps(dict(
                outer, label='telemetry-measurement-smoke', elapsed_seconds=20)) + '\n')
            runtime = root / 'validation-telemetry-runtime-smoke-1'
            runtime.mkdir()
            (runtime / 'telemetry-runtime-smoke-metrics.jsonl').write_text(json.dumps(dict(
                outer, label='telemetry-runtime-smoke', elapsed_seconds=30)) + '\n')
            value = tc.aggregate_metrics(plan, root, ['Linux'])['platforms']['Linux']
            self.assertEqual(value['observed_runner_command_seconds'], 5)
            self.assertEqual(value['classes']['perf']['runner_cost_share'], 1)
            self.assertEqual(value['perf_smoke'], {'state': 'RAN', 'command_seconds': 50})
            self.assertEqual(value['observed_command_envelope_seconds'], 30)
            self.assertEqual(value['last_finishing_command'], 'telemetry-runtime-smoke')

    def test_aggregate_reports_parallel_envelope_and_disjoint_cost(self):
        plan = tc.resolve(['test:functional', 'test:uix'])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            def metric(path, value):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(json.dumps(value) + '\n')
            for kind, seconds in [('functional', 10), ('uix', 5)]:
                artifact = root / ('validation-class-Linux-' + kind)
                evidence = artifact / 'class-evidence'
                tc.write(evidence / 'receipt.json', {'schema': tc.RECEIPT, 'plan': plan,
                         'platform': 'Linux', 'class': kind, 'status': 'success'})
                tc.write(evidence / 'report.json', {'plan': plan, 'classes': {kind: {'passed': 1}}})
                metric(artifact / 'class-metrics.jsonl', {'label': 'class-' + kind,
                         'started_at': '2026-10-25T00:00:00+00:00', 'elapsed_seconds': seconds,
                         'exit_code': 0})
            base = root / 'validation-base-Linux-1'
            metric(base / 'base-metrics.jsonl', {'label': 'fmt', 'started_at': '2026-10-25T00:00:01+00:00',
                                                  'elapsed_seconds': 2, 'exit_code': 0})
            value = tc.aggregate_metrics(plan, root, ['Linux'])['platforms']['Linux']
            self.assertEqual(value['observed_runner_command_seconds'], 15)
            self.assertAlmostEqual(value['classes']['functional']['runner_cost_share'], 10 / 15)
            self.assertAlmostEqual(value['classes']['uix']['runner_cost_share'], 5 / 15)
            self.assertAlmostEqual(sum(row['runner_cost_share'] for row in value['classes'].values()
                                       if row['state'] == 'RAN'), 1)
            self.assertEqual(value['observed_command_envelope_seconds'], 10)
            self.assertEqual(value['parallel_class_critical_path_seconds'], 10)
            self.assertEqual(value['base_command_seconds'], 2)
            self.assertIsNone(value['container_command_seconds'])
            self.assertEqual(value['classes']['perf']['state'], 'NOT RUN')
            self.assertEqual(value['last_finishing_command'], 'class-functional')

    def test_container_cost_and_finish_are_separate_from_class_runner_shares(self):
        plan = tc.resolve(['test:e2e'])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            artifact = root / 'validation-class-Linux-e2e-1'
            evidence = artifact / 'class-evidence'
            tc.write(evidence / 'receipt.json', {'platform': 'Linux', 'class': 'e2e'})
            tc.write(evidence / 'report.json', {'plan': plan, 'classes': {'e2e': {'passed': 1}}})
            outer = {'label': 'class-e2e', 'started_at': '2026-10-25T00:00:00+00:00',
                     'elapsed_seconds': 5, 'exit_code': 0}
            inner = dict(outer, label='inner-step', elapsed_seconds=3)
            (artifact / 'class-metrics.jsonl').write_text('\n'.join(map(json.dumps, [inner, outer])) + '\n')
            for name, seconds, start in [('base', 2, 1), ('container', 20, 4)]:
                path = root / f'validation-{name}-Linux-1' / f'{name}-metrics.jsonl'
                path.parent.mkdir()
                path.write_text(json.dumps({'label': name, 'started_at': f'2026-10-25T00:00:0{start}+00:00',
                                            'elapsed_seconds': seconds, 'exit_code': 0}) + '\n')
            result = tc.aggregate_metrics(plan, root, ['Linux'])
            value = result['platforms']['Linux']
            self.assertEqual(value['observed_runner_command_seconds'], 5)
            self.assertEqual(value['classes']['e2e']['runner_cost_share'], 1)
            self.assertEqual(value['base_command_seconds'], 2)
            self.assertEqual(value['container_command_seconds'], 20)
            self.assertEqual(value['parallel_class_critical_path_seconds'], 5)
            self.assertEqual(value['observed_command_envelope_seconds'], 24)
            self.assertEqual(value['last_finishing_command'], 'container')
            summary = tc.aggregate_summary(result)
            self.assertIn('class runner command cost 5.000s', summary)
            self.assertIn('Base commands: 2; container commands: 20.', summary)
            self.assertIn('Class runner share', summary)

    def test_missing_skipped_and_parallel_are_not_zero_or_wall_savings(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            junit = root / 'junit.xml'
            junit.write_text('''<testsuites time="7"><testsuite name="af::it">
              <testcase classname="af::it" name="cli_surface::ok" time="2"/>
              <testcase classname="af::it" name="project::skip"><skipped/></testcase>
              <testcase classname="af::it" name="project::bad" time="3"><failure/></testcase>
              </testsuite></testsuites>''')
            steps = root / 'steps.jsonl'
            steps.write_text('\n'.join(json.dumps({'schema': 'af.ci-step/1', 'label': 'class-' + c,
                                                    'elapsed_seconds': seconds})
                                        for c, seconds in [('functional', 10), ('e2e', 20), ('uix', 5)]))
            value = tc.report(tc.resolve(context='pr'), [junit], [steps])
            self.assertEqual(value['parallel_class_critical_path_seconds'], 20)
            self.assertEqual(value['class_runner_seconds'], 35)
            self.assertEqual(value['classes']['e2e']['skipped'], 1)
            self.assertEqual(value['classes']['e2e']['failed'], 1)
            self.assertIsNone(value['classes']['perf']['test_seconds'])
            self.assertIsNone(value['classes']['perf']['not_run'])
            self.assertEqual(value['junit_runs'][0]['wall_seconds'], 7)
            self.assertTrue(value['missing_data'])
            self.assertIsNone(tc.report(tc.resolve(), [junit])['class_runner_seconds'])
            with self.assertRaises(ValueError):
                tc.report(tc.resolve(), [junit, junit])

    def test_replay_demonstrates_four_profiles_without_claiming_measured_savings(self):
        path = ROOT / 'fixtures/test-classes/timing.xml'
        result = tc.report(tc.resolve(), [path], replay=True,
                           provenance={'source_run': 'synthetic-contract-fixture', 'source_sha': 'none'})
        scenarios = result['replay_scenarios']
        self.assertEqual(set(scenarios), {'functional+e2e', 'fast', 'full', 'perf-only'})
        self.assertEqual(scenarios['functional+e2e']['parallel_test_wall_lower_bound'], 3)
        self.assertEqual(scenarios['fast']['parallel_test_wall_lower_bound'], 4)
        self.assertEqual(scenarios['full']['parallel_test_wall_lower_bound'], 20)
        self.assertEqual(scenarios['perf-only']['parallel_test_wall_lower_bound'], 20)
        self.assertTrue(result['replay_estimate'])
        self.assertTrue(result['missing_data'])
        self.assertEqual(result['junit_runs'][0]['wall_seconds'], 30)

    def test_python_unittest_wrapper_records_real_cases(self):
        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / 'python.xml'
            result = subprocess.run([sys.executable, str(ROOT / 'scripts/test-class-python.py'),
                                     'test-pr-lines.py', str(junit)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            plan = tc.resolve(['test:functional'])
            metrics = tc.report(plan, [junit])
            self.assertGreater(metrics['classes']['functional']['passed'], 0)
            self.assertEqual(metrics['classes']['functional']['failed'], 0)


class TaskGateConfig(unittest.TestCase):
    def test_policy_checks_review_settings_in_both_catalogs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            for relative in ('.af/task-catalog.toml',
                             'fixtures/issue-workflows/replacement-catalog.toml'):
                path = root / relative
                original = path.read_text()
                for old, new, diagnostic in (
                    ('"gate" = "major"', '"gate" = "invalid"', r'review\.gate'),
                    ('"gate" = "major"', '"gate" = []', r'review\.gate'),
                    ('"bugs" = "advisory"', '"bugs" = "optional"', r'review\.reviewers\.bugs'),
                    ('"bugs" = "advisory"', '"bugs" = true', r'review\.reviewers\.bugs'),
                    ('"bugs" = "advisory"', '"source" = "advisory"', r'review\.reviewers name'),
                    ('"max_rounds" = 2', '"max_rounds" = 17', 'review settings'),
                    ('"clean_rounds" = 1', '"clean_rounds" = true', r'review\.clean_rounds'),
                    ('"generation" = 2', '"extra" = 2', 'unknown member "extra"'),
                    ('"generation" = 2', '"generation" = 2.0', 'review settings'),
                ):
                    with self.subTest(catalog=relative, replacement=new):
                        self.assertIn(old, original)
                        path.write_text(original.replace(old, new, 1))
                        with self.assertRaisesRegex(ValueError, diagnostic) as failed:
                            tc.audit_task_policy(root)
                        self.assertIn(path.name, str(failed.exception))
                for gate in ('minor', 'major', 'blocker'):
                    path.write_text(original.replace('"gate" = "major"', f'"gate" = "{gate}"')
                                    .replace('"bugs" = "advisory"', '"bugs" = "required"'))
                    tc.audit_task_policy(root)
                path.write_text(original)

    def test_policy_checks_closed_catalog_shape_in_both_copies(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            for relative in ('.af/task-catalog.toml',
                             'fixtures/issue-workflows/replacement-catalog.toml'):
                path = root / relative
                original = path.read_text()
                for old, new, diagnostic in (
                    ('"no_match" = "refuse"', '"unexpected" = true', 'unknown member'),
                    ('"no_match" = "refuse"', '', 'unexpected catalog fields'),
                    ('["packages"."backlog/triage"]', '["packages"."bad package"]', 'invalid member name'),
                    ('["packages"."backlog/triage"]', '["packages"."backlog//triage"]',
                     'invalid native package name'),
                    ('"digest" = "sha256:', '"digest" = "sha999:', 'packages.backlog/triage.digest'),
                    ('"distinct_models" = true', '"unknown" = true', 'missing distinct_models'),
                    ('"command_workers_by_package" = true', '"command_workers_by_package" = 1',
                     'independence.command_workers_by_package'),
                    ('["kinds"]', '["kinds"', 'Expected'),
                    ('"triage" = "backlog/triage-kind"', '"triage" = "backlog/triage"', 'kinds.triage'),
                    ('"tokens" = 32768', '"tokens" = 9007199254740992', 'provider_admission.tokens'),
                    ('"wall_ms" = 45000', '"wall_ms" = true', 'provider_admission.wall_ms'),
                    ('"backlog/triage-author" = "codex-personal"', '"backlog/triage-author" = "../account"',
                     'providers.backlog/triage-author'),
                ):
                    with self.subTest(catalog=relative, replacement=new):
                        self.assertIn(old, original)
                        path.write_text(original.replace(old, new, 1))
                        with self.assertRaisesRegex(ValueError, re.escape(diagnostic)) as failed:
                            tc.audit_task_policy(root)
                        self.assertIn(path.name, str(failed.exception))
                path.write_text(original)

            (root / 'fixtures/issue-workflows/approved-report-policy.toml').unlink()
            with self.assertRaisesRegex(ValueError, r'replacement-catalog.toml: report_policy'):
                tc.audit_task_policy(root)

    def test_policy_parity_allows_operator_bindings_and_refuses_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            # The live and fixture catalogs already bind kimi-implementer differently.
            tc.audit_task_policy(root)
            live = root / '.af/task-catalog.toml'
            original = live.read_text()
            live.write_text(original.replace('"allow_targeted_repairs" = false',
                                             '"allow_targeted_repairs" = true'))
            with self.assertRaisesRegex(ValueError, 'allow_targeted_repairs differs'):
                tc.audit_task_policy(root)
            live.write_text(original.replace('"af.task-catalog/2"', '"af.task-catalog/99"'))
            with self.assertRaisesRegex(ValueError, 'task-catalog.toml.schema'):
                tc.audit_task_policy(root)
            live.write_text(original)
            (root / '.af/code-policy.toml').write_text('schema = "af.code-task-policy/1"\n')
            with self.assertRaisesRegex(ValueError, 'differs from approved-code-policy'):
                tc.audit_task_policy(root)

    def test_policy_refuses_identical_invalid_code_policies(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            paths = [root / '.af/code-policy.toml',
                     root / 'fixtures/issue-workflows/approved-code-policy.toml']
            original = paths[0].read_text()
            for old, new, error in (
                ('check_wall_ms = 5400000', 'check_wall_ms = 5400001', 'check_wall_ms'),
                ('require_container = false', 'require_container = true', 'excluded shape|no value'),
                ('required = true', 'required = false', 'both be required'),
                ('name = "kernel"', 'name = "other"', 'must match its table key'),
                ('offline = true', 'offline = false', 'checks.markdownlint.offline'),
                ('"npm_cache"', '"cargo_target"', 'duplicate|not unique'),
                ('hard_max_bytes = 34359738368', 'hard_max_bytes = 1', 'below warm.max_bytes'),
                ('checks = ["kernel"]', 'checks = ["absent"]', 'must name local checks'),
                ('metric = "elapsed_ms"', 'metric = "absent"', 'unknown measure or metric'),
                ('provenance = "literal"', 'provenance = "untrusted"', 'invalid program or argument'),
            ):
                with self.subTest(replacement=new):
                    self.assertIn(old, original)
                    for path in paths:
                        path.write_text(original.replace(old, new))
                    with self.assertRaisesRegex(ValueError, error):
                        tc.audit_task_policy(root)

    def test_task_gate_presets_and_checked_in_config_invariants(self):
        self.assertIn('task-gate-v1.json', tc.schema_documents())
        # Validate general invariants on the live repo config so operators can reconfigure
        # .config/task-gate.json (for example re-enabling dev-release-tests) without breaking base-check.
        live_plan, live_excluded = tc.task_gate()
        self.assertEqual(live_plan['context'], 'gate')
        self.assertGreaterEqual(len(live_plan['selected']), 1)
        self.assertLessEqual(set(live_excluded), set(tc.release_check_steps()))

        preset = {'schema': 'af.task-gate/1',
                  'labels': ['release:fast', 'no-e2e'],
                  'exclude_release_steps': ['dev-release-tests']}
        plan, excluded = tc.task_gate(value=preset)
        self.assertEqual(plan['context'], 'gate')
        self.assertEqual(plan['selected'], ['functional', 'uix'])
        self.assertEqual(plan['classes']['e2e']['state'], 'NOT RUN')
        self.assertEqual(plan['classes']['perf']['state'], 'NOT RUN')
        self.assertEqual(excluded, ['dev-release-tests'])

        reenabled = {'schema': 'af.task-gate/1',
                     'labels': ['release:fast'],
                     'exclude_release_steps': []}
        plan2, excluded2 = tc.task_gate(value=reenabled)
        self.assertEqual(plan2['selected'], ['functional', 'e2e', 'uix'])
        self.assertEqual(excluded2, [])

    def test_task_gate_schema_and_reader_reject_empty_and_unknown_labels(self):
        schema = tc.read(ROOT / 'schemas/task-gate-v1.json')
        allowed = sorted(tc.KNOWN_LABELS)
        self.assertEqual(schema['properties']['labels']['items'], {'enum': allowed})
        for bad_label in ('', 'noe2e', 'no-e2ee', 'skip-e2e', 'bug', 'fast'):
            with self.subTest(bad_label=bad_label):
                self.assertNotIn(bad_label, allowed)
                with self.assertRaises(ValueError):
                    tc.task_gate(value={'schema': 'af.task-gate/1',
                                        'labels': ['release:fast', bad_label],
                                        'exclude_release_steps': []})
                with self.assertRaises(ValueError):
                    tc.task_gate(value={'schema': 'af.task-gate/1',
                                        'labels': ['release:fast'],
                                        'exclude_release_steps': []},
                                 labels=[bad_label])

    def test_task_gate_overrides_and_refusals(self):
        base = {'schema': 'af.task-gate/1',
                'labels': ['release:fast', 'no-e2e'],
                'exclude_release_steps': ['dev-release-tests']}
        plan, excluded = tc.task_gate(value=base, labels=['release:fast'],
                                      include_steps=['dev-release-tests'],
                                      exclude_steps=['af-pin-tests'])
        self.assertEqual(plan['selected'], ['functional', 'e2e', 'uix'])
        self.assertEqual(excluded, ['af-pin-tests'])
        for bad in (
            {'schema': 'af.task-gate/0', 'labels': ['release:fast'], 'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': [], 'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': [''], 'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': ['release:fast', 'noe2e'],
             'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': ['test:functional', 'test:functional'],
             'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': ['no-functional', 'no-e2e', 'no-uix'],
             'exclude_release_steps': []},
            {'schema': 'af.task-gate/1', 'labels': ['release:fast'],
             'exclude_release_steps': ['unknown-step']},
            {'schema': 'af.task-gate/1', 'labels': ['release:fast'],
             'exclude_release_steps': ['dev-release-tests', 'dev-release-tests']},
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                tc.task_gate(value=bad)
        with self.assertRaises(ValueError):
            tc.task_gate(value=base, exclude_steps=['af-pin-tests'], include_steps=['af-pin-tests'])
        # Valid CLI --label overrides must not mask contradictory or empty configured labels.
        for bad_cfg_labels in (['release:fast', 'release:full'],
                               ['test:functional', 'no-functional'],
                               ['no-functional', 'no-e2e', 'no-uix']):
            with self.subTest(bad_cfg_labels=bad_cfg_labels), self.assertRaises(ValueError):
                tc.task_gate(value={'schema': 'af.task-gate/1',
                                    'labels': bad_cfg_labels,
                                    'exclude_release_steps': []},
                             labels=['test:functional'])
        with tempfile.TemporaryDirectory() as tmp:
            bad_cfg = Path(tmp) / 'bad-gate.json'
            tc.write(bad_cfg, {'schema': 'af.task-gate/1',
                               'labels': ['release:fast', 'release:full'],
                               'exclude_release_steps': []})
            cli = subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'),
                                  'task-gate', '--config', str(bad_cfg),
                                  '--label', 'test:functional'],
                                 capture_output=True, text=True)
            self.assertNotEqual(cli.returncode, 0)

    def test_verify_profiles_and_direct_make_targets_ignore_ambient_exclusions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            shutil.copyfile(ROOT / 'Makefile', root / 'Makefile')
            copy_aflip_sources(root)
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py', 'ci-step.py',
                         'test-class-python.py', 'gate_test_evidence.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            for shell_name in ('verify.sh', 'verify-body.sh'):
                (scripts / shell_name).chmod(0o755)
            shutil.copyfile(ROOT / 'scripts/test-classes.py', scripts / 'real-test-classes.py')
            (root / '.config').mkdir()
            copy_catalog_sources(root)
            copy_task_policy_sources(root)
            shutil.copytree(ROOT / 'scripts/performance/perflab/_vendor',
                            scripts / 'performance/perflab/_vendor')
            tc.write(root / '.config/test-quarantine.json', EMPTY_QUARANTINE)
            tc.write(root / '.config/task-gate.json', {
                'schema': 'af.task-gate/1',
                'labels': ['release:fast', 'no-e2e'],
                'exclude_release_steps': ['dev-release-tests'],
            })
            for name in ('json_subset.py', 'values.py'):
                shutil.copyfile(ROOT / 'scripts/performance/perflab' / name,
                                scripts / 'performance/perflab' / name)
            for name in tc.schema_documents():
                shutil.copyfile(ROOT / 'schemas' / name, root / 'schemas' / name)
            for source in (ROOT / 'crates').glob('*/tests/it/main.rs'):
                destination = root / source.relative_to(ROOT)
                destination.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(source, destination)
            workflow = root / '.github/workflows/validate.yml'
            workflow.parent.mkdir(parents=True)
            shutil.copyfile(ROOT / '.github/workflows/validate.yml', workflow)
            sample = ('import unittest\nclass Case(unittest.TestCase):\n'
                      '    def test_recorded(self): self.assertTrue(True)\nunittest.main()\n')
            unittest_wrapped = {'test-contract-inventory.py', 'test-release-contract.py',
                                'test-dev-release.py', 'test-release-resolve.py',
                                'test-changelog-notes.py', 'test-test-quarantine.py',
                                'test-af-pin.py', 'test-gate-owner.py', 'test-test-classes.py'}
            payloads = ({p.name for p in (ROOT / 'scripts').glob('test-*.py')}
                        | {'contract-inventory.py', 'performance/schemas.py',
                           'performance/cli.py', 'nextest-gate.py', 'changelog-notes.py',
                           'af-pin.py', 'release-contract.py'}) - {'test-class-python.py',
                                                                   'test-classes.py'}
            for name in sorted(payloads):
                path = scripts / name
                path.parent.mkdir(exist_ok=True)
                if name == 'test-test-classes.py':
                    path.write_text(
                        'import unittest\nclass TaskGateConfig(unittest.TestCase):\n'
                        '    def test_task_gate_presets_and_checked_in_config_invariants(self): pass\n'
                        '    def test_task_gate_schema_and_reader_reject_empty_and_unknown_labels(self): pass\n'
                        'if __name__ == "__main__": unittest.main()\n')
                else:
                    path.write_text(sample if name in unittest_wrapped else 'pass\n')
            (scripts / 'contract-inventory.py').write_text(
                'import os\nraise SystemExit(97 if os.getenv("FAIL_INVENTORY") else 0)\n')
            (scripts / 'test-classes.py').write_text(
                'import json, pathlib, subprocess, sys\n'
                'cmd = sys.argv[1]\n'
                'if cmd in ("plan", "task-gate", "non-rust-only", "policy", "audit"):\n'
                '    raise SystemExit(subprocess.call([sys.executable, "scripts/real-test-classes.py", *sys.argv[1:]]))\n'
                'if cmd == "execute":\n'
                '    plan = json.loads(pathlib.Path(sys.argv[sys.argv.index("--plan") + 1]).read_text())\n'
                '    for kind in plan["selected"]:\n'
                '        subprocess.run([sys.executable, "scripts/ci-step.py", "--stage",\n'
                '                        "tests", "class-" + kind, sys.executable, "-c", "pass"],\n'
                '                       check=True)\n')
            tools = root / 'bin'
            tools.mkdir()
            (tools / 'python3').symlink_to(sys.executable)
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\nimport os, sys\n'
                             'sys.exit(96 if sys.argv[1] == "fmt" and os.getenv("FAIL_FMT") else 0)\n')
            cargo.chmod(0o755)
            hostile_skip = root / 'hostile-skip.txt'
            hostile_skip.write_text('dev-release-tests\naf-pin\n')
            explicit_plan = root / 'explicit-plan.json'
            tc.write(explicit_plan, tc.resolve(['test:functional']))
            base_env = {k: v for k, v in os.environ.items()
                        if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST', 'MAKE', 'TEST_'))}
            base_env.update(PATH=str(tools) + os.pathsep + base_env['PATH'],
                            AF_GATE_TARGET_DIR=str(root / 'output'), **devrec_env())
            hostile_flags = ('_ACTIVE_SKIP_RELEASE_STEPS=dev-release-tests '
                             'AF_GATE_SKIP_RELEASE_STEPS=dev-release-tests')
            commands = (
                (['bash', str(scripts / 'verify.sh'), '--profile', 'full'],
                 True, True, []),
                (['bash', str(scripts / 'verify.sh'), '--profile', 'fast'],
                 True, True, ['class-functional', 'class-e2e', 'class-uix']),
                (['bash', str(scripts / 'verify.sh'), '--profile', 'task'],
                 False, True, ['class-functional', 'class-uix']),
                (['make', 'check'], True, True, []),
                (['make', 'base-check'], True, True, []),
                (['make', 'release-check'], True, True, []),
                (['make', 'check-fast'], True, True, ['class-functional', 'class-e2e', 'class-uix']),
                (['make', 'check-full'], True, True,
                 ['class-functional', 'class-e2e', 'class-uix', 'class-perf']),
                (['make', 'check-classes', f'TEST_PLAN={explicit_plan}'],
                 True, True, ['class-functional']),
            )
            for cmd, want_dev_release, want_af_pin, want_classes in commands:
                with self.subTest(cmd=cmd):
                    report = root / 'check.jsonl'
                    metrics = root / 'metrics.jsonl'
                    report.unlink(missing_ok=True)
                    metrics.unlink(missing_ok=True)
                    env = dict(base_env, AF_CHECK_REPORT=str(report), AF_CI_METRICS=str(metrics),
                               AF_GATE_SKIP_RELEASE_STEPS='dev-release-tests',
                               _ACTIVE_SKIP_RELEASE_STEPS='dev-release-tests',
                               AF_TASK_GATE_SKIP_STEPS_FILE=str(hostile_skip),
                               MAKEFLAGS=hostile_flags, GNUMAKEFLAGS=hostile_flags,
                               MFLAGS=hostile_flags, MAKEOVERRIDES=hostile_flags)
                    result = subprocess.run(cmd, cwd=root, env=env, capture_output=True,
                                            text=True, timeout=20)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    records = [json.loads(line) for line in report.read_text().splitlines()
                               if 'stage' in json.loads(line)]
                    release_labels = [r['label'] for r in records if r['stage'] == 'release']
                    self.assertEqual('dev-release-tests' in release_labels, want_dev_release)
                    self.assertEqual('af-pin' in release_labels, want_af_pin)
                    if want_classes:
                        class_labels = [r['label'] for r in records
                                        if r['stage'] == 'tests' and r['label'].startswith('class-')]
                        self.assertEqual(class_labels, want_classes)
                    if cmd[-2:] == ['--profile', 'task']:
                        labels = [r['label'] for r in records]
                        self.assertEqual(labels[:5], [
                            'fmt', 'test-catalog', 'task-policy', 'contract-inventory', 'test-build'])
                        self.assertEqual(labels.count('contract-inventory'), 1)
                        self.assertEqual(labels.count('test-catalog'), 1)
                        evidence = [json.loads(line.removeprefix('test evidence '))
                                    for line in result.stdout.splitlines() if line.startswith('test evidence ')]
                        self.assertTrue(any(row['counts'] == dict(passed=1, failed=0, skipped=0)
                                            for row in evidence))

            task = ['bash', str(scripts / 'verify.sh'), '--profile', 'task']
            snapshot = 'sha256:' + 'a' * 64
            config_scope = dict(AF_CHECK_SOURCE_SNAPSHOT=snapshot,
                                AF_CHECK_TASK_GATE_WHITESPACE_ONLY='1',
                                AF_CHECK_CHANGED_FILES_LIST='.config/task-gate.json')

            def run_task(overrides=(), **settings):
                report.unlink(missing_ok=True)
                result = subprocess.run(task + list(overrides), cwd=root, env=dict(
                    base_env, AF_CHECK_REPORT=str(report), **settings), capture_output=True,
                    text=True, timeout=20)
                return result, [json.loads(line)['label'] for line in report.read_text().splitlines()
                                if 'label' in json.loads(line)]

            # Fresh invocations revalidate even after success under the same shared Cargo target.
            failed, labels = run_task(FAIL_FMT='1')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(labels, ['fmt'])
            failed, labels = run_task(FAIL_INVENTORY='1')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(labels, ['fmt', 'test-catalog', 'task-policy', 'contract-inventory'])
            for relative in ('.af/task-catalog.toml',
                             'fixtures/issue-workflows/replacement-catalog.toml'):
                catalog = root / relative
                original = catalog.read_text()
                author = '"backlog/triage-author"'
                child = '"issue-internal/review"'
                alias = 'Codex_local-2'.ljust(128, 'X')

                def without_pin(name):
                    updated, count = re.subn(
                        rf'(?m)^\["packages"\.{re.escape(name)}\]\n[^\[]*', '', original)
                    self.assertEqual(count, 1)
                    return updated

                cases = (
                    ('"gate" = "major"', '"gate" = "invalid"', 'review.gate'),
                    ('"version" = "1.0.1"', '"version" = "1.0"', 'packages.backlog/triage.version'),
                    ('"version" = "1.0.1"', '"version" = "9.0.0"', 'disagrees with its pin'),
                    ('".af/task-packages/backlog/triage"', '"../outside"', 'packages.backlog/triage.path'),
                    ('"triage" = "backlog/triage-kind"', '"triage" = "absent"', 'kinds.triage'),
                    ('"tokens" = 32768', '"tokens" = 0', 'provider_admission.tokens'),
                    ('"backlog/triage-author" = "codex-personal"', '"absent" = "codex-personal"',
                     'providers: expected bindings'),
                    ('"codex-personal"', f'"{alias}X"', 'invalid Provider alias'),
                    ('"codex-personal"', '"_codex-local"', 'invalid Provider alias'),
                )
                invalid_catalogs = []
                for old, new, diagnostic in cases:
                    self.assertIn(old, original)
                    invalid_catalogs.append((new, original.replace(old, new, 1), diagnostic))
                invalid_catalogs.extend((
                    ('missing worker and provider', without_pin(author).replace(
                        f'{author} = "codex-personal"\n', '', 1),
                     "Pipeline backlog/triage slot author: expected pinned Worker 'backlog/triage-author'"),
                    ('missing child pipeline', without_pin(child),
                     "expected pinned child Pipeline 'issue-internal/review'"),
                ))
                triage = catalog.parent / 'task-packages/backlog/triage/pipeline.toml'
                caller = catalog.parent / 'task-packages/impl/default-codex/pipeline.toml'
                invalid_manifests = (
                    (triage, f'worker = {author}', 'worker = "backlog/triage-kind"',
                     "expected pinned Worker 'backlog/triage-kind'"),
                    (caller, f'"pipeline" = {child}', f'"pipeline" = {author}',
                     "expected pinned child Pipeline 'backlog/triage-author'"),
                )

                def assert_rejected(diagnostic):
                    failed, labels = run_task()
                    self.assertNotEqual(failed.returncode, 0)
                    self.assertIn(catalog.name, failed.stderr)
                    self.assertIn(diagnostic, failed.stderr)
                    self.assertEqual(labels, ['fmt', 'test-catalog', 'task-policy'])
                    report.unlink()
                    failed = subprocess.run(['make', 'check-config'], cwd=root,
                                            env=dict(base_env, AF_CHECK_REPORT=str(report)),
                                            capture_output=True, text=True, timeout=20)
                    self.assertNotEqual(failed.returncode, 0)
                    self.assertIn(catalog.name, failed.stderr)
                    self.assertIn(diagnostic, failed.stderr)
                    self.assertEqual([json.loads(line)['label']
                                      for line in report.read_text().splitlines()],
                                     ['task-policy'])

                for case, text, diagnostic in invalid_catalogs:
                    with self.subTest(catalog=relative, case=case):
                        catalog.write_text(text)
                        assert_rejected(diagnostic)
                catalog.write_text(original)
                for manifest, old, new, diagnostic in invalid_manifests:
                    with self.subTest(catalog=relative, replacement=new):
                        contents = manifest.read_text()
                        self.assertIn(old, contents)
                        # copytree preserves modes from the sealed source on this private copy.
                        manifest.chmod(manifest.stat().st_mode | stat.S_IWUSR)
                        manifest.write_text(contents.replace(old, new, 1))
                        try:
                            assert_rejected(diagnostic)
                        finally:
                            manifest.write_text(contents)

                # The real fixtures include forward references and empty lists. An operator
                # can bind a different alias at the native length limit in each catalog.
                catalog.write_text(original.replace('"codex-personal"', f'"{alias}"', 1))
                result, labels = run_task()
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn('test-build', labels)
                result = subprocess.run(['make', 'check-config'], cwd=root, env=base_env,
                                        capture_output=True, text=True, timeout=20)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                catalog.write_text(original)
            for scope, overrides in (
                (config_scope, ()),
                ({'AF_CHECK_CHANGED_FILES_LIST': 'docs/ordinary.md'}, ()),
                (dict(config_scope, AF_CHECK_CHANGED_FILES_LIST='.config/task-gate.json\nCargo.toml'), ()),
                (dict(config_scope, AF_CHECK_SOURCE_SNAPSHOT=''), ()),
                (dict(config_scope, AF_CHECK_TASK_GATE_WHITESPACE_ONLY=''), ()),
                (config_scope, ('--label', 'test:functional')),
            ):
                with self.subTest(scope=scope, overrides=overrides):
                    result, labels = run_task(overrides, **scope)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    skipped = (scope == config_scope and not overrides
                               or scope.get('AF_CHECK_CHANGED_FILES_LIST') == 'docs/ordinary.md')
                    self.assertEqual('rust-build-not-run' in labels, skipped)
                    self.assertEqual('fmt' in labels, not skipped)
                    self.assertEqual('test-build' in labels, not skipped)
                    self.assertEqual(labels.count('contract-inventory'), 1)

            tc.write(root / '.config/task-gate.json', {
                'schema': 'af.task-gate/1', 'labels': ['invalid'], 'exclude_release_steps': [],
            })
            failed, labels = run_task()
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(labels, ['fmt', 'test-catalog'])

    def test_task_gate_check_omits_excluded_step_without_faking_pass_receipt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            scripts = root / 'scripts'
            scripts.mkdir()
            shutil.copyfile(ROOT / 'Makefile', root / 'Makefile')
            copy_aflip_sources(root)
            for name in ('ci-step.py', 'test-class-python.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            sample = ('import unittest\nclass Case(unittest.TestCase):\n'
                      '    def test_recorded(self): self.assertTrue(True)\nunittest.main()\n')
            for name in ('test-release-resolve.py', 'test-af-pin.py',
                         'test-changelog-notes.py', 'test-test-quarantine.py',
                         'test-release-contract.py', 'test-contract-inventory.py',
                         'test-gate-owner.py', 'test-test-classes.py'):
                (scripts / name).write_text(sample)
            # Fail loudly if dev-release-tests is actually executed when excluded.
            (scripts / 'test-dev-release.py').write_text('raise SystemExit(99)\n')
            for name in ('changelog-notes.py', 'af-pin.py', 'release-contract.py',
                         'test-performance.py', 'contract-inventory.py', 'test-classes.py'):
                (scripts / name).write_text('pass\n')
            (scripts / 'performance').mkdir()
            (scripts / 'performance/cli.py').write_text('pass\n')
            tools = root / 'bin'
            tools.mkdir()
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\nimport sys\nsys.exit(0)\n')
            cargo.chmod(0o755)
            skip_file = root / 'skip steps.txt'
            skip_file.write_text('dev-release-tests\n')
            metrics = root / 'metrics.jsonl'
            env = {k: v for k, v in os.environ.items()
                   if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST', 'MAKE', 'TEST_'))}
            env.update(PATH=str(tools) + os.pathsep + env['PATH'],
                       AF_CI_METRICS=str(metrics),
                       AF_TASK_GATE_SKIP_STEPS_FILE=str(skip_file))
            result = subprocess.run(['make', 'task-gate-check', 'TEST_PLAN=unused'],
                                    cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('release/dev-release-tests: NOT RUN', result.stdout)
            labels = [json.loads(line)['label'] for line in metrics.read_text().splitlines()]
            self.assertNotIn('dev-release-tests', labels)
            self.assertIn('aflip-registry', labels)
            self.assertIn('aflip-registry-tests', labels)
            # Direct release-check and base-check must still run dev-release-tests even with the file set.
            for direct in ('release-check', 'base-check'):
                failed = subprocess.run(['make', direct], cwd=root, env=env,
                                        capture_output=True, text=True)
                self.assertNotEqual(failed.returncode, 0)
            # Combining task-gate-check with full/fast/base goals is refused before any target runs.
            for combined in (['make', 'task-gate-check', 'check'],
                             ['make', 'check', 'task-gate-check'],
                             ['make', 'task-gate-check', 'base-check'],
                             ['make', 'task-gate-check', 'check-fast']):
                refused = subprocess.run(combined, cwd=root, env=env,
                                         capture_output=True, text=True)
                self.assertEqual(refused.returncode, 2)
                self.assertIn('task-gate-check may only be combined with test-build',
                              refused.stderr)
            missing_env = dict(env, AF_TASK_GATE_SKIP_STEPS_FILE=str(root / 'missing.txt'))
            missing = subprocess.run(['make', 'task-gate-check', 'TEST_PLAN=unused'],
                                     cwd=root, env=missing_env, capture_output=True, text=True)
            self.assertEqual(missing.returncode, 2)
            self.assertIn('missing AF_TASK_GATE_SKIP_STEPS_FILE', missing.stderr)

    def test_non_rust_only_diff_classifier_is_fail_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            changed = Path(directory) / 'changed-files.txt'
            changed.write_text(
                'changelog.d/local-task-gate-non-rust-skip.md\n.markdownlint-cli2.jsonc\n',
                encoding='utf-8',
            )
            self.assertTrue(tc.non_rust_only_diff(changed))
            for rust_or_unknown in (
                'crates/af/src/main.rs',
                'Cargo.toml',
                'scripts/vendor/devrec/src/main.rs',
                'scripts/performance/perflab/af_wire_versions.tsv',
                'scripts/project-backlog-github.py',
                'scripts/backlog-open-issues.py',
                'scripts/project-backlog-jira.py',
                'scripts/backlog-check-triage.py',
                'scripts/telemetry-overhead.py',
                'scripts/telemetry-invocation-cost.py',
                'scripts/ci-health-github.py',
                'docs/agents.md',
                'docs/tasks.md',
                'docs/README.md',
                'docs/50%25-off.md',
                'docs/50%-off.md',
                'docs/bad%FF.md',
                'docs/a%2F..%2Fescape.md',
                'docs/design/afl-v1/scenarios/af-dev-issue.afl',
                'schemas/doctor-v3.json',
                'Makefile',
                '../escape.py',
                '',
            ):
                changed.write_text((rust_or_unknown + '\n') if rust_or_unknown else '', encoding='utf-8')
                self.assertFalse(tc.non_rust_only_diff(changed), rust_or_unknown)
            self.assertFalse(tc.non_rust_only_diff(Path(directory) / 'missing.txt'))
            self.assertFalse(tc.non_rust_only_diff(None))
            key = 'AF_TEST_CHANGED_FILES_LIST_UNIT'
            old = os.environ.get(key)
            try:
                os.environ[key] = 'changelog.d/local-task-gate-non-rust-skip.md\n.markdownlint-cli2.jsonc'
                self.assertTrue(tc.non_rust_only_diff_env(key))
                os.environ[key] = 'changelog.d/local-task-gate-non-rust-skip.md\ncrates/af/src/main.rs'
                self.assertFalse(tc.non_rust_only_diff_env(key))
                os.environ[key] = ''
                self.assertFalse(tc.non_rust_only_diff_env(key))
                os.environ.pop(key, None)
                self.assertFalse(tc.non_rust_only_diff_env(key))
            finally:
                if old is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = old
            self.assertIn('test-backlog-check-triage.py', tc.RUST_BINARY_DEPENDENT_SCRIPTS)
            self.assertIn('test-durability-report-collection-quorum.py', tc.RUST_BINARY_DEPENDENT_SCRIPTS)
            self.assertNotIn('test-adr.py', tc.RUST_BINARY_DEPENDENT_SCRIPTS)


class JUnitIsolation(unittest.TestCase):
    def _sample_inventory(self):
        return [
            {'binary': 'af::it', 'test': 'cli_surface::alpha', 'class': 'uix',
             'ignored': False, 'ignored_policy': None},
            {'binary': 'af::it', 'test': 'cli_surface::beta', 'class': 'uix',
             'ignored': False, 'ignored_policy': None},
            {'binary': 'af::it', 'test': 'cli_surface::ignored_one', 'class': 'uix',
             'ignored': True, 'ignored_policy': 'manual-measurement'},
            {'binary': 'af::it', 'test': 'project::other', 'class': 'e2e',
             'ignored': False, 'ignored_policy': None},
        ]

    def _write_junit(self, path, cases, skipped=()):
        path.parent.mkdir(parents=True, exist_ok=True)
        body = []
        for binary, name, failed in cases:
            if failed:
                body.append(f'<testcase classname="{binary}" name="{name}" time="0.1"><failure/></testcase>')
            else:
                body.append(f'<testcase classname="{binary}" name="{name}" time="0.1"/>')
        for binary, name in skipped:
            body.append(f'<testcase classname="{binary}" name="{name}" time="0.0"><skipped/></testcase>')
        total = len(cases) + len(skipped)
        failures = sum(1 for _, _, failed in cases if failed)
        path.write_text(
            f'<testsuites tests="{total}" failures="{failures}" skipped="{len(skipped)}" time="0.2">'
            f'<testsuite name="af::it">{"".join(body)}</testsuite></testsuites>\n',
            encoding='utf-8',
        )

    def test_authoritative_junit_excludes_nested_fixtures_and_first_failure_diagnostics(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='a' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            # Place the evidence root underneath ancestor directories literally named
            # `diagnostics` and `nested-fixtures` to prove classification is strictly relative
            # to the evidence root and never rejects ordinary paths by unrelated ancestors.
            out = Path(tmp) / 'diagnostics' / 'nested-fixtures' / 'out'
            rust_xml = out / 'rust.xml'
            nested_xml = out / 'nested-fixtures' / 'run-1' / 'store' / 'ci' / 'junit.xml'
            nested_top = out / 'nested-fixtures' / 'deliberate-failure.xml'
            diag_xml = out / 'diagnostics' / 'first-failure' / 'junit.xml'
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ], skipped=[('af::it', 'cli_surface::ignored_one')])
            self._write_junit(nested_xml, [('af::it', 'synthetic::nested_fail', True)])
            self._write_junit(nested_top, [('af::it', 'synthetic::nested_top_fail', True)])
            self._write_junit(diag_xml, [('af::it', 'cli_surface::alpha', True)])

            self.assertFalse(tc.is_isolated_junit_path(rust_xml, out))
            self.assertFalse(tc.is_isolated_junit_path(rust_xml))
            authoritative = tc.authoritative_junit_paths(out)
            self.assertEqual(authoritative, [rust_xml])
            result = tc.report(plan, authoritative, inventory=inventory, evidence_root=out)
            self.assertEqual(result['classes']['uix']['passed'], 2)
            self.assertEqual(result['classes']['uix']['failed'], 0)
            self.assertEqual(result['missing_data'], [])
            # Calling report() and verify_junit_inventory_parity() with no explicit root also
            # succeeds even when ancestors contain `diagnostics` and `nested-fixtures`.
            result_no_root = tc.report(plan, authoritative, inventory=inventory)
            self.assertEqual(result_no_root['classes']['uix']['passed'], 2)
            self.assertEqual(
                tc.verify_junit_inventory_parity(authoritative, inventory, 'uix'),
                {('af::it', 'cli_surface::alpha'), ('af::it', 'cli_surface::beta')},
            )

            for isolated in (nested_xml, nested_top, diag_xml):
                with self.subTest(isolated=str(isolated)):
                    self.assertTrue(tc.is_isolated_junit_path(isolated, out))
                    self.assertTrue(tc.is_isolated_junit_path(isolated))
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.report(plan, [isolated], inventory=inventory)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.report(plan, [rust_xml, isolated], inventory=inventory)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.report(plan, [rust_xml, isolated], inventory=inventory, evidence_root=out)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_inventory_parity([isolated], inventory, 'uix')
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_inventory_parity([rust_xml, isolated], inventory, 'uix', out=out)

            # Multiple paths all under nested-fixtures/ also fail closed without an explicit root.
            with self.assertRaisesRegex(ValueError, 'isolated'):
                tc.report(plan, [nested_top, nested_xml], inventory=inventory)

            # Symlinks escaping out of or pointing into isolated dirs fail closed.
            sym_into_nested = out / 'sneaky.xml'
            os.symlink(nested_top, sym_into_nested)
            self.assertTrue(tc.is_isolated_junit_path(sym_into_nested, out))
            self.assertEqual(tc.authoritative_junit_paths(out), [rust_xml])
            sym_escape = out / 'nested-fixtures' / 'escape.xml'
            os.symlink(rust_xml, sym_escape)
            self.assertTrue(tc.is_isolated_junit_path(sym_escape, out))

    def test_run_class_preserves_three_arg_call_isolates_nested_fixture_and_report_cli_verifies_sidecar(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='d' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'diagnostics' / 'out'
            nextest_run = root / 'nextest-run'
            tools = root / 'fake-tools'
            tools.mkdir(parents=True)
            # Fake `cargo` used by the nested synthetic fixture invocation of nextest-gate.py.
            cargo = tools / 'cargo'
            cargo.write_text('\n'.join([
                f'#!{sys.executable}',
                'import pathlib, sys',
                'cfg = next(a.removeprefix("af-gate:") for a in sys.argv[1:] if a.startswith("af-gate:"))',
                'junit = pathlib.Path(cfg).parent / "store" / "ci" / "junit.xml"',
                'junit.parent.mkdir(parents=True, exist_ok=True)',
                'junit.write_text(\'<testsuites tests="1" failures="1" time="0.1"><testsuite name="af::it">'
                '<testcase classname="af::it" name="synthetic::deliberate_nested_failure" time="0.1"><failure/></testcase>'
                '</testsuite></testsuites>\\n\', encoding="utf-8")',
                'sys.exit(100)',
                '',
            ]), encoding='utf-8')
            cargo.chmod(0o755)

            seen_env = {}
            nested_invoked = []
            # Exact 3-argument signature matching `crates/af/tests/it/task_gate.rs` stub.
            def three_arg_call(command, label, stage='tests'):
                seen_env[label] = (
                    os.environ.get('AF_GATE_OUTER_ACTIVE'),
                    os.environ.get('AF_NESTED_FIXTURE_JUNIT_DIR'),
                    os.environ.get('AF_GATE_DIAGNOSTICS_DIR'),
                )
                if label == 'class-build':
                    tc.write(out / 'nextest-list.json', {})
                elif label == 'gate-owner':
                    # Invoke the real `scripts/nextest-gate.py` inside the outer class script env;
                    # it must isolate its deliberate-failure JUnit into `out/nested-fixtures/`.
                    nested_env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ['PATH'])
                    res = subprocess.run(
                        [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--profile', 'ci'],
                        cwd=root, env=nested_env, capture_output=True, text=True, timeout=20,
                    )
                    self.assertEqual(res.returncode, 100, res.stderr)
                    nested_invoked.append(label)
                elif label == 'rust-uix':
                    shared = nextest_run / 'store/ci/junit.xml'
                    self._write_junit(shared, [
                        ('af::it', 'cli_surface::alpha', False),
                        ('af::it', 'cli_surface::beta', False),
                    ], skipped=[('af::it', 'cli_surface::ignored_one')])

            isolated_env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(('AF_', 'GH_', 'GITHUB_'))
            }
            isolated_env.update({
                'AF_GATE_NEXTEST_RUN': str(nextest_run),
                'GITHUB_RUN_ID': '777001',
                'GITHUB_RUN_ATTEMPT': '2',
                'AF_TEST_SHARD_ID': '0',
            })
            before_env = dict(os.environ)
            with mock.patch.dict(os.environ, isolated_env, clear=True), \
                    mock.patch.object(tc, 'audit_source', return_value=None), \
                    mock.patch.object(tc, 'partition', return_value=inventory), \
                    mock.patch.object(tc, 'call', three_arg_call):
                tc.run_class(plan, 'uix', out, 2)
                # Verify `_scoped_env` cleaned up before `mock.patch.dict` restores ambient env.
                self.assertNotIn('AF_GATE_OUTER_ACTIVE', os.environ)
                self.assertNotIn('AF_NESTED_FIXTURE_JUNIT_DIR', os.environ)
                self.assertNotIn('AF_GATE_DIAGNOSTICS_DIR', os.environ)
            self.assertEqual(dict(os.environ), before_env)

            # Scoped env applied to children and cleaned up afterwards.
            self.assertEqual(nested_invoked, ['gate-owner'])
            self.assertEqual(seen_env['gate-owner'][0], '1')
            self.assertEqual(seen_env['gate-owner'][1], str(out / 'nested-fixtures'))
            self.assertIsNone(seen_env['gate-owner'][2])
            self.assertIsNone(seen_env['rust-uix'][0])
            self.assertEqual(seen_env['rust-uix'][1], str(out / 'nested-fixtures'))
            self.assertEqual(seen_env['rust-uix'][2], str(out / 'diagnostics' / 'first-failure' / 'rust-uix'))

            # A real failing nested fixture XML was written under `out/nested-fixtures/`, yet
            # outer `run_class` excluded it, passed parity, and stamped `junit-manifest.json`.
            nested_xmls = list((out / 'nested-fixtures').rglob('junit.xml'))
            self.assertTrue(nested_xmls, 'expected isolated nested fixture JUnit under out/nested-fixtures/')
            self.assertEqual(tc.authoritative_junit_paths(out), [out / 'rust.xml'])
            report_doc = tc.read(out / 'report.json')
            self.assertEqual(report_doc['classes']['uix']['passed'], 2)
            self.assertEqual(report_doc['classes']['uix']['failed'], 0)
            sidecar_doc = tc.read(out / tc.JUNIT_SIDECAR_FILENAME)
            self.assertEqual(sidecar_doc['run_id'], '777001')
            self.assertEqual(sidecar_doc['run_attempt'], '2')

            # Separate-process `scripts/test-classes.py report` (as validate.yml runs it) consumes
            # and verifies `junit-manifest.json` against `--source-run` and JUnit file digests.
            report_out = out / 'cli-report.json'
            cli_cmd = [
                sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                '--plan', str(out / 'plan.json'),
                '--junit', str(out / 'rust.xml'),
                '--inventory', str(out / 'inventory.json'),
                '--source-run', '777001/2',
                '--source-sha', 'd' * 40,
                '--output', str(report_out),
            ]
            ok = subprocess.run(cli_cmd, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

            # Mismatched `--source-run` (both run/attempt and run-only) and malformed values fail closed.
            bad_run = list(cli_cmd)
            bad_run[bad_run.index('777001/2')] = '999999/1'
            res_bad_run = subprocess.run(bad_run, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(res_bad_run.returncode, 0)
            self.assertIn('run_id mismatch', res_bad_run.stderr)

            bad_run_no_slash = list(cli_cmd)
            bad_run_no_slash[bad_run_no_slash.index('777001/2')] = '999999'
            res_no_slash = subprocess.run(bad_run_no_slash, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(res_no_slash.returncode, 0)
            self.assertIn('run_id mismatch', res_no_slash.stderr)

            bad_run_malformed = list(cli_cmd)
            bad_run_malformed[bad_run_malformed.index('777001/2')] = '777001/'
            res_malformed = subprocess.run(bad_run_malformed, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(res_malformed.returncode, 0)
            self.assertIn('invalid --source-run', res_malformed.stderr)

            # Passing only an isolated nested-fixture JUnit path to `report` still fails closed.
            isolated_cli = list(cli_cmd)
            isolated_cli[isolated_cli.index(str(out / 'rust.xml'))] = str(nested_xmls[0])
            res_isolated = subprocess.run(isolated_cli, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(res_isolated.returncode, 0)
            self.assertIn('isolated', res_isolated.stderr)

            # Tampered JUnit XML fails closed against `junit-manifest.json` in the report step.
            (out / 'rust.xml').write_text(
                (out / 'rust.xml').read_text(encoding='utf-8') + '<!-- tampered -->\n',
                encoding='utf-8',
            )
            res_tampered = subprocess.run(cli_cmd, cwd=ROOT, env=isolated_env, capture_output=True, text=True, timeout=20)
            self.assertNotEqual(res_tampered.returncode, 0)
            self.assertIn('digest mismatch', res_tampered.stderr)

    def test_junit_sidecar_manifest_and_exact_inventory_parity(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='b' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / 'out'
            rust_xml = out / 'rust.xml'
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            sidecar = tc.write_junit_sidecar(
                out, plan, 'uix', [rust_xml],
                run_id='424242', run_attempt='2', shard_id='1',
            )
            self.assertEqual(sidecar['schema'], tc.JUNIT_SIDECAR_SCHEMA)
            self.assertEqual(sidecar['run_id'], '424242')
            self.assertEqual(sidecar['run_attempt'], '2')
            self.assertEqual(sidecar['shard_id'], '1')
            self.assertEqual(sidecar['plan_sha256'], tc.canonical_plan_sha256(plan))
            self.assertEqual(sidecar['isolated_dirs'], ['nested-fixtures', 'diagnostics/first-failure'])
            self.assertTrue((out / tc.JUNIT_SIDECAR_FILENAME).is_file())

            observed = tc.verify_junit_inventory_parity(
                [rust_xml], inventory, 'uix', out=out, sidecar=out / tc.JUNIT_SIDECAR_FILENAME,
                expected_plan=plan, expected_run_id='424242', expected_run_attempt='2',
                expected_shard_id='1',
            )
            self.assertEqual(observed, {('af::it', 'cli_surface::alpha'), ('af::it', 'cli_surface::beta')})

            # Mismatched provenance fails closed.
            other_plan = tc.resolve(['test:uix'], context='pr', sha='c' * 40)
            with self.assertRaisesRegex(ValueError, 'plan_sha256'):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out,
                                                 sidecar=sidecar, expected_plan=other_plan)
            with self.assertRaisesRegex(ValueError, 'run_id'):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out,
                                                 sidecar=sidecar, expected_run_id='999')
            with self.assertRaisesRegex(ValueError, 'run_attempt'):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out,
                                                 sidecar=sidecar, expected_run_attempt='3')
            with self.assertRaisesRegex(ValueError, 'shard_id'):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out,
                                                 sidecar=sidecar, expected_shard_id='2')

            # Duplicate JUnit filenames, symlinks, outside-root files, and tampered case counts fail closed.
            with self.assertRaisesRegex(ValueError, 'duplicate JUnit filename'):
                tc.verify_junit_sidecar(sidecar, [rust_xml, rust_xml], out=out)
            outside = Path(tmp) / 'elsewhere' / 'rust.xml'
            outside.parent.mkdir(parents=True, exist_ok=True)
            outside.write_bytes(rust_xml.read_bytes())
            with self.assertRaisesRegex(ValueError, 'outside evidence root'):
                tc.verify_junit_sidecar(sidecar, [outside], out=out)
            symlink_xml = out / 'link.xml'
            os.symlink(rust_xml, symlink_xml)
            with self.assertRaisesRegex(ValueError, 'symlink'):
                tc.verify_junit_sidecar(sidecar, [symlink_xml], out=out)
            symlink_xml.unlink()
            bad_cases_sidecar = dict(sidecar, junit_files=[dict(sidecar['junit_files'][0], cases=99)])
            with self.assertRaisesRegex(ValueError, 'case count mismatch'):
                tc.verify_junit_sidecar(bad_cases_sidecar, [rust_xml], out=out)

            # Tampered JUnit bytes fail digest verification against the sidecar.
            rust_xml.write_text(rust_xml.read_text(encoding='utf-8') + '<!-- tampered -->\n', encoding='utf-8')
            with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out, sidecar=sidecar)

            # Missing testcase fails exact inventory parity.
            self._write_junit(rust_xml, [('af::it', 'cli_surface::alpha', False)])
            with self.assertRaisesRegex(ValueError, 'missing='):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out)

            # Extra testcase fails exact inventory parity.
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
                ('af::it', 'cli_surface::unexpected', False),
            ])
            with self.assertRaisesRegex(ValueError, 'extra='):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out)

            # Duplicate testcase in the same JUnit fails multiplicity check.
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            with self.assertRaisesRegex(ValueError, 'duplicates='):
                tc.verify_junit_inventory_parity([rust_xml], inventory, 'uix', out=out)

    def test_run_class_restores_preexisting_outer_gate_env_without_mutation(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='e' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'inner-out'
            nextest_run = root / 'nextest-run'
            outer_nested = root / 'outer-nested-fixtures'
            outer_diag = root / 'outer-diagnostics'
            seen_env = {}

            def stub_call(command, label, stage='tests'):
                seen_env[label] = (
                    os.environ.get('AF_GATE_OUTER_ACTIVE'),
                    os.environ.get('AF_NESTED_FIXTURE_JUNIT_DIR'),
                    os.environ.get('AF_GATE_DIAGNOSTICS_DIR'),
                )
                if label == 'class-build':
                    tc.write(out / 'nextest-list.json', {})
                elif label == 'rust-uix':
                    shared = nextest_run / 'store/ci/junit.xml'
                    self._write_junit(shared, [
                        ('af::it', 'cli_surface::alpha', False),
                        ('af::it', 'cli_surface::beta', False),
                    ], skipped=[('af::it', 'cli_surface::ignored_one')])

            outer_env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(('AF_', 'GH_', 'GITHUB_'))
            }
            outer_env.update({
                'AF_GATE_OUTER_ACTIVE': '1',
                'AF_NESTED_FIXTURE_JUNIT_DIR': str(outer_nested),
                'AF_GATE_DIAGNOSTICS_DIR': str(outer_diag),
                'AF_GATE_NEXTEST_RUN': str(nextest_run),
                'GITHUB_RUN_ID': '888001',
                'GITHUB_RUN_ATTEMPT': '1',
                'AF_TEST_SHARD_ID': '0',
            })
            before_env = dict(os.environ)
            with mock.patch.dict(os.environ, outer_env, clear=True), \
                    mock.patch.object(tc, 'audit_source', return_value=None), \
                    mock.patch.object(tc, 'partition', return_value=inventory), \
                    mock.patch.object(tc, 'call', stub_call):
                tc.run_class(plan, 'uix', out, 2)
                # Pre-existing outer gate env must be restored intact before patch.dict exits.
                self.assertEqual(os.environ.get('AF_GATE_OUTER_ACTIVE'), '1')
                self.assertEqual(os.environ.get('AF_NESTED_FIXTURE_JUNIT_DIR'), str(outer_nested))
                self.assertEqual(os.environ.get('AF_GATE_DIAGNOSTICS_DIR'), str(outer_diag))

                # Also verify exact restoration when a child call fails.
                def failing_call(command, label, stage='tests'):
                    if label == 'class-build':
                        tc.write(out / 'nextest-list.json', {})
                    elif label == 'rust-uix':
                        raise subprocess.CalledProcessError(100, command)

                with mock.patch.object(tc, 'call', failing_call):
                    with self.assertRaises(subprocess.CalledProcessError):
                        tc.run_class(plan, 'uix', out, 2)
                self.assertEqual(os.environ.get('AF_GATE_OUTER_ACTIVE'), '1')
                self.assertEqual(os.environ.get('AF_NESTED_FIXTURE_JUNIT_DIR'), str(outer_nested))
                self.assertEqual(os.environ.get('AF_GATE_DIAGNOSTICS_DIR'), str(outer_diag))
            self.assertEqual(dict(os.environ), before_env)

            self.assertEqual(seen_env['gate-owner'], ('1', str(out / 'nested-fixtures'), None))
            self.assertEqual(
                seen_env['rust-uix'],
                (None, str(out / 'nested-fixtures'), str(out / 'diagnostics' / 'first-failure' / 'rust-uix')),
            )

    def test_junit_isolation_does_not_pollute_outer_gate_reports_or_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            outer_report = root / 'outer-test-report.jsonl'
            outer_check = root / 'outer-check-report.jsonl'
            outer_summary = root / 'outer-step-summary.md'
            outer_nested = root / 'outer-nested-fixtures'
            outer_diag = root / 'outer-diagnostics'
            env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(('AF_', 'GH_', 'GITHUB_'))
            }
            env.update({
                'AF_GATE_OUTER_ACTIVE': '1',
                'AF_NESTED_FIXTURE_JUNIT_DIR': str(outer_nested),
                'AF_GATE_DIAGNOSTICS_DIR': str(outer_diag),
                'AF_GATE_TEST_REPORT': str(outer_report),
                'AF_CHECK_REPORT': str(outer_check),
                'AF_FOCUSED_TEST_EVIDENCE': '1',
                'GITHUB_STEP_SUMMARY': str(outer_summary),
            })
            res = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / 'scripts/test-test-classes.py'),
                    'JUnitIsolation.test_run_class_preserves_three_arg_call_isolates_nested_fixture_and_report_cli_verifies_sidecar',
                    'JUnitIsolation.test_run_class_restores_preexisting_outer_gate_env_without_mutation',
                ],
                cwd=ROOT, env=env, capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertIn('Ran 2 tests', res.stderr)
            self.assertFalse(outer_report.exists(), 'nested test polluted outer AF_GATE_TEST_REPORT')
            self.assertFalse(outer_check.exists(), 'nested test polluted outer AF_CHECK_REPORT')
            self.assertFalse(outer_summary.exists(), 'nested test polluted outer GITHUB_STEP_SUMMARY')
            self.assertFalse(outer_nested.exists(), 'test leaked nested JUnit into ambient outer dir')
            self.assertFalse(outer_diag.exists(), 'test leaked diagnostics into ambient outer dir')

    def test_run_class_unlinks_symlinked_isolated_dirs_without_touching_external_targets(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='f' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'out'
            out.mkdir()
            nextest_run = root / 'nextest-run'
            outside_nested = root / 'outside-nested'
            outside_diag = root / 'outside-diag'
            outside_plan = root / 'outside-plan.json'
            outside_nested.mkdir()
            outside_diag.mkdir()
            nested_sentinel = outside_nested / 'keep.txt'
            diag_sentinel = outside_diag / 'keep.txt'
            nested_sentinel.write_text('nested-sentinel', encoding='utf-8')
            diag_sentinel.write_text('diag-sentinel', encoding='utf-8')
            outside_plan.write_text('{"sentinel": true}\n', encoding='utf-8')

            (out / 'nested-fixtures').symlink_to(outside_nested)
            (out / 'diagnostics').symlink_to(outside_diag)
            (out / 'plan.json').symlink_to(outside_plan)

            def stub_call(command, label, stage='tests'):
                if label == 'class-build':
                    tc.write(out / 'nextest-list.json', {})
                elif label == 'rust-uix':
                    shared = nextest_run / 'store/ci/junit.xml'
                    self._write_junit(shared, [
                        ('af::it', 'cli_surface::alpha', False),
                        ('af::it', 'cli_surface::beta', False),
                    ], skipped=[('af::it', 'cli_surface::ignored_one')])

            env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(('AF_', 'GH_', 'GITHUB_'))
            }
            env.update({
                'AF_GATE_NEXTEST_RUN': str(nextest_run),
                'GITHUB_RUN_ID': '889001',
                'GITHUB_RUN_ATTEMPT': '1',
                'AF_TEST_SHARD_ID': '0',
            })
            with mock.patch.dict(os.environ, env, clear=True), \
                    mock.patch.object(tc, 'audit_source', return_value=None), \
                    mock.patch.object(tc, 'partition', return_value=inventory), \
                    mock.patch.object(tc, 'call', stub_call):
                tc.run_class(plan, 'uix', out, 2)

            # External targets behind symlinks must never be modified or deleted.
            self.assertEqual(nested_sentinel.read_text(encoding='utf-8'), 'nested-sentinel')
            self.assertEqual(diag_sentinel.read_text(encoding='utf-8'), 'diag-sentinel')
            self.assertEqual(outside_plan.read_text(encoding='utf-8'), '{"sentinel": true}\n')
            # Isolated dirs in `out` must be unlinked/replaced cleanly.
            self.assertTrue((out / 'nested-fixtures').is_dir())
            self.assertFalse((out / 'nested-fixtures').is_symlink())
            self.assertFalse((out / 'diagnostics').exists())
            self.assertFalse((out / 'diagnostics').is_symlink())
            self.assertFalse((out / 'plan.json').is_symlink())
            self.assertTrue((out / 'receipt.json').is_file())

    def test_sidecar_parity_and_report_cli_refuse_symlinks_fail_closed(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='a' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'out'
            out.mkdir()
            rust_xml = out / 'rust.xml'
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            tc.write(out / 'plan.json', plan)

            # write_junit_sidecar atomically replaces a pre-existing symlink without touching its target.
            external_sidecar = root / 'external-sidecar.json'
            external_sidecar.write_text('{"untouched": true}\n', encoding='utf-8')
            sidecar_path = out / tc.JUNIT_SIDECAR_FILENAME
            sidecar_path.symlink_to(external_sidecar)
            tc.write_junit_sidecar(out, plan, 'uix', [rust_xml], run_id='901', run_attempt='1', shard_id='0')
            self.assertEqual(external_sidecar.read_text(encoding='utf-8'), '{"untouched": true}\n')
            self.assertFalse(sidecar_path.is_symlink())
            self.assertTrue(sidecar_path.is_file())

            with self.assertRaisesRegex(ValueError, 'unknown test class'):
                tc.write_junit_sidecar(out, plan, 'unknown', [rust_xml])

            # verify_junit_inventory_parity refuses symlinked JUnit even without a sidecar.
            external_xml = root / 'external.xml'
            self._write_junit(external_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            symlink_xml = out / 'linked.xml'
            symlink_xml.symlink_to(external_xml)
            with self.assertRaisesRegex(ValueError, 'symlink'):
                tc.verify_junit_inventory_parity([symlink_xml], inventory, 'uix', out=out)
            symlink_xml.unlink()

            # verify_junit_sidecar and `report` CLI refuse a symlinked junit-manifest.json
            # both via explicit --sidecar and via auto-discovery.
            valid_copy = root / 'valid-sidecar.json'
            valid_copy.write_bytes(sidecar_path.read_bytes())
            sidecar_path.unlink()
            sidecar_path.symlink_to(valid_copy)
            with self.assertRaisesRegex(ValueError, 'symlink'):
                tc.verify_junit_sidecar(sidecar_path, [rust_xml], out=out, expected_plan=plan)

            for extra_args in (['--sidecar', str(sidecar_path)], []):
                res = subprocess.run(
                    [
                        sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                        '--plan', str(out / 'plan.json'),
                        '--junit', str(rust_xml),
                        '--source-run', '901/1',
                        '--source-sha', 'a' * 40,
                        '--output', str(out / 'report.json'),
                        *extra_args,
                    ],
                    cwd=ROOT, capture_output=True, text=True, timeout=60,
                )
                self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertIn('symlink', res.stderr)

            # rust_run refuses a symlinked shared junit.xml fail-closed.
            nextest_run = root / 'nextest-run'
            shared = nextest_run / 'store/ci/junit.xml'
            shared.parent.mkdir(parents=True, exist_ok=True)
            out2 = root / 'out2'

            def symlink_shared_call(command, label, stage='tests'):
                if label == 'class-build':
                    tc.write(out2 / 'nextest-list.json', {})
                elif label == 'rust-uix':
                    shared.symlink_to(external_xml)

            env = {
                k: v for k, v in os.environ.items()
                if not k.startswith(('AF_', 'GH_', 'GITHUB_'))
            }
            env.update({'AF_GATE_NEXTEST_RUN': str(nextest_run)})
            with mock.patch.dict(os.environ, env, clear=True), \
                    mock.patch.object(tc, 'audit_source', return_value=None), \
                    mock.patch.object(tc, 'partition', return_value=inventory), \
                    mock.patch.object(tc, 'call', symlink_shared_call):
                with self.assertRaisesRegex(ValueError, 'symlink shared JUnit refused'):
                    tc.run_class(plan, 'uix', out2, 2)
            self.assertFalse((out2 / 'receipt.json').exists())

    def test_report_refuses_symlink_and_non_regular_junit_inputs(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='a' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            ev = root / 'ev'
            ev.mkdir()
            outside = root / 'outside'
            outside.mkdir()
            injected = outside / 'injected.xml'
            self._write_junit(injected, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            symlink_xml = ev / 'fake.xml'
            symlink_xml.symlink_to(injected)
            broken_xml = ev / 'broken.xml'
            broken_xml.symlink_to(outside / 'missing.xml')
            dir_xml = ev / 'dir.xml'
            dir_xml.mkdir()

            bad_inputs = [symlink_xml, broken_xml, dir_xml]
            if hasattr(os, 'mkfifo'):
                fifo_xml = ev / 'fifo.xml'
                os.mkfifo(fifo_xml)
                bad_inputs.append(fifo_xml)

            for bad in bad_inputs:
                with self.subTest(bad=bad.name):
                    with self.assertRaisesRegex(ValueError, 'non-regular or symlink'):
                        tc.report(plan, [bad], inventory=inventory, evidence_root=ev)
                    with self.assertRaisesRegex(ValueError, 'non-regular or symlink'):
                        tc.report(plan, [bad], inventory=inventory)

            # Direct aggregate_metrics-style nested evidence path also refuses symlink JUnit.
            base_dir = root / 'validation-base-Linux-1' / 'base-evidence'
            base_dir.mkdir(parents=True)
            base_link = base_dir / 'linked.xml'
            base_link.symlink_to(injected)
            with self.assertRaisesRegex(ValueError, 'non-regular or symlink'):
                tc.report(plan, [base_link], evidence_root=root)

    def test_report_cli_auto_discovery_blocks_symlink_redirect_non_regular_sidecar_and_unrelated_out_sidecar(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='b' * 40)
        other_plan = tc.resolve(['test:uix'], context='pr', sha='c' * 40)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            ev = root / 'ev'
            ev.mkdir()
            reports = root / 'reports'
            reports.mkdir()
            outside = root / 'outside'
            outside.mkdir()

            rust_xml = ev / 'rust.xml'
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            injected = outside / 'injected.xml'
            self._write_junit(injected, [('af::it', 'cli_surface::alpha', False)])
            fake_link = ev / 'fake.xml'
            fake_link.symlink_to(injected)
            tc.write(ev / 'plan.json', plan)
            tc.write_junit_sidecar(ev, plan, 'uix', [rust_xml], run_id='902', run_attempt='1', shard_id='0')

            env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}

            def run_report(junits, output, *, source_run='902/1', replay=False):
                cmd = [
                    sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                    '--plan', str(ev / 'plan.json'),
                    '--source-run', source_run,
                    '--source-sha', 'b' * 40,
                    '--output', str(output),
                ]
                if junits:
                    cmd.extend(['--junit', *[str(p) for p in junits]])
                if replay:
                    cmd.append('--replay')
                return subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, timeout=60)

            # Symlinked JUnit (alone or alongside valid ev/*.xml) with --output in another dir
            # must NOT redirect evidence_root away from ev/ or bypass sidecar/symlink refusal.
            for junits in ([fake_link], [rust_xml, fake_link]):
                res = run_report(junits, reports / 'report.json')
                self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertIn('symlink', res.stderr)

            # Even under --replay (no sidecar check), report() refuses symlinked JUnit inputs.
            res_replay = run_report([fake_link], reports / 'replay.json', replay=True)
            self.assertNotEqual(res_replay.returncode, 0, res_replay.stdout + res_replay.stderr)
            self.assertIn('symlink', res_replay.stderr)

            # Mixing valid ev/rust.xml with an external regular XML still discovers ev/junit-manifest.json
            # and refuses the external file as outside the evidence root.
            res_mixed = run_report([rust_xml, injected], reports / 'mixed.json')
            self.assertNotEqual(res_mixed.returncode, 0, res_mixed.stdout + res_mixed.stderr)
            self.assertIn('outside evidence root', res_mixed.stderr)

            # Writing --output to an ancestor directory of ev/ still discovers ev/junit-manifest.json.
            res_ancestor_ok = run_report([rust_xml], root / 'ancestor-report.json')
            self.assertEqual(res_ancestor_ok.returncode, 0, res_ancestor_ok.stdout + res_ancestor_ok.stderr)
            res_ancestor_bad_run = run_report([rust_xml], root / 'ancestor-bad.json', source_run='999/1')
            self.assertNotEqual(res_ancestor_bad_run.returncode, 0, res_ancestor_bad_run.stdout + res_ancestor_bad_run.stderr)
            self.assertIn('run_id mismatch', res_ancestor_bad_run.stderr)

            # An unrelated junit-manifest.json in out_parent must NOT override a distinct JUnit directory.
            unrelated_xml = reports / 'other.xml'
            self._write_junit(unrelated_xml, [('af::it', 'cli_surface::alpha', False)])
            tc.write_junit_sidecar(reports, other_plan, 'uix', [unrelated_xml], run_id='111', run_attempt='1', shard_id='0')
            res_with_ev_sidecar = run_report([rust_xml], reports / 'distinct-with-sidecar.json')
            self.assertEqual(res_with_ev_sidecar.returncode, 0, res_with_ev_sidecar.stdout + res_with_ev_sidecar.stderr)
            # Also succeeds when ev/ has no sidecar of its own and reports/ has an unrelated sidecar.
            sidecar_bytes = (ev / tc.JUNIT_SIDECAR_FILENAME).read_bytes()
            (ev / tc.JUNIT_SIDECAR_FILENAME).unlink()
            res_no_ev_sidecar = run_report([rust_xml], reports / 'distinct-no-sidecar.json')
            self.assertEqual(res_no_ev_sidecar.returncode, 0, res_no_ev_sidecar.stdout + res_no_ev_sidecar.stderr)

            # Non-regular junit-manifest.json (directory, FIFO, dangling symlink) must fail closed
            # rather than silently skipping sidecar verification.
            sidecar_entry = ev / tc.JUNIT_SIDECAR_FILENAME
            non_regular_cases = ['dir', 'dangling-symlink']
            if hasattr(os, 'mkfifo'):
                non_regular_cases.append('fifo')
            for kind in non_regular_cases:
                with self.subTest(sidecar_kind=kind):
                    if sidecar_entry.is_symlink() or sidecar_entry.exists():
                        if sidecar_entry.is_dir() and not sidecar_entry.is_symlink():
                            shutil.rmtree(sidecar_entry)
                        else:
                            sidecar_entry.unlink()
                    if kind == 'dir':
                        sidecar_entry.mkdir()
                    elif kind == 'fifo':
                        os.mkfifo(sidecar_entry)
                    elif kind == 'dangling-symlink':
                        sidecar_entry.symlink_to(outside / 'missing-manifest.json')
                    for out_target in (ev / 'report.json', reports / 'report.json'):
                        res_bad = run_report([rust_xml], out_target)
                        self.assertNotEqual(res_bad.returncode, 0, res_bad.stdout + res_bad.stderr)
                        self.assertIn('non-regular or symlink JUnit sidecar refused', res_bad.stderr)
                    # Empty --junit with dangling/non-regular sidecar next to --output also fails closed.
                    res_empty = run_report([], ev / 'empty-report.json')
                    self.assertNotEqual(res_empty.returncode, 0, res_empty.stdout + res_empty.stderr)
                    self.assertIn('non-regular or symlink JUnit sidecar refused', res_empty.stderr)
            if sidecar_entry.is_symlink() or sidecar_entry.exists():
                if sidecar_entry.is_dir() and not sidecar_entry.is_symlink():
                    shutil.rmtree(sidecar_entry)
                else:
                    sidecar_entry.unlink()
            sidecar_entry.write_bytes(sidecar_bytes)

    def test_multi_file_infer_evidence_root_traverses_markers_and_rejects_arbitrary_isolated_subdirs(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='c' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            # Keep unrelated ancestor directories literally named `diagnostics` and `nested-fixtures`
            # above `out` to confirm marker traversal still preserves legitimate authoritative paths.
            out = root / 'diagnostics' / 'nested-fixtures' / 'out'
            reports = root / 'reports'
            reports.mkdir()

            rust_a = out / 'rust.xml'
            rust_b = out / 'extra.xml'
            self._write_junit(rust_a, [('af::it', 'cli_surface::alpha', False)])
            self._write_junit(rust_b, [('af::it', 'cli_surface::beta', False)])
            tc.write(out / 'plan.json', plan)
            tc.write_junit_sidecar(out, plan, 'uix', [rust_a, rust_b], run_id='903', run_attempt='1', shard_id='0')

            # Legitimate multi-file authoritative JUnit under `out` still succeeds.
            self.assertEqual(tc._infer_evidence_root([rust_a, rust_b]), out)
            ok = tc.report(plan, [rust_a, rust_b], inventory=inventory)
            self.assertEqual(ok['classes']['uix']['passed'], 2)

            # Arbitrary non-run-*/non-first-failure subdirectories under diagnostics/ and nested-fixtures/
            # must resolve evidence_root back to `out` (not collapse into the isolated subdir).
            diag_rerun_a = out / 'diagnostics' / 'rerun' / 'a.xml'
            diag_rerun_b = out / 'diagnostics' / 'rerun' / 'b.xml'
            nested_custom_a = out / 'nested-fixtures' / 'custom' / 'a.xml'
            nested_custom_b = out / 'nested-fixtures' / 'custom' / 'b.xml'
            nested_with_marker_a = out / 'nested-fixtures' / 'inner-run' / 'a.xml'
            nested_with_marker_b = out / 'nested-fixtures' / 'inner-run' / 'b.xml'
            for path, name in (
                (diag_rerun_a, 'cli_surface::alpha'),
                (diag_rerun_b, 'cli_surface::beta'),
                (nested_custom_a, 'cli_surface::alpha'),
                (nested_custom_b, 'cli_surface::beta'),
                (nested_with_marker_a, 'cli_surface::alpha'),
                (nested_with_marker_b, 'cli_surface::beta'),
            ):
                self._write_junit(path, [('af::it', name, False)])
            # Even if a nested fixture directory wrote its own plan.json, outer `out` still governs.
            tc.write(out / 'nested-fixtures' / 'inner-run' / 'plan.json', plan)

            env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}
            for pair in (
                [diag_rerun_a, diag_rerun_b],
                [nested_custom_a, nested_custom_b],
                [nested_with_marker_a, nested_with_marker_b],
            ):
                with self.subTest(subdir=str(pair[0].parent.relative_to(out))):
                    self.assertEqual(tc._infer_evidence_root(pair), out)
                    self.assertEqual(tc._infer_evidence_root([pair[0]]), out)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.report(plan, pair, inventory=inventory)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_inventory_parity(pair, inventory, 'uix')
                    for out_target in (reports / 'report.json', pair[0].parent / 'report.json'):
                        cli = subprocess.run(
                            [
                                sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                                '--plan', str(out / 'plan.json'),
                                '--junit', str(pair[0]), str(pair[1]),
                                '--source-run', '903/1',
                                '--source-sha', 'c' * 40,
                                '--output', str(out_target),
                            ],
                            cwd=ROOT, env=env, capture_output=True, text=True, timeout=60,
                        )
                        self.assertNotEqual(cli.returncode, 0, cli.stdout + cli.stderr)
                        self.assertIn('isolated', cli.stderr)

    def test_sidecar_and_explicit_root_reject_isolated_directories_fail_closed(self):
        plan = tc.resolve(['test:uix'], context='pr', sha='a' * 40)
        inventory = self._sample_inventory()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            # Keep unrelated `diagnostics`/`nested-fixtures` ancestors above legitimate `out`.
            out = root / 'diagnostics' / 'nested-fixtures' / 'out'
            out.mkdir(parents=True)
            tc.write(out / 'plan.json', plan)
            rust_xml = out / 'rust.xml'
            self._write_junit(rust_xml, [
                ('af::it', 'cli_surface::alpha', False),
                ('af::it', 'cli_surface::beta', False),
            ])
            valid_sidecar = tc.write_junit_sidecar(
                out, plan, 'uix', [rust_xml], run_id='904', run_attempt='1', shard_id='0',
            )
            # Legitimate sidecar under unrelated `diagnostics/nested-fixtures` ancestors still passes.
            tc.verify_junit_sidecar(
                out / tc.JUNIT_SIDECAR_FILENAME, [rust_xml],
                expected_plan=plan, expected_run_id='904', expected_run_attempt='1',
            )

            isolated_dirs = [
                out / 'nested-fixtures',
                out / 'nested-fixtures' / 'run-1' / 'store' / 'ci',
                out / 'diagnostics',
                out / 'diagnostics' / 'first-failure',
                out / 'diagnostics' / 'first-failure' / 'rust-uix',
                out / 'diagnostics' / 'rerun',
                out / 'nested-fixtures' / 'custom',
            ]
            # Also verify symlink alias pointing into an isolated directory is rejected.
            alias_dir = root / 'isolated-alias'
            alias_dir.symlink_to(out / 'nested-fixtures')
            isolated_dirs.append(alias_dir)

            env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}
            for iso_dir in isolated_dirs:
                with self.subTest(iso_dir=str(iso_dir)):
                    if not iso_dir.is_symlink():
                        iso_dir.mkdir(parents=True, exist_ok=True)
                    iso_xml = iso_dir / 'rust.xml'
                    self._write_junit(iso_xml, [
                        ('af::it', 'cli_surface::alpha', False),
                        ('af::it', 'cli_surface::beta', False),
                    ])
                    # write_junit_sidecar refuses isolated out directories.
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.write_junit_sidecar(iso_dir, plan, 'uix', [iso_xml],
                                               run_id='904', run_attempt='1', shard_id='0')

                    # Even with a hand-crafted valid-looking sidecar manifest inside the isolated dir,
                    # verify_junit_sidecar, is_isolated_junit_path, report, and CLI --sidecar all refuse.
                    raw_xml = iso_xml.read_bytes()
                    forged = dict(valid_sidecar, junit_files=[{
                        'path': iso_xml.name,
                        'sha256': hashlib.sha256(raw_xml).hexdigest(),
                        'cases': 2,
                    }])
                    forged_path = iso_dir / tc.JUNIT_SIDECAR_FILENAME
                    tc.write(forged_path, forged)

                    self.assertTrue(tc.is_isolated_junit_path(iso_xml, iso_dir))
                    self.assertEqual(tc._infer_evidence_root([iso_xml], iso_dir), out)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_sidecar(forged_path, [iso_xml], expected_plan=plan,
                                                expected_run_id='904', expected_run_attempt='1')
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_sidecar(forged, [iso_xml], out=iso_dir, expected_plan=plan,
                                                expected_run_id='904', expected_run_attempt='1')
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.report(plan, [iso_xml], inventory=inventory, evidence_root=iso_dir)
                    with self.assertRaisesRegex(ValueError, 'isolated'):
                        tc.verify_junit_inventory_parity([iso_xml], inventory, 'uix', out=iso_dir)

                    cli = subprocess.run(
                        [
                            sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                            '--plan', str(out / 'plan.json'),
                            '--sidecar', str(forged_path),
                            '--junit', str(iso_xml),
                            '--source-run', '904/1',
                            '--source-sha', 'a' * 40,
                            '--output', str(root / 'cli-out.json'),
                        ],
                        cwd=ROOT, env=env, capture_output=True, text=True, timeout=60,
                    )
                    self.assertNotEqual(cli.returncode, 0, cli.stdout + cli.stderr)
                    self.assertIn('isolated', cli.stderr)

    def test_multi_root_report_and_source_run_attempt_fallback(self):
        plan = tc.resolve(['test:functional', 'test:uix'], context='pr', sha='b' * 40)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            # Keep an unrelated `diagnostics` parent to prove per-root verification avoids
            # false positives across multi-class directories.
            base = root / 'diagnostics' / 'classes'
            func_dir = base / 'functional'
            uix_dir = base / 'uix'
            shard0_dir = base / 'uix-shard-0'
            shard1_dir = base / 'uix-shard-1'
            outside_dir = root / 'unverified'
            for directory in (func_dir, uix_dir, shard0_dir, shard1_dir, outside_dir):
                directory.mkdir(parents=True)
            plan_path = root / 'plans' / 'plan.json'
            tc.write(plan_path, plan)

            func_xml = func_dir / 'rust.xml'
            uix_xml = uix_dir / 'rust.xml'
            shard0_xml = shard0_dir / 'rust.xml'
            shard1_xml = shard1_dir / 'rust.xml'
            outside_xml = outside_dir / 'extra.xml'
            self._write_junit(func_xml, [('af-contracts', 'smoke::alpha', False)])
            self._write_junit(uix_xml, [('af::it', 'cli_surface::beta', False)])
            self._write_junit(shard0_xml, [('af::it', 'cli_surface::alpha', False)])
            self._write_junit(shard1_xml, [('af::it', 'cli_surface::beta', False)])
            self._write_junit(outside_xml, [('af-contracts', 'smoke::extra', False)])

            tc.write_junit_sidecar(func_dir, plan, 'functional', [func_xml],
                                   run_id='505001', run_attempt='2', shard_id='0')
            tc.write_junit_sidecar(uix_dir, plan, 'uix', [uix_xml],
                                   run_id='505001', run_attempt='2', shard_id='0')
            tc.write_junit_sidecar(shard0_dir, plan, 'uix', [shard0_xml],
                                   run_id='505001', run_attempt='2', shard_id='0')
            tc.write_junit_sidecar(shard1_dir, plan, 'uix', [shard1_xml],
                                   run_id='505001', run_attempt='2', shard_id='1')

            clean_env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}

            def run_report(junits, source_run, *, env_extra=None, output_name='report.json'):
                env = dict(clean_env, **(env_extra or {}))
                return subprocess.run(
                    [
                        sys.executable, str(ROOT / 'scripts/test-classes.py'), 'report',
                        '--plan', str(plan_path),
                        '--junit', *[str(p) for p in junits],
                        '--source-run', source_run,
                        '--source-sha', 'b' * 40,
                        '--output', str(root / output_name),
                    ],
                    cwd=ROOT, env=env, capture_output=True, text=True, timeout=60,
                )

            # 1. Multi-class non-replay report verifies each root's sidecar and succeeds.
            res_multi_class = run_report([func_xml, uix_xml], '505001/2', output_name='multi-class.json')
            self.assertEqual(res_multi_class.returncode, 0, res_multi_class.stdout + res_multi_class.stderr)
            doc = tc.read(root / 'multi-class.json')
            self.assertEqual(doc['classes']['functional']['passed'], 1)
            self.assertEqual(doc['classes']['uix']['passed'], 1)

            # 2. Multi-shard non-replay report verifies both shard sidecars and succeeds.
            res_multi_shard = run_report([shard0_xml, shard1_xml], '505001/2', output_name='multi-shard.json')
            self.assertEqual(res_multi_shard.returncode, 0, res_multi_shard.stdout + res_multi_shard.stderr)
            doc_shard = tc.read(root / 'multi-shard.json')
            self.assertEqual(doc_shard['classes']['uix']['passed'], 2)

            # 3. GitHub Actions run URLs (with and without /attempts/<n>) verify cleanly.
            res_url_attempt = run_report(
                [func_xml, uix_xml],
                'https://github.com/owner/af/actions/runs/505001/attempts/2',
                output_name='url-attempt.json',
            )
            self.assertEqual(res_url_attempt.returncode, 0, res_url_attempt.stdout + res_url_attempt.stderr)
            res_url_wrong_attempt = run_report(
                [func_xml, uix_xml],
                'https://github.com/owner/af/actions/runs/505001/attempts/3',
                output_name='url-wrong-attempt.json',
            )
            self.assertNotEqual(res_url_wrong_attempt.returncode, 0)
            self.assertIn('run_attempt mismatch', res_url_wrong_attempt.stderr)

            # 4. Omitting /<attempt> when GITHUB_RUN_ID matches falls back to GITHUB_RUN_ATTEMPT.
            res_env_attempt_ok = run_report(
                [func_xml, uix_xml], '505001',
                env_extra={'GITHUB_RUN_ID': '505001', 'GITHUB_RUN_ATTEMPT': '2'},
                output_name='env-attempt-ok.json',
            )
            self.assertEqual(res_env_attempt_ok.returncode, 0, res_env_attempt_ok.stdout + res_env_attempt_ok.stderr)
            res_env_attempt_stale = run_report(
                [func_xml, uix_xml], '505001',
                env_extra={'GITHUB_RUN_ID': '505001', 'GITHUB_RUN_ATTEMPT': '3'},
                output_name='env-attempt-stale.json',
            )
            self.assertNotEqual(res_env_attempt_stale.returncode, 0)
            self.assertIn('run_attempt mismatch', res_env_attempt_stale.stderr)

            # 5. Mixed verified + unverified roots fail closed.
            res_mixed = run_report([func_xml, uix_xml, outside_xml], '505001/2', output_name='mixed.json')
            self.assertNotEqual(res_mixed.returncode, 0)
            self.assertIn('mixed verified/unverified roots refused', res_mixed.stderr)

            # 6. Duplicate (class, shard_id) across distinct roots fails closed.
            res_dup_slot = run_report([uix_xml, shard0_xml], '505001/2', output_name='dup-slot.json')
            self.assertNotEqual(res_dup_slot.returncode, 0)
            self.assertIn('duplicate JUnit sidecar for class/shard', res_dup_slot.stderr)

            # 7. Disagreeing run_attempt across roots fails closed even without /<attempt> or env.
            tc.write_junit_sidecar(uix_dir, plan, 'uix', [uix_xml],
                                   run_id='505001', run_attempt='3', shard_id='0')
            res_disagree = run_report([func_xml, uix_xml], '505001', output_name='disagree.json')
            self.assertNotEqual(res_disagree.returncode, 0)
            self.assertIn('disagree on (plan_sha256, run_id, run_attempt)', res_disagree.stderr)

    def test_run_class_scopes_first_failure_diagnostics_per_nextest_invocation_label(self):
        plan = tc.resolve(['test:perf'], context='pr', sha='e' * 40)
        perf_inventory = [
            {'binary': 'af-contracts', 'test': 'perf_case', 'class': 'perf',
             'ignored': False, 'ignored_policy': None},
            {'binary': 'af-runtime::perf_probe', 'test': 'calibration_build_case', 'class': 'perf',
             'ignored': False, 'ignored_policy': None},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'perf-out'
            nextest_run = root / 'nextest-run'
            seen_diag_dirs = {}

            def stub_call(command, label, stage='tests'):
                if label == 'class-build':
                    tc.write(out / 'nextest-list.json', {})
                    for variant_label, _, _ in tc.PERF_VARIANTS:
                        tc.write(out / f'feature-{variant_label}-list.json', {})
                elif label in ('rust-perf', 'feature-trace', 'feature-calibration'):
                    diag_dir = Path(os.environ['AF_GATE_DIAGNOSTICS_DIR'])
                    seen_diag_dirs[label] = diag_dir
                    # Simulate first-failure preservation in each invocation; distinct dirs
                    # must retain every invocation's junit.xml + flake-evidence.json intact.
                    self._write_junit(diag_dir / 'junit.xml', [('af::it', f'first_fail::{label}', True)])
                    tc.write(diag_dir / 'flake-evidence.json', {'label': label})
                    shared = nextest_run / 'store/ci/junit.xml'
                    if label == 'rust-perf':
                        self._write_junit(shared, [
                            ('af-contracts', 'perf_case', False),
                            ('af-runtime::perf_probe', 'calibration_build_case', False),
                        ])
                    elif label == 'feature-trace':
                        self._write_junit(shared, [('af-contracts', 'perf_case', False)])
                    elif label == 'feature-calibration':
                        self._write_junit(shared, [('af-runtime::perf_probe', 'calibration_build_case', False)])

            env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}
            env.update({'AF_GATE_NEXTEST_RUN': str(nextest_run)})
            with mock.patch.dict(os.environ, env, clear=True), \
                    mock.patch.object(tc, 'audit_source', return_value=None), \
                    mock.patch.object(tc, 'partition', return_value=perf_inventory), \
                    mock.patch.object(tc, 'call', stub_call):
                tc.run_class(plan, 'perf', out, 2)

            expected_labels = ('rust-perf', 'feature-trace', 'feature-calibration')
            self.assertEqual(set(seen_diag_dirs), set(expected_labels))
            for label in expected_labels:
                expected_dir = out / 'diagnostics' / 'first-failure' / label
                self.assertEqual(seen_diag_dirs[label], expected_dir)
                self.assertTrue((expected_dir / 'junit.xml').is_file())
                self.assertEqual(tc.read(expected_dir / 'flake-evidence.json'), {'label': label})
                self.assertTrue(tc.is_isolated_junit_path(expected_dir / 'junit.xml', out))
                self.assertTrue(tc.is_isolated_junit_path(expected_dir / 'junit.xml'))
            self.assertEqual(
                {p.name for p in tc.authoritative_junit_paths(out)},
                {'rust.xml', 'feature-trace.xml', 'feature-calibration.xml'},
            )

    def test_python_test_children_scrub_outer_gate_env_while_ci_step_keeps_reporting(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('ci-step.py', 'test-class-python.py', 'gate_test_evidence.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            observed_file = root / 'observed-child-env.json'
            probe_script = scripts / 'test-env-probe.py'
            probe_script.write_text(
                'import json, os, pathlib, unittest\n'
                'class Probe(unittest.TestCase):\n'
                '    def test_outer_gate_env_scrubbed(self):\n'
                '        pathlib.Path(os.environ["PROBE_OUT"]).write_text(\n'
                '            json.dumps(dict(os.environ)), encoding="utf-8"\n'
                '        )\n'
                'if __name__ == "__main__":\n'
                '    unittest.main()\n',
                encoding='utf-8',
            )
            check_report = root / 'check-report.jsonl'
            step_summary = root / 'step-summary.md'
            junit_out = root / 'probe.xml'
            env = {k: v for k, v in os.environ.items() if not k.startswith(('AF_', 'GH_', 'GITHUB_'))}
            env.update({
                'AF_GATE_OUTER_ACTIVE': '1',
                'AF_NESTED_FIXTURE_JUNIT_DIR': str(root / 'nested-fixtures'),
                'AF_GATE_NEXTEST_TARGET': str(root / 'outer-target'),
                'AF_GATE_NEXTEST_RUN': str(root / 'outer-run'),
                'AF_GATE_DIAGNOSTICS_DIR': str(root / 'outer-diag'),
                'AF_FOCUSED_TEST_EVIDENCE': '1',
                'AF_CHECK_SOURCE_SNAPSHOT': 'sha256:' + 'a' * 64,
                'AF_GATE_TEST_REPORT': str(root / 'outer-test-report.jsonl'),
                'AF_CHECK_REPORT': str(check_report),
                'GITHUB_STEP_SUMMARY': str(step_summary),
                'PROBE_OUT': str(observed_file),
            })
            res = subprocess.run(
                [
                    sys.executable, str(scripts / 'ci-step.py'), '--stage', 'tests', 'env-probe',
                    sys.executable, 'scripts/test-class-python.py', 'test-env-probe.py', str(junit_out),
                ],
                cwd=root, env=env, capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            child_env = tc.read(observed_file)
            self.assertEqual(child_env.get('AF_GATE_OUTER_ACTIVE'), '1')
            self.assertEqual(child_env.get('AF_NESTED_FIXTURE_JUNIT_DIR'), str(root / 'nested-fixtures'))
            for scrubbed in tc.OUTER_GATE_SCRUB_ENV:
                self.assertNotIn(scrubbed, child_env, f'Python test child inherited {scrubbed}')
            # Outer ci-step.py still wrote its own step record, step summary, and focused evidence.
            self.assertTrue(check_report.is_file())
            self.assertIn('"label": "env-probe"', check_report.read_text(encoding='utf-8'))
            self.assertTrue(step_summary.is_file())
            self.assertIn('`env-probe`', step_summary.read_text(encoding='utf-8'))
            self.assertIn('test evidence ', res.stdout)


if __name__ == '__main__':
    unittest.main()
