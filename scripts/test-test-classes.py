#!/usr/bin/env python3
"""Selection, inventory, release binding, aggregation and evidence contracts, offline."""
from contextlib import redirect_stderr, redirect_stdout
import copy
import hashlib
import importlib.util
import io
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
    for name in ('.af/code-policy.toml', '.af/report-policy.toml',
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
    packages = 'fixtures/issue-workflows/task-packages'
    shutil.copytree(ROOT / packages, root / packages)


def copy_aflip_sources(root):
    shutil.copytree(ROOT / 'docs/aflip', root / 'docs/aflip')


FIXTURE_WORKER_ADMISSION = """#!/usr/bin/env python3
\"\"\"Lightweight fixture stand-in for worker-admission.py in disposable unit-test trees.\"\"\"
import os
from pathlib import Path
import sys

sys.dont_write_bytecode = True


def detect_vcpus():
    return max(1, os.cpu_count() or 1)


def detect_usable_ram_gib():
    return 16.0


def compute_cargo_build_jobs(vcpus, usable_ram_gib):
    return min(max(1, int(vcpus)), max(1, int(usable_ram_gib // 2)))


def main(argv=None):
    args = sys.argv[1:] if argv is None else list(argv)
    if not args or args[0] != 'supervise' or '--' not in args:
        print('usage: worker-admission.py supervise [options] -- COMMAND [ARGS...]', file=sys.stderr)
        return 2
    sep = args.index('--')
    opts = args[1:sep]
    cmd = args[sep + 1:]
    if not cmd:
        print('usage: worker-admission.py supervise [options] -- COMMAND [ARGS...]', file=sys.stderr)
        return 2
    gate_owner = None
    use_gate_owner = True
    i = 0
    while i < len(opts):
        opt = opts[i]
        if opt == '--gate-owner' and i + 1 < len(opts):
            gate_owner = Path(opts[i + 1])
            i += 2
        elif opt == '--no-gate-owner':
            use_gate_owner = False
            i += 1
        elif opt in ('--no-configure-linker', '--archive-mode'):
            i += 1
        elif opt.startswith('--') and i + 1 < len(opts):
            i += 2
        else:
            i += 1
    cur = os.umask(0o022)
    os.umask(cur | 0o022)
    os.environ['PYTHONDONTWRITEBYTECODE'] = '1'
    os.environ.setdefault('CARGO_BUILD_JOBS', str(compute_cargo_build_jobs(detect_vcpus(), detect_usable_ram_gib())))
    if use_gate_owner and sys.platform == 'linux':
        if gate_owner is None:
            candidate = Path(__file__).resolve().with_name('gate-owner.py')
            if candidate.is_file():
                gate_owner = candidate
        if gate_owner is not None and gate_owner.is_file() and not any(Path(a).name == 'gate-owner.py' for a in cmd[:2]):
            os.execvp(sys.executable, [sys.executable, str(gate_owner), *cmd])
    os.execvp(cmd[0], cmd)


if __name__ == '__main__':
    sys.exit(main())
"""


def write_fixture_worker_admission(scripts_dir):
    path = scripts_dir / 'worker-admission.py'
    path.write_text(FIXTURE_WORKER_ADMISSION, encoding='utf-8')
    path.chmod(0o755)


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
        for prior in (2, 3):
            binding = self.binding([])
            binding['schema'] = f'af.release-tests/{prior}'
            with self.subTest(binding_version=prior), self.assertRaisesRegex(
                ValueError, 'invalid release selection annotation'
            ):
                tc.release_plan(json.dumps(binding), self.sha, '1.2.3')
            plan = tc.resolve()
            plan['schema'] = f'af.test-plan/{prior}'
            with self.subTest(plan_version=prior), self.assertRaisesRegex(
                ValueError, 'unsupported test plan'
            ):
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
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py',
                         'ci-linker-wrapper.py', 'ci-linker-wrapper.sh', 'ci-step.py',
                         'nextest-gate.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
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
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py',
                         'ci-linker-wrapper.py', 'ci-linker-wrapper.sh', 'ci-step.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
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
        preflight = [*aflip_steps, 'ci-disk', 'ci-rustc-wrapper', 'cargo-mirror', 'ci-cache-gc',
                     'adr-catalog', 'task-preflight', 'prereqs',
                     'gate-owner', 'worker-admission', 'nextest-gate', 'stress-proof',
                     'test-time-report', 'provider-auth-host', 'pi-host', 'task-wake-probes', 'pr-report', 'pr-lines',
                     'test-classes', 'release-attestation', 'bench-build-linker', 'ci-negative-drills', 'test-catalog', 'workspace-fixtures', 'performance-schemas',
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
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py',
                         'ci-linker-wrapper.py', 'ci-linker-wrapper.sh', 'ci-step.py'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
            # All command paths required by the full Make entry must exist in the fixture.
            payloads = ['contract-inventory.py', 'test-contract-inventory.py', 'test-ci-disk.py',
                        'test-ci-rustc-wrapper.py', 'test-cargo-mirror.py', 'test-ci-cache-gc.py',
                        'test-adr.py', 'test-task-preflight.py', 'test-prereqs.py', 'test-gate-owner.py',
                        'test-worker-admission.py', 'test-nextest-gate.py', 'test-stress-proof.py',
                        'test-test-time-report.py',
                        'test-provider-auth-host.py', 'test-scenario-github-adapter.py', 'test-scenario-git-workspace.py',
                        'test-scenario-merge-watch.py', 'test-pi-host.py', 'test-task-wake-probe.py', 'test-check-pr-report.py',
                        'test-pr-lines.py', 'test-class-python.py', 'test-release-attestation.py', 'test-bench-build-linker.py', 'test-ci-negative-drills.py', 'test-classes.py',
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
            write_fixture_worker_admission(scripts)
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
            for name in ('ci-step.py', 'gate-owner.py',
                         'ci-linker-wrapper.py', 'ci-linker-wrapper.sh'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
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
            for name in ('ci-step.py', 'test-class-python.py',
                         'gate-owner.py', 'ci-linker-wrapper.py', 'ci-linker-wrapper.sh'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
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
                         'exec python3 "$scripts_dir/worker-admission.py" supervise '
                         '--gate-owner "$scripts_dir/gate-owner.py" -- bash "$scripts_dir/verify-body.sh" "$@"')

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
                        tc.write(root / platform / kind / 'receipt.json', tc.make_receipt(
                            plan, platform=platform, kind=kind))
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
            receipt = tc.make_receipt(plan, platform='Linux', kind='uix')
            tc.write(root / 'linux/receipt.json', receipt)
            tc.receipts(plan, root, ['Linux'])
            for mutation in [{'status': 'cancelled'}, {'class': 'perf'}, {'unexpected': 1},
                             {'schema': 'af.test-class-receipt/3'},
                             {'schema': 'af.test-class-receipt/2'},
                             {'plan_sha256': '0' * 64},
                             {'plan': tc.resolve(['test:perf'])}]:
                bad = dict(receipt, **mutation)
                tc.write(root / 'linux/receipt.json', bad)
                with self.assertRaises(ValueError):
                    tc.receipts(plan, root, ['Linux'])
            # Legacy v3 shape must fail closed (ADR-0145).
            tc.write(root / 'linux/receipt.json', {
                'schema': 'af.test-class-receipt/3', 'plan': plan,
                'platform': 'Linux', 'class': 'uix', 'status': 'success'})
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

            def aggregate(*extra):
                return cli('aggregate', '--plan', 'plan.json', '--needs', 'needs.json',
                           '--evidence', str(root / 'artifacts'), '--platforms', 'Linux', *extra)

            combined = []
            for kind, seconds in zip(tc.CLASSES, (5, 0, 7, 11)):
                artifact = root / 'artifacts' / ('validation-class-Linux-' + kind + '-9')
                evidence = artifact / 'class-evidence'
                tc.write(evidence / 'receipt.json', tc.make_receipt(
                    plan, platform='Linux', kind=kind))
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

            artifacts = root / 'artifacts'
            earlier = artifacts / 'validation-class-Linux-functional-9'
            retried = shutil.copytree(earlier, artifacts / 'validation-class-Linux-functional-10')
            future = artifacts / 'validation-class-Linux-uix-11'
            future.mkdir()
            tc.write(future / 'receipt.json', {'unexpected': True})
            # A rerun keeps the passing classes and base from attempt 9, and uses
            # the newer functional artifact even if the previous attempt also uploaded one.
            base = artifacts / 'validation-base-Linux-9'
            base.mkdir()
            steps(base / 'base-metrics.jsonl', [metric('fmt', 2, 'build')])
            steps(earlier / 'class-metrics.jsonl', [metric('class-functional', 99)])
            result = aggregate('--run-attempt', '10')
            self.assertEqual(result.returncode, 0, result.stderr)
            value = tc.read(root / 'target/test-classes/validation-metrics.json')['platforms']['Linux']
            self.assertEqual(value['observed_runner_command_seconds'], 23)
            self.assertEqual(value['parallel_class_critical_path_seconds'], 11)
            self.assertEqual(value['observed_command_envelope_seconds'], 11)
            self.assertEqual(value['classes']['e2e']['command_seconds'], 0)
            self.assertEqual(value['classes']['e2e']['runner_cost_share'], 0)
            self.assertAlmostEqual(value['classes']['functional']['runner_cost_share'], 5 / 23)
            self.assertEqual(value['base_command_seconds'], 2)

            artifact = retried
            path = artifact / 'class-metrics.jsonl'
            output = artifact / 'class-evidence/report.json'
            inner = [metric('class-build', 2, 'build')]
            for invalid in (-1, 'NaN', 'Infinity'):
                with self.subTest(invalid=invalid):
                    steps(path, inner + [metric('class-functional', invalid)])
                    result = report(path, output)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('invalid duration', result.stderr)
                    result = aggregate('--run-attempt', '10')
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('invalid duration', result.stderr)
            for records in (inner, inner + [metric('class-functional', 5)] * 2,
                            inner + [dict(metric('class-functional', 5), exit_code=1)]):
                steps(path, records)
                result = aggregate('--run-attempt', '10')
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('missing/failed outer class metric', result.stderr)
            steps(path, inner + [metric('class-functional', 5)])
            (artifact / 'class-evidence/receipt.json').unlink()
            result = aggregate('--run-attempt', '10')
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
                tc.write(evidence / 'receipt.json', tc.make_receipt(
                    plan, platform='Linux', kind=kind))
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
    def test_policy_checks_fixture_catalog_review_settings(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            relative = 'fixtures/issue-workflows/replacement-catalog.toml'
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

    def test_policy_checks_closed_fixture_catalog_shape(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            relative = 'fixtures/issue-workflows/replacement-catalog.toml'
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

    def test_policy_refuses_fixture_schema_and_project_code_policy_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            copy_task_policy_sources(root)
            tc.audit_task_policy(root)
            catalog = root / 'fixtures/issue-workflows/replacement-catalog.toml'
            original = catalog.read_text()
            catalog.write_text(original.replace('"af.task-catalog/2"', '"af.task-catalog/99"'))
            with self.assertRaisesRegex(ValueError, r'replacement-catalog.toml.schema'):
                tc.audit_task_policy(root)
            catalog.write_text(original)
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
            for name in ('verify.sh', 'verify-body.sh', 'gate-owner.py',
                         'ci-linker-wrapper.py', 'ci-linker-wrapper.sh', 'ci-step.py',
                         'test-class-python.py', 'gate_test_evidence.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            for shell_name in ('verify.sh', 'verify-body.sh', 'ci-linker-wrapper.sh'):
                (scripts / shell_name).chmod(0o755)
            write_fixture_worker_admission(scripts)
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
            # Keep real DevRec validation, but resolve the pinned binary before the timed
            # gate calls. A child rebuilding or rediscovering it can block on the shared
            # DevRec workspace or Cargo target even when the binary is already warm.
            shutil.copy2(tc.devrec_records.executable(), tools / 'devrec')
            with (scripts / 'devrec_records.py').open('a', encoding='utf-8') as module:
                module.write('\n\ndef executable():\n    return ROOT / "bin/devrec"\n')
            cargo = tools / 'cargo'
            cargo.write_text(f'#!{sys.executable}\nimport os, sys\n'
                             'if sys.argv[1] == "-vV":\n'
                             '    sys.exit("fixture must use its prebuilt DevRec binary")\n'
                             'sys.exit(96 if sys.argv[1] == "fmt" and os.getenv("FAIL_FMT") else 0)\n')
            cargo.chmod(0o755)
            hostile_skip = root / 'hostile-skip.txt'
            hostile_skip.write_text('dev-release-tests\naf-pin\n')
            explicit_plan = root / 'explicit-plan.json'
            tc.write(explicit_plan, tc.resolve(['test:functional']))
            base_env = {k: v for k, v in os.environ.items()
                        if not k.startswith(('AF_', 'GH_', 'GITHUB_', 'CARGO_', 'RUST', 'MAKE', 'TEST_'))}
            base_env.update(PATH=str(tools) + os.pathsep + base_env['PATH'],
                            CARGO=str(cargo), AF_GATE_TARGET_DIR=str(root / 'output'))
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
                                            text=True, timeout=60)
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
                    text=True, timeout=60)
                return result, [json.loads(line)['label'] for line in report.read_text().splitlines()
                                if 'label' in json.loads(line)]

            # Fresh invocations revalidate even after success under the same shared Cargo target.
            failed, labels = run_task(FAIL_FMT='1')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(labels, ['fmt'])
            failed, labels = run_task(FAIL_INVENTORY='1')
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(labels, ['fmt', 'test-catalog', 'task-policy', 'contract-inventory'])
            relative = 'fixtures/issue-workflows/replacement-catalog.toml'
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
                                        capture_output=True, text=True, timeout=60)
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
                                    capture_output=True, text=True, timeout=60)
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
            for name in ('ci-step.py', 'test-class-python.py',
                         'gate-owner.py', 'ci-linker-wrapper.py', 'ci-linker-wrapper.sh'):
                shutil.copy2(ROOT / 'scripts' / name, scripts / name)
            write_fixture_worker_admission(scripts)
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


class AttemptLedgerAndReconciliation(unittest.TestCase):
    CANDIDATE_SHA = 'a' * 40
    SOURCE_SHA = 'b' * 40
    WORKFLOW_SHA = 'c' * 40
    HARNESS_DIGEST = 'sha256:' + 'd' * 64

    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location('attempt_ledger', ROOT / 'scripts/attempt-ledger.py')
        cls.al = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.al)

    def _zip_bytes(self, members):
        import io
        import zipfile
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, 'w') as zf:
            for name, content in members.items():
                data = content.encode('utf-8') if isinstance(content, str) else content
                zf.writestr(name, data)
        return buf.getvalue()

    def _hosted_receipt(self, plan, *, platform='Linux', kind='functional', shard_id='0',
                        run_id=501, run_attempt=1, job_id=1001, job_name=None,
                        candidate_sha=None, workflow_ref_sha=None, harness_digest=None,
                        artifact_digest=None):
        al = self.al
        if job_name is None:
            runner_os = 'ubuntu-latest' if platform == 'Linux' else 'macos-latest'
            if kind in tc.CLASSES:
                suffix = f', shard {shard_id}' if str(shard_id) != '0' else ''
                job_name = f'validation / class {kind} ({runner_os}{suffix})'
            elif kind == 'base':
                job_name = f'validation / base ({runner_os})'
            else:
                job_name = f'validation / {kind}'
        return al.make_receipt(
            plan,
            platform=platform,
            kind=kind,
            shard_id=shard_id,
            run_id=run_id,
            run_attempt=run_attempt,
            job_id=job_id,
            job_name=job_name,
            candidate_sha=candidate_sha or self.CANDIDATE_SHA,
            workflow_ref_sha=workflow_ref_sha or self.WORKFLOW_SHA,
            harness_digest=harness_digest or self.HARNESS_DIGEST,
            artifact_digest=artifact_digest or ('sha256:' + 'e' * 64),
        )

    def _api_artifact(self, name, *, artifact_id, run_id=501, head_sha=None, digest=None, expired=False):
        return {
            'id': artifact_id,
            'name': name,
            'expired': expired,
            'digest': digest or ('sha256:' + 'f' * 64),
            'workflow_run': {'id': run_id, 'head_sha': head_sha or self.CANDIDATE_SHA},
        }

    def test_first_class_plan_and_archive_producer_lookup_across_partial_reruns(self):
        al = self.al
        plan = tc.resolve(['release:fast'], 'pr', self.SOURCE_SHA)
        plan_zip = self._zip_bytes({'plan.json': json.dumps(plan)})
        plan_zip_digest = al.bytes_sha256(plan_zip)
        archive_payload = b'synthetic-nextest-archive-bytes'
        archive_manifest = {
            'schema': al.ARCHIVE_MANIFEST_SCHEMA,
            'source_sha': self.SOURCE_SHA,
            'plan_sha256': al.plan_digest(plan),
            'archive_sha256': al.bytes_sha256(archive_payload),
        }
        archive_zip = self._zip_bytes({
            'archive-manifest.json': json.dumps(archive_manifest),
            'af-tests.tar.zst': archive_payload,
        })
        archive_zip_digest = al.bytes_sha256(archive_zip)

        # Attempt 1 succeeded resolve & build-test-archive; attempt 2 reran only class e2e.
        jobs_by_attempt = {
            1: [
                {'id': 10, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                {'id': 11, 'name': 'validation / build-test-archive (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                {'id': 12, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'failure'},
            ],
            2: [
                {'id': 22, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'in_progress', 'conclusion': None},
            ],
        }
        artifacts = [
            self._api_artifact(al.plan_artifact_name(501, 1), artifact_id=7001, digest=plan_zip_digest),
            self._api_artifact(al.archive_artifact_name('Linux', 501, 1), artifact_id=7002, digest=archive_zip_digest),
        ]

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan_zip_path = root / 'plan.zip'
            plan_zip_path.write_bytes(plan_zip)
            archive_zip_path = root / 'archive.zip'
            archive_zip_path.write_bytes(archive_zip)
            fixture = root / 'fixture.json'
            fixture.write_text(json.dumps({
                'jobs_by_attempt': jobs_by_attempt,
                'artifacts': artifacts,
                'artifact_zips': {'7001': str(plan_zip_path), '7002': str(archive_zip_path)},
            }))

            # Exercise CLI resolve-producer for plan across attempt 2 -> attempt 1.
            out_plan = root / 'resolved-plan'
            meta_plan = root / 'plan-meta.json'
            proc = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'resolve-producer',
                '--api-fixture', str(fixture), '--run-id', '501', '--current-attempt', '2',
                '--kind', 'plan', '--expected-candidate-sha', self.CANDIDATE_SHA,
                '--expected-source-sha', self.SOURCE_SHA,
                '--expected-plan-sha256', al.plan_digest(plan),
                '--output', str(out_plan), '--metadata-out', str(meta_plan),
            ], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(tc.read(out_plan / 'plan.json'), plan)
            meta = tc.read(meta_plan)
            self.assertEqual(meta['producer_attempt'], 1)
            self.assertEqual(meta['artifact_id'], 7001)

            # Exercise CLI resolve-producer for archive across attempt 2 -> attempt 1.
            out_arch = root / 'resolved-archive'
            proc_arch = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'resolve-producer',
                '--api-fixture', str(fixture), '--run-id', '501', '--current-attempt', '2',
                '--kind', 'archive', '--platform', 'Linux',
                '--expected-candidate-sha', self.CANDIDATE_SHA,
                '--expected-source-sha', self.SOURCE_SHA,
                '--expected-plan-sha256', al.plan_digest(plan),
                '--expected-archive-sha256', al.bytes_sha256(archive_payload),
                '--output', str(out_arch),
            ], capture_output=True, text=True)
            self.assertEqual(proc_arch.returncode, 0, proc_arch.stderr)
            self.assertEqual((out_arch / 'af-tests.tar.zst').read_bytes(), archive_payload)

            # If attempt 2 reran resolve and failed, attempt 1's plan is permanently invalidated.
            bad_jobs = {
                1: jobs_by_attempt[1],
                2: [
                    {'id': 20, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'failure'},
                ],
            }
            with self.assertRaisesRegex(al.LedgerError, 'earlier attempts are invalidated'):
                al.resolve_producer_attempt(
                    bad_jobs, artifacts, run_id=501, current_attempt=2,
                    producer_kind='plan', expected_candidate_sha=self.CANDIDATE_SHA,
                )

            # Tampered ZIP digest or wrong source_sha must fail closed.
            prov = al.resolve_producer_attempt(
                jobs_by_attempt, artifacts, run_id=501, current_attempt=2,
                producer_kind='plan', expected_candidate_sha=self.CANDIDATE_SHA,
            )
            with self.assertRaisesRegex(al.LedgerError, 'digest mismatch'):
                al.extract_verified_producer_zip(b'tampered', prov, root / 'bad1')
            with self.assertRaisesRegex(al.LedgerError, 'source_sha'):
                al.extract_verified_producer_zip(plan_zip, prov, root / 'bad2', expected_source_sha='9' * 40)

    def test_partial_rerun_preserves_attempt1_and_invalidates_stale_or_crashed_attempt2(self):
        al = self.al
        plan = tc.resolve(['release:fast'], 'pr', self.SOURCE_SHA)
        expected_cells = al.expected_cells_for_plan(
            plan, ['Linux'], hosted_checks=tc.catalog()['hosted_checks'],
            include_base=True, include_hosted=True,
        )
        # Attempt 1: base, functional, uix, container-probes passed; e2e failed.
        # Attempt 2: ONLY e2e reran and passed.
        jobs_by_attempt = {
            1: [
                {'id': 100, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                {'id': 101, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                {'id': 102, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                {'id': 103, 'name': 'validation / class uix (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                {'id': 104, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'failure'},
                {'id': 105, 'name': 'validation / container-probes', 'status': 'completed', 'conclusion': 'success'},
            ],
            2: [
                {'id': 204, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            ],
        }
        cell_specs = [
            ('Linux', 'base', '0', 1, 101),
            ('Linux', 'functional', '0', 1, 102),
            ('Linux', 'uix', '0', 1, 103),
            ('Linux', 'container-probes', '0', 1, 105),
            ('Linux', 'e2e', '0', 2, 204),
        ]

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipts_dir = root / 'receipts'
            metrics_dir = root / 'metrics'
            artifacts = []
            for idx, (platform, kind, shard, attempt, job_id) in enumerate(cell_specs, start=1):
                art_name = al.receipt_artifact_name(platform, kind, shard, 501, attempt)
                artifacts.append(self._api_artifact(art_name, artifact_id=8000 + idx))
                if kind in tc.CLASSES:
                    art_root = receipts_dir / art_name
                    ev_dir = art_root / 'class-evidence'
                    tc.write(ev_dir / 'report.json', {
                        'plan': plan, 'classes': {kind: {'passed': 1}},
                    })
                    (art_root / 'class-metrics.jsonl').write_text(json.dumps({
                        'schema': 'af.ci-step/1', 'stage': 'tests', 'label': 'class-' + kind,
                        'started_at': '2026-12-23T00:00:00+00:00', 'elapsed_seconds': 5, 'exit_code': 0,
                    }) + '\n')
                    ev_digest = al.directory_evidence_digest(ev_dir)
                    receipt = self._hosted_receipt(
                        plan, platform=platform, kind=kind, shard_id=shard,
                        run_id=501, run_attempt=attempt, job_id=job_id,
                        workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=self.HARNESS_DIGEST,
                        artifact_digest=ev_digest,
                    )
                    tc.write(ev_dir / 'receipt.json', receipt)
                else:
                    ev_dir = receipts_dir / art_name
                    ev_dir.mkdir(parents=True, exist_ok=True)
                    (ev_dir / f'{kind}-metrics.jsonl').write_text('{"ok":true}\n', encoding='utf-8')
                    ev_digest = al.directory_evidence_digest(ev_dir)
                    receipt = self._hosted_receipt(
                        plan, platform=platform, kind=kind, shard_id=shard,
                        run_id=501, run_attempt=attempt, job_id=job_id,
                        workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=self.HARNESS_DIGEST,
                        artifact_digest=ev_digest,
                    )
                    tc.write(ev_dir / 'receipt.json', receipt)

            # End-to-end CLI aggregate with --api-fixture succeeds across attempts 1 + 2!
            tc.write(root / 'plan.json', plan)
            tc.write(root / 'needs.json', Gates().good(plan))
            fixture = root / 'api-fixture.json'
            tc.write(fixture, {'jobs_by_attempt': jobs_by_attempt, 'artifacts': artifacts})
            verdict_out = root / 'verdict.json'
            env = {k: v for k, v in os.environ.items() if k != 'GITHUB_STEP_SUMMARY'}
            proc = subprocess.run([
                sys.executable, str(ROOT / 'scripts/test-classes.py'), 'aggregate',
                '--plan', str(root / 'plan.json'), '--needs', str(root / 'needs.json'),
                '--evidence', str(receipts_dir), '--metrics-dir', str(metrics_dir),
                '--api-fixture', str(fixture), '--run-id', '501', '--current-attempt', '2',
                '--candidate-sha', self.CANDIDATE_SHA,
                '--workflow-ref-sha', self.WORKFLOW_SHA,
                '--harness-digest', self.HARNESS_DIGEST,
                '--ledger-output', str(verdict_out), '--platforms', 'Linux',
            ], cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            verdict = tc.read(verdict_out)
            self.assertEqual(verdict['status'], 'verified')
            self.assertEqual(verdict['cells']['Linux:functional:0']['latest_attempt'], 1)
            self.assertEqual(verdict['cells']['Linux:e2e:0']['latest_attempt'], 2)

            # Negative 1: Attempt-2 failure invalidates attempt-1 pass even if attempt-1 receipt exists!
            # Suppose functional passed in attempt 1, reran in attempt 2 and failed.
            failed_a2_jobs = {
                1: jobs_by_attempt[1],
                2: jobs_by_attempt[2] + [
                    {'id': 202, 'name': 'validation / class functional (ubuntu-latest)',
                     'status': 'completed', 'conclusion': 'failure'},
                ],
            }
            with self.assertRaisesRegex(al.LedgerError, 'prior attempt receipts are invalidated'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=failed_a2_jobs,
                    receipt_records=al.discover_receipts(receipts_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=self.HARNESS_DIGEST,
                    artifacts=artifacts,
                )

            # Negative 2: Attempt-2 crash before upload invalidates attempt-1 pass!
            # Suppose functional ran in attempt 2 (even completed) without uploading attempt-2 receipt.
            crashed_a2_jobs = {
                1: jobs_by_attempt[1],
                2: jobs_by_attempt[2] + [
                    {'id': 202, 'name': 'validation / class functional (ubuntu-latest)',
                     'status': 'completed', 'conclusion': 'success'},
                ],
            }
            with self.assertRaisesRegex(al.LedgerError, r'missing receipt.*attempt 2.*stale prior attempt receipts \[1\]'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=crashed_a2_jobs,
                    receipt_records=al.discover_receipts(receipts_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=self.HARNESS_DIGEST,
                    artifacts=artifacts,
                )

            # Negative 3: Missing Jobs API snapshot for attempt 1 fails closed.
            with self.assertRaisesRegex(al.LedgerError, 'incomplete attempt ledger'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt={2: jobs_by_attempt[2]},
                    receipt_records=al.discover_receipts(receipts_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    artifacts=artifacts,
                )

            # Negative 4: Legacy v3 receipt anywhere on disk fails closed.
            tc.write(receipts_dir / 'legacy-v3/receipt.json', {
                'schema': 'af.test-class-receipt/3', 'plan': plan,
                'platform': 'Linux', 'class': 'functional', 'status': 'success',
            })
            with self.assertRaisesRegex(al.LedgerError, 'unsupported receipt schema'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=jobs_by_attempt,
                    receipt_records=al.discover_receipts(receipts_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    artifacts=artifacts,
                )

    def test_unified_candidate_generation_reconciliation_fencing_and_orphan_recovery(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        t0 = '2026-12-23T08:00:00+00:00'
        t1 = '2026-12-23T08:05:00+00:00'
        t_late = '2026-12-23T11:00:00+00:00'
        pr_v1 = {'number': 42, 'body': 'initial report', 'labels': [{'name': 'release:fast'}],
                 'base': {'sha': self.SOURCE_SHA}, 'draft': False}
        pr_v2 = {**pr_v1, 'body': 'edited description on same SHA'}

        def ledger_ok(run_id, attempt):
            return {
                'schema': al.LEDGER_VERDICT_SCHEMA,
                'status': 'verified',
                'run_id': run_id,
                'current_attempt': attempt,
                'candidate_sha': sha,
                'plan_sha256': '1' * 64,
                'cells': {},
            }

        # Generation 1: Both CI (run 100, att 1) and PR report (run 200, att 1) succeed.
        snap_g1 = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0, 'html_url': 'https://example/100'}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0, 'html_url': 'https://example/200'}],
            },
            pr=pr_v1,
        )
        res_g1 = al.reconcile_candidate(None, snap_g1, ledger_verdict=ledger_ok(100, 1), now=t0)
        self.assertEqual(res_g1['action'], 'publish')
        self.assertEqual(res_g1['state']['candidate_generation'], 1)
        self.assertEqual(res_g1['state']['verdict_conclusion'], 'success')
        # Marker round-trip preserves exact state.
        marker = al.encode_generation_marker(res_g1['state'])
        self.assertEqual(al.decode_generation_marker('prefix\n' + marker), res_g1['state'])
        # Merge admission passes for clean generation 1.
        self.assertTrue(al.check_merge_admission(res_g1['state'], snap_g1, ledger_ok(100, 1))['admitted'])

        # Scenario 1: Missed start event on rerun (workflow_run: requested never fired;
        # workflow_job / sweep observes attempt 2 running even while workflow_run still lags at attempt 1!).
        snap_g2_rerun = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
            jobs_by_run={100: [{'id': 900, 'run_attempt': 2, 'status': 'in_progress', 'started_at': t1}]},
            pr=pr_v1,
        )
        res_g2 = al.reconcile_candidate(res_g1['state'], snap_g2_rerun, now=t1)
        self.assertEqual(res_g2['action'], 'publish')
        self.assertTrue(res_g2['invalidated_prior_success'])
        self.assertEqual(res_g2['state']['candidate_generation'], 2)
        self.assertEqual(res_g2['state']['verdict_status'], 'in_progress')
        self.assertIsNone(res_g2['state']['verdict_conclusion'])
        # Merge admission refuses while attempt 2 is active or with stale g1 state!
        with self.assertRaisesRegex(al.LedgerError, 'merge admission refused'):
            al.check_merge_admission(res_g1['state'], snap_g2_rerun, ledger_ok(100, 1))

        # Scenario 2: Late completion of older generation (run 100 attempt 1) is REJECTED.
        stale_res = al.reconcile_candidate(
            res_g2['state'], snap_g2_rerun,
            trigger_event={'workflow': 'CI', 'run_id': 100, 'run_attempt': 1, 'candidate_generation': 1},
            ledger_verdict=ledger_ok(100, 1), now=t1,
        )
        self.assertEqual(stale_res['action'], 'reject_stale')
        self.assertEqual(stale_res['state'], res_g2['state'])

        # Scenario 3: Overlapping runs (run 100 completed success late while run 101 is active).
        snap_overlap = al.build_candidate_snapshot(
            sha,
            {
                'CI': [
                    {'id': 100, 'run_attempt': 2, 'head_sha': sha, 'status': 'in_progress',
                     'conclusion': None, 'updated_at': t1},
                    {'id': 101, 'run_attempt': 1, 'head_sha': sha, 'status': 'queued',
                     'conclusion': None, 'updated_at': t1},
                ],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
            pr=pr_v1,
        )
        res_overlap = al.reconcile_candidate(res_g2['state'], snap_overlap, now=t1)
        self.assertEqual(res_overlap['state']['verdict_status'], 'in_progress')
        self.assertEqual(res_overlap['reason'], 'overlapping_runs_active')
        # Late completion of older run 100 rejected while run 101 is newer.
        late_100 = al.reconcile_candidate(
            res_overlap['state'], snap_overlap,
            trigger_event={'workflow': 'CI', 'run_id': 100, 'run_attempt': 2},
            now=t1,
        )
        self.assertEqual(late_100['action'], 'reject_stale')

        # Scenario 4: Same-SHA PR edit invalidates prior success immediately and holds
        # across subsequent sweeps until PR report completes a strictly newer run!
        snap_pr_edit = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
            pr=pr_v2,
        )
        res_edit = al.reconcile_candidate(res_g1['state'], snap_pr_edit, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_edit['state']['candidate_generation'], 2)
        self.assertEqual(res_edit['state']['verdict_status'], 'in_progress')
        self.assertEqual(res_edit['reason'], 'same_sha_pr_edited')
        self.assertIn('PR report', res_edit['state']['awaiting_workflows'])
        # Subsequent sweep before PR report run 201 starts MUST remain in_progress!
        res_sweep = al.reconcile_candidate(res_edit['state'], snap_pr_edit, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_sweep['state']['verdict_status'], 'in_progress')
        self.assertIsNone(res_sweep['state']['verdict_conclusion'])
        # Once PR report run 201 passes, generation advances and verdict becomes success.
        snap_pr_201 = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0}],
                'PR report': [{'id': 201, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t1}],
            },
            pr=pr_v2,
        )
        res_pr_ok = al.reconcile_candidate(res_sweep['state'], snap_pr_201, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_pr_ok['state']['verdict_conclusion'], 'success')
        self.assertEqual(res_pr_ok['state']['awaiting_workflows'], {})

        # Scenario 5: Pre-publish recheck aborts success if generation changed mid-flight!
        published = []
        pub_result = al.publish_verdict_with_recheck(
            res_g1,
            fetch_current_state=lambda: res_g1['state'],
            fetch_live_snapshot=lambda: snap_g2_rerun,
            publish_fn=lambda st, diag: published.append((st, diag)),
            now=t1,
        )
        self.assertEqual(pub_result['action'], 'aborted_stale_success_publish')
        self.assertEqual(published[-1][0]['verdict_status'], 'in_progress')
        self.assertIsNone(published[-1][0]['verdict_conclusion'])

        # Scenario 6: Orphan recovery on cancellation and expired heartbeat lease.
        snap_cancelled = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 2, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'cancelled', 'updated_at': t1, 'html_url': 'https://example/100'}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
            pr=pr_v1,
        )
        res_cancel = al.reconcile_candidate(res_g2['state'], snap_cancelled, now=t1)
        self.assertEqual(res_cancel['state']['verdict_status'], 'completed')
        self.assertEqual(res_cancel['state']['verdict_conclusion'], 'cancelled')
        self.assertTrue(any('https://example/100' in d for d in res_cancel['diagnostics']))

        res_orphan = al.reconcile_candidate(
            res_g2['state'], snap_g2_rerun, now=t_late, heartbeat_ttl_seconds=3600,
        )
        self.assertEqual(res_orphan['state']['verdict_status'], 'completed')
        self.assertEqual(res_orphan['state']['verdict_conclusion'], 'failure')
        self.assertEqual(res_orphan['reason'], 'heartbeat_lease_expired')

    def test_validate_and_reconcile_workflows_wire_b4_provenance_and_fencing(self):
        validate = (ROOT / '.github/workflows/validate.yml').read_text()
        self.assertIn('name: validation-plan-${{ github.run_id }}-${{ github.run_attempt }}', validate)
        self.assertIn('scripts/attempt-ledger.py resolve-producer', validate)
        self.assertIn('scripts/attempt-ledger.py resolve-job', validate)
        self.assertIn('--compute-harness-digest', validate)
        self.assertIn('Seal immutable class validation receipt', validate)
        self.assertIn('pattern: validation-receipt-*-${{ github.run_id }}-*', validate)
        self.assertIn('pattern: validation-base-*-${{ github.run_id }}-*', validate)
        self.assertIn('pattern: validation-container-${{ github.run_id }}-*', validate)
        self.assertIn('pattern: validation-telemetry-*-${{ github.run_id }}-*', validate)
        self.assertNotIn('pattern: validation-*', validate)
        self.assertIn('--ledger-repo "$GITHUB_REPOSITORY"', validate)
        self.assertIn('--harness-digest "$AF_HARNESS_DIGEST"', validate)
        self.assertIn('--workflow-ref-sha "${GITHUB_WORKFLOW_SHA:-$GITHUB_SHA}"', validate)
        for kind in ('base', 'container-probes', 'telemetry-build-smoke', 'telemetry-runtime-smoke'):
            self.assertIn(f'--kind {kind}', validate)
            self.assertIn(f'-{kind}-0-${{{{ github.run_id }}}}-${{{{ github.run_attempt }}}}', validate)
        self.assertIn('validation-receipt-${{ runner.os }}-${{ matrix.class }}-0-${{ github.run_id }}-${{ github.run_attempt }}', validate)
        telemetry_rt = validate.split('\n  telemetry-runtime-smoke:\n', 1)[1]
        self.assertIn('RUSTC_WRAPPER: ""', telemetry_rt)
        self.assertIn('rustup toolchain install 1.88.0', telemetry_rt)

        reconcile = (ROOT / '.github/workflows/reconcile-checks.yml').read_text()
        self.assertIn('workflow_run:', reconcile)
        self.assertIn('types: [requested, in_progress, completed]', reconcile)
        self.assertNotIn('\n  check_run:', reconcile)
        self.assertIn('repository_dispatch:', reconcile)
        for event_type in ('workflow_job_queued', 'workflow_job_in_progress', 'workflow_job_completed'):
            self.assertIn(event_type, reconcile)
        self.assertIn("cron: '*/5 * * * *'", reconcile)
        self.assertIn('cancel-in-progress: false', reconcile)
        self.assertIn('group: reconcile-checks-controller', reconcile)
        self.assertIn('persist-credentials: false', reconcile)
        self.assertIn('--check-needs-verification', reconcile)
        self.assertIn("if: steps.preflight.outputs.needs_verification == 'true'", reconcile)
        self.assertIn('rustup toolchain install 1.88.0 --profile minimal', reconcile)
        self.assertNotIn('github.token', reconcile)
        self.assertNotIn('checks: write', reconcile)
        self.assertIn('GH_TOKEN: ${{ secrets.AF_RECONCILER_TOKEN }}', reconcile)
        self.assertIn('AF_RECONCILER_STATE_KEY', reconcile)
        self.assertIn('AF_RECONCILER_APP_SLUG', reconcile)
        self.assertIn('AF_RECONCILER_APP_ID', reconcile)
        self.assertIn('scripts/attempt-ledger.py reconcile', reconcile)
        # Every external action in reconcile-checks.yml must be pinned to a 40-hex commit SHA.
        actions = tc.re.findall(r'uses: ([^\s]+)', reconcile)
        self.assertTrue(actions)
        for action in actions:
            self.assertRegex(action, r'^[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+@[0-9a-f]{40}$')

    def test_multi_shard_partial_rerun_artifact_dir_binding_and_base_junit_dedup(self):
        al = self.al
        plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        expected_cells = al.expected_cells_for_plan(
            plan, ['Linux'], include_base=True, include_hosted=False,
            shards_by_cell={('Linux', 'functional'): ('0', '1')},
        )
        # Attempt 1: base & shard 0 passed; shard 1 failed.
        # Attempt 2: ONLY shard 1 reran and passed.
        jobs_by_attempt = {
            1: [
                {'id': 10, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                {'id': 11, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                {'id': 12, 'name': 'validation / class functional (ubuntu-latest, shard 0)',
                 'status': 'completed', 'conclusion': 'success'},
                {'id': 13, 'name': 'validation / class functional (ubuntu-latest, shard 1)',
                 'status': 'completed', 'conclusion': 'failure'},
            ],
            2: [
                {'id': 23, 'name': 'validation / class functional (ubuntu-latest, shard 1)',
                 'status': 'completed', 'conclusion': 'success'},
            ],
        }
        specs = [
            ('Linux', 'base', '0', 1, 11),
            ('Linux', 'functional', '0', 1, 12),
            ('Linux', 'functional', '1', 2, 23),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipts_dir = root / 'receipts'
            artifacts = []
            for idx, (platform, kind, shard, attempt, job_id) in enumerate(specs, start=1):
                art_name = al.receipt_artifact_name(platform, kind, shard, 501, attempt)
                artifacts.append(self._api_artifact(art_name, artifact_id=9000 + idx))
                ev_dir = receipts_dir / art_name
                ev_dir.mkdir(parents=True, exist_ok=True)
                (ev_dir / 'evidence.txt').write_text(f'{kind}:{shard}:{attempt}\n', encoding='utf-8')
                ev_digest = al.directory_evidence_digest(ev_dir)
                jname = (
                    f'validation / class {kind} (ubuntu-latest, shard {shard})'
                    if kind == 'functional' else 'validation / base (ubuntu-latest)'
                )
                receipt = self._hosted_receipt(
                    plan, platform=platform, kind=kind, shard_id=shard,
                    run_id=501, run_attempt=attempt, job_id=job_id, job_name=jname,
                    artifact_digest=ev_digest,
                )
                tc.write(ev_dir / 'receipt.json', receipt)

            verdict = al.verify_attempt_ledger(
                run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                jobs_by_attempt=jobs_by_attempt,
                receipt_records=al.discover_receipts(receipts_dir),
                candidate_sha=self.CANDIDATE_SHA,
                artifacts=artifacts,
            )
            self.assertEqual(verdict['cells']['Linux:functional:0']['latest_attempt'], 1)
            self.assertEqual(verdict['cells']['Linux:functional:1']['latest_attempt'], 2)

            # Spoofed receipt placed in the wrong validation-receipt-* artifact directory fails closed.
            spoof_dir = root / 'spoof'
            for platform, kind, shard, attempt, job_id in specs:
                art_name = al.receipt_artifact_name(platform, kind, shard, 501, attempt)
                wrong_dir = (
                    al.receipt_artifact_name('Linux', 'functional', '9', 501, 1)
                    if (kind, shard) == ('functional', '1') else art_name
                )
                sub_dir = spoof_dir / wrong_dir
                sub_dir.mkdir(parents=True, exist_ok=True)
                (sub_dir / 'evidence.txt').write_text(f'{kind}:{shard}:{attempt}\n', encoding='utf-8')
                ev_digest = al.directory_evidence_digest(sub_dir)
                jname = (
                    f'validation / class {kind} (ubuntu-latest, shard {shard})'
                    if kind == 'functional' else 'validation / base (ubuntu-latest)'
                )
                receipt = self._hosted_receipt(
                    plan, platform=platform, kind=kind, shard_id=shard,
                    run_id=501, run_attempt=attempt, job_id=job_id, job_name=jname,
                    artifact_digest=ev_digest,
                )
                tc.write(sub_dir / 'receipt.json', receipt)
            with self.assertRaisesRegex(al.LedgerError, 'receipt artifact directory .* disagrees'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=jobs_by_attempt,
                    receipt_records=al.discover_receipts(spoof_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    artifacts=artifacts,
                )

            # Multi-attempt base-evidence/*.xml and base-metrics.jsonl deduplication keeps only attempt 2.
            metrics_root = root / 'metrics'
            xml_a1 = (
                '<testsuites><testsuite name="test-test-classes.py">'
                '<testcase classname="test-test-classes.py" name="a" time="0.1"/></testsuite></testsuites>'
            )
            xml_a2 = (
                '<testsuites><testsuite name="test-test-classes.py">'
                '<testcase classname="test-test-classes.py" name="a" time="0.1"/>'
                '<testcase classname="test-test-classes.py" name="b" time="0.2"/></testsuite></testsuites>'
            )
            for att, xml, secs in ((1, xml_a1, 10), (2, xml_a2, 7)):
                base_dir = metrics_root / f'validation-base-Linux-501-{att}'
                p = base_dir / 'base-evidence/test-test-classes.py.xml'
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(xml, encoding='utf-8')
                (base_dir / 'base-metrics.jsonl').write_text(json.dumps({
                    'schema': 'af.ci-step/1', 'stage': 'release', 'label': 'base',
                    'started_at': '2026-12-23T00:00:00+00:00', 'elapsed_seconds': secs, 'exit_code': 0,
                }) + '\n')
            deduped = tc._latest_attempt_paths(
                list(metrics_root.glob('validation-base-Linux-*/base-evidence/*.xml')),
                metrics_root,
            )
            self.assertEqual(len(deduped), 1)
            self.assertIn('validation-base-Linux-501-2', str(deduped[0]))
            # Exercise aggregate_metrics end-to-end with multi-attempt base metrics + JUnit.
            single_dir = root / 'single-class'
            art = single_dir / al.receipt_artifact_name('Linux', 'functional', '0', 501, 1)
            tc.write(art / 'class-evidence/receipt.json', self._hosted_receipt(
                plan, platform='Linux', kind='functional', shard_id='0', run_id=501, run_attempt=1, job_id=12,
            ))
            tc.write(art / 'class-evidence/report.json', {'plan': plan, 'classes': {'functional': {'passed': 1}}})
            (art / 'class-metrics.jsonl').write_text(json.dumps({
                'schema': 'af.ci-step/1', 'stage': 'tests', 'label': 'class-functional',
                'started_at': '2026-12-23T00:00:00+00:00', 'elapsed_seconds': 5, 'exit_code': 0,
            }) + '\n')
            agg = tc.aggregate_metrics(plan, single_dir, ['Linux'], metrics_dir=metrics_root)
            self.assertEqual(agg['platforms']['Linux']['base_command_seconds'], 7)
            self.assertEqual(agg['platforms']['Linux']['always_on_functional_test_counts']['executed'], 2)

    def test_remote_reconciliation_pr_target_nobuild_pin_and_check_run_lifecycle(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        base_sha = '9' * 40
        t0 = '2026-12-23T08:00:00+00:00'

        # 1. pull_request_target event extracts PR head SHA, never base branch head_sha.
        shas, trig = al.extract_event_candidate_shas('workflow_run', {
            'action': 'completed',
            'workflow_run': {
                'id': 200, 'name': 'PR report', 'event': 'pull_request_target',
                'head_sha': base_sha, 'run_attempt': 1,
                'pull_requests': [{'number': 7, 'head': {'sha': sha}}],
            },
        })
        self.assertEqual(shas, [sha])
        self.assertEqual(trig['workflow'], 'PR report')

        # 2. publish_check_run PATCHes in_progress, skips identical completed, and POSTs fresh on invalidation.
        calls = []
        existing_checks = []
        hmac_key = 'reconciler-test-secret'
        app_slug = 'af-reconciler'
        trusted_app = {'id': 4242, 'slug': app_slug}

        class StubPublishClient(al.GhApiClient):
            def __init__(self):
                super().__init__('o/r')

            def list_check_runs(self, head_sha, check_name=None):
                return list(existing_checks)

            def _gh_json(self, endpoint, *, method='GET', payload=None):
                calls.append((method, endpoint, payload))
                return {'id': 900 + len(calls)}

        client = StubPublishClient()
        st_in_prog = {
            'schema': al.CANDIDATE_GENERATION_SCHEMA, 'head_sha': sha,
            'candidate_generation': 1, 'generation_digest': '1' * 64,
            'workflows': {}, 'pr_state': None, 'awaiting_workflows': {},
            'verdict_status': 'in_progress', 'verdict_conclusion': None,
            'reason': 'generation_in_progress', 'heartbeat_at': t0,
        }
        st_done = {**st_in_prog, 'verdict_status': 'completed', 'verdict_conclusion': 'success', 'reason': 'verified'}
        st_gen2 = {**st_in_prog, 'candidate_generation': 2, 'generation_digest': '2' * 64}

        existing_checks.append({
            'id': 50, 'name': al.CANONICAL_CHECK_NAME, 'status': 'in_progress',
            'app': trusted_app, 'output': {'summary': ''},
        })
        client.publish_check_run(sha, st_done, [], hmac_key=hmac_key, trusted_app_slug=app_slug)
        self.assertEqual(calls[-1][0], 'PATCH')
        self.assertEqual(calls[-1][1], 'check-runs/50')

        # Completed check with identical state -> idempotent no-op (no extra POST/PATCH).
        existing_checks[:] = [{
            'id': 50, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed',
            'app': trusted_app,
            'output': {'summary': al.encode_generation_marker(st_done, hmac_key=hmac_key)},
        }]
        before = len(calls)
        client.publish_check_run(sha, st_done, [], hmac_key=hmac_key, trusted_app_slug=app_slug)
        self.assertEqual(len(calls), before)

        # Invalidating a completed check back to in_progress MUST POST a fresh check run (never PATCH 422).
        client.publish_check_run(sha, st_gen2, ['rerun started'], hmac_key=hmac_key, trusted_app_slug=app_slug)
        self.assertEqual(calls[-1][0], 'POST')
        self.assertEqual(calls[-1][1], 'check-runs')

        # 3. _reconcile_live_sha finds PR report via check-runs (pull_request_target) and verifies nobuild PRs.
        nobuild_pr = {
            'number': 77, 'state': 'open', 'body': 'pin', 'draft': False,
            'head': {'ref': 'release/pin-v0.16.0-rc.10', 'sha': sha},
            'base': {'sha': base_sha},
            'labels': [{'name': 'nobuild'}],
        }
        published = []

        class LiveStubClient:
            def list_workflows(self):
                return [{'id': 1, 'name': 'CI'}, {'id': 2, 'name': 'PR report'}]

            def list_check_runs(self, head_sha, check_name=None):
                return [{
                    'id': 700, 'name': 'af task report', 'status': 'completed',
                    'conclusion': 'success',
                    'details_url': 'https://github.com/o/r/actions/runs/200/job/700',
                }]

            def list_workflow_runs(self, wf_id, head_sha):
                if wf_id == 1:
                    return [{'id': 100, 'workflow_id': 1, 'name': 'CI', 'run_attempt': 1,
                             'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}]
                # pull_request_target returns [] when filtered by PR head_sha!
                return []

            def get_workflow_run(self, run_id):
                if run_id == 100:
                    return {'id': 100, 'workflow_id': 1, 'name': 'CI', 'event': 'pull_request',
                            'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                            'conclusion': 'success', 'updated_at': t0}
                assert run_id == 200
                return {'id': 200, 'workflow_id': 2, 'name': 'PR report', 'run_attempt': 1,
                        'head_sha': base_sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}

            def list_run_jobs(self, run_id):
                return []

            def list_pull_requests_for_commit(self, head_sha):
                return [nobuild_pr]

            def list_pull_request_files(self, pr_number):
                assert pr_number == 77
                return [{'filename': '.af/af.lock'}]

            def list_all_attempt_jobs(self, run_id, current_attempt):
                return {1: [
                    {'id': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'skipped'},
                    {'id': 2, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 3, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                ]}

            def publish_check_run(self, head_sha, state, diagnostics):
                published.append((head_sha, state, diagnostics))

        res_nobuild = al._reconcile_live_sha(
            LiveStubClient(), sha, hmac_key=hmac_key, trusted_app_slug=app_slug,
        )
        self.assertEqual(res_nobuild['state']['verdict_conclusion'], 'success')
        self.assertEqual(res_nobuild['state']['workflows']['PR report']['run_id'], 200)
        self.assertEqual(len(published), 1)

        # Without nobuild label, skipped resolve must fail closed!
        non_nobuild_pr = {**nobuild_pr, 'labels': []}
        with self.assertRaisesRegex(al.LedgerError, 'does not carry nobuild label'):
            al.verify_nobuild_ledger(
                run_id=100, current_attempt=1,
                jobs_by_attempt=LiveStubClient().list_all_attempt_jobs(100, 1),
                candidate_sha=sha, pr=non_nobuild_pr,
            )

        # 4. _verify_ci_run_remotely rejects tampered plan ZIP, recomputes evidence digests,
        # and enforces independent trusted-main policy matching ci.yml's Linux-only PR matrix.
        plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        plan_zip = self._zip_bytes({'plan.json': json.dumps(plan)})
        plan_digest = al.bytes_sha256(plan_zip)
        base_ev = b'{"step":"base"}\n'
        func_ev = json.dumps({'plan': plan, 'classes': {'functional': {'passed': 1}}}).encode('utf-8')
        base_ev_digest = al.bytes_sha256(f'base-metrics.jsonl\0{len(base_ev)}\0'.encode('utf-8') + base_ev)
        func_ev_digest = al.bytes_sha256(f'report.json\0{len(func_ev)}\0'.encode('utf-8') + func_ev)
        base_r = self._hosted_receipt(
            plan, platform='Linux', kind='base', run_id=100, run_attempt=1, job_id=11,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=base_ev_digest,
        )
        func_r = self._hosted_receipt(
            plan, platform='Linux', kind='functional', run_id=100, run_attempt=1, job_id=12,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=func_ev_digest,
        )
        base_zip = self._zip_bytes({'base-metrics.jsonl': base_ev, 'receipt.json': json.dumps(base_r)})
        func_zip = self._zip_bytes({
            'class-evidence/report.json': func_ev,
            'class-evidence/receipt.json': json.dumps(func_r),
        })

        class RemoteCheckClient:
            def __init__(self, *, tamper_plan=False, extra_receipt=False, tamper_evidence=False):
                self.tamper_plan = tamper_plan
                self.extra_receipt = extra_receipt
                self.tamper_evidence = tamper_evidence
                self._dup_zip_cache = None
                self._tampered_ev_zip_cache = None

            def get_workflow_run(self, run_id):
                return {
                    'id': run_id, 'event': 'pull_request', 'head_sha': sha,
                    'referenced_workflows': [{'path': 'o/r/.github/workflows/validate.yml@refs/pull/1/merge', 'sha': self_outer.SOURCE_SHA}],
                }

            def get_commit(self, commit_sha):
                return {'sha': commit_sha, 'parents': [{'sha': base_sha}, {'sha': sha}]}

            def compare_commits(self, b_sha, h_sha):
                return {'status': 'ahead', 'files': [{'filename': 'crates/af/src/lib.rs'}]}

            def get_commit_harness_digest(self, commit_sha):
                assert commit_sha == base_sha, f'expected trusted base harness digest, got {commit_sha}'
                return self_outer.HARNESS_DIGEST

            def list_all_attempt_jobs(self, run_id, current_attempt):
                return {1: [
                    {'id': 10, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 11, 'run_attempt': 1, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 12, 'run_attempt': 1, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                ]}

            def list_run_artifacts(self, run_id):
                fzip = (
                    self._dup_zip() if self.extra_receipt
                    else self._tampered_ev_zip() if self.tamper_evidence
                    else func_zip
                )
                return [
                    {'id': 1, 'name': al.plan_artifact_name(100, 1), 'expired': False, 'digest': plan_digest,
                     'workflow_run': {'id': 100, 'head_sha': sha}},
                    {'id': 2, 'name': al.receipt_artifact_name('Linux', 'base', '0', 100, 1), 'expired': False,
                     'digest': al.bytes_sha256(base_zip), 'workflow_run': {'id': 100, 'head_sha': sha}},
                    {'id': 3, 'name': al.receipt_artifact_name('Linux', 'functional', '0', 100, 1), 'expired': False,
                     'digest': al.bytes_sha256(fzip), 'workflow_run': {'id': 100, 'head_sha': sha}},
                ]

            def _dup_zip(self):
                if self._dup_zip_cache is None:
                    self._dup_zip_cache = self._parent._zip_bytes({
                        'a/report.json': func_ev,
                        'a/receipt.json': json.dumps(func_r),
                        'b/report.json': func_ev,
                        'b/receipt.json': json.dumps(func_r),
                    })
                return self._dup_zip_cache

            def _tampered_ev_zip(self):
                if self._tampered_ev_zip_cache is None:
                    self._tampered_ev_zip_cache = self._parent._zip_bytes({
                        'class-evidence/report.json': b'{"tampered":true}',
                        'class-evidence/receipt.json': json.dumps(func_r),
                    })
                return self._tampered_ev_zip_cache

            def download_artifact_zip(self, artifact_id):
                if artifact_id == 1:
                    return b'tampered' if self.tamper_plan else plan_zip
                if artifact_id == 2:
                    return base_zip
                if self.extra_receipt:
                    return self._dup_zip()
                if self.tamper_evidence:
                    return self._tampered_ev_zip()
                return func_zip

        self_outer = self
        live_pr = {'head': {'ref': 'feat/x', 'sha': sha}, 'base': {'ref': 'main', 'sha': base_sha},
                   'labels': [{'name': 'test:functional'}]}

        # Clean Linux PR matching live labels succeeds.
        ok_client = RemoteCheckClient()
        ok_client._parent = self
        verdict, err, is_transient = al._verify_ci_run_remotely(ok_client, sha, 100, 1, pr=live_pr)
        self.assertIsNone(err)
        self.assertFalse(is_transient)
        self.assertEqual(verdict['status'], 'verified')

        # Tampered sibling evidence inside receipt ZIP fails closed even with matching ZIP digest!
        tampered_ev_client = RemoteCheckClient(tamper_evidence=True)
        tampered_ev_client._parent = self
        verdict, err, is_transient = al._verify_ci_run_remotely(tampered_ev_client, sha, 100, 1, pr=live_pr)
        self.assertIsNone(verdict)
        self.assertFalse(is_transient)
        self.assertIn('recomputed evidence digest', err)

        # Tampered plan ZIP fails closed with diagnostic message.
        bad_plan_client = RemoteCheckClient(tamper_plan=True)
        bad_plan_client._parent = self
        verdict, err, is_transient = al._verify_ci_run_remotely(bad_plan_client, sha, 100, 1, pr=live_pr)
        self.assertIsNone(verdict)
        self.assertFalse(is_transient)
        self.assertIn('digest mismatch', err)

        # Multiple receipt.json entries in one ZIP fails closed.
        dup_client = RemoteCheckClient(extra_receipt=True)
        dup_client._parent = self
        verdict, err, is_transient = al._verify_ci_run_remotely(dup_client, sha, 100, 1, pr=live_pr)
        self.assertIsNone(verdict)
        self.assertFalse(is_transient)
        self.assertIn('ambiguous multiple receipt.json', err)

        # Independent trusted-main policy refuses candidate plan that drops classes required by live PR labels!
        verdict, err, is_transient = al._verify_ci_run_remotely(
            ok_client, sha, 100, 1,
            pr={'head': {'ref': 'feat/x', 'sha': sha}, 'base': {'ref': 'main', 'sha': base_sha}, 'labels': []},
        )
        self.assertIsNone(verdict)
        self.assertFalse(is_transient)
        self.assertIn('disagrees with independently recomputed trusted main policy', err)

        # release/pin-* PR with Linux-only receipts succeeds because ci.yml invokes validate.yml without release: true.
        verdict, err, is_transient = al._verify_ci_run_remotely(
            ok_client, sha, 100, 1,
            pr={'head': {'ref': 'release/pin-v0.16.0-rc.10', 'sha': sha},
                'base': {'ref': 'main', 'sha': base_sha}, 'labels': [{'name': 'test:functional'}]},
        )
        self.assertIsNone(err)
        self.assertFalse(is_transient)
        self.assertEqual(verdict['status'], 'verified')

    def test_carried_over_jobs_partial_rerun_producer_and_ledger(self):
        al = self.al
        plan = tc.resolve(['release:fast'], 'pr', self.SOURCE_SHA)
        expected_cells = al.expected_cells_for_plan(
            plan, ['Linux'], hosted_checks=tc.catalog()['hosted_checks'],
            include_base=True, include_hosted=True,
        )
        plan_zip = self._zip_bytes({'plan.json': json.dumps(plan)})
        archive_payload = b'carried-over-archive-bytes'
        archive_manifest = {
            'schema': al.ARCHIVE_MANIFEST_SCHEMA,
            'source_sha': self.SOURCE_SHA,
            'plan_sha256': al.plan_digest(plan),
            'archive_sha256': al.bytes_sha256(archive_payload),
        }
        archive_zip = self._zip_bytes({
            'archive-manifest.json': json.dumps(archive_manifest),
            'af-tests.tar.zst': archive_payload,
        })

        # GitHub's attempt-2 listing includes untouched attempt-1 jobs carried over with their
        # original job id and run_attempt == 1, plus the newly rerun e2e job (id=204, run_attempt=2).
        carried_attempt1 = [
            {'id': 100, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
            {'id': 109, 'run_attempt': 1, 'name': 'validation / build-test-archive (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            {'id': 101, 'run_attempt': 1, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            {'id': 102, 'run_attempt': 1, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            {'id': 103, 'run_attempt': 1, 'name': 'validation / class uix (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            {'id': 105, 'run_attempt': 1, 'name': 'validation / container-probes', 'status': 'completed', 'conclusion': 'success'},
        ]
        jobs_by_attempt = {
            1: carried_attempt1 + [
                {'id': 104, 'run_attempt': 1, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'failure'},
            ],
            2: [dict(j) for j in carried_attempt1] + [
                {'id': 204, 'run_attempt': 2, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            ],
        }
        artifacts = [
            self._api_artifact(al.plan_artifact_name(501, 1), artifact_id=7001, digest=al.bytes_sha256(plan_zip)),
            self._api_artifact(al.archive_artifact_name('Linux', 501, 1), artifact_id=7002, digest=al.bytes_sha256(archive_zip)),
        ]

        # 1. Producer resolution MUST resolve attempt 1 (not 2!) for both plan and archive.
        plan_prov = al.resolve_producer_attempt(
            jobs_by_attempt, artifacts, run_id=501, current_attempt=2,
            producer_kind='plan', expected_candidate_sha=self.CANDIDATE_SHA,
        )
        self.assertEqual(plan_prov['producer_attempt'], 1)
        self.assertEqual(plan_prov['job_id'], 100)
        arch_prov = al.resolve_producer_attempt(
            jobs_by_attempt, artifacts, run_id=501, current_attempt=2,
            producer_kind='archive', platform='Linux', expected_candidate_sha=self.CANDIDATE_SHA,
        )
        self.assertEqual(arch_prov['producer_attempt'], 1)
        self.assertEqual(arch_prov['job_id'], 109)

        # 2. Attempt ledger MUST preserve attempt-1 untouched cells and verify e2e at attempt 2.
        cell_specs = [
            ('Linux', 'base', '0', 1, 101),
            ('Linux', 'functional', '0', 1, 102),
            ('Linux', 'uix', '0', 1, 103),
            ('Linux', 'container-probes', '0', 1, 105),
            ('Linux', 'e2e', '0', 2, 204),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            receipts_dir = root / 'receipts'
            for idx, (platform, kind, shard, attempt, job_id) in enumerate(cell_specs, start=1):
                art_name = al.receipt_artifact_name(platform, kind, shard, 501, attempt)
                artifacts.append(self._api_artifact(art_name, artifact_id=8100 + idx))
                ev_dir = receipts_dir / art_name
                ev_dir.mkdir(parents=True, exist_ok=True)
                (ev_dir / 'evidence.json').write_text(json.dumps({'kind': kind, 'attempt': attempt}), encoding='utf-8')
                ev_digest = al.directory_evidence_digest(ev_dir)
                receipt = self._hosted_receipt(
                    plan, platform=platform, kind=kind, shard_id=shard,
                    run_id=501, run_attempt=attempt, job_id=job_id,
                    workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=self.HARNESS_DIGEST,
                    artifact_digest=ev_digest,
                )
                tc.write(ev_dir / 'receipt.json', receipt)

            verdict = al.verify_attempt_ledger(
                run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                jobs_by_attempt=jobs_by_attempt,
                receipt_records=al.discover_receipts(receipts_dir),
                candidate_sha=self.CANDIDATE_SHA,
                workflow_ref_sha=self.WORKFLOW_SHA,
                harness_digest=self.HARNESS_DIGEST,
                artifacts=artifacts,
            )
            self.assertEqual(verdict['status'], 'verified')
            self.assertEqual(verdict['cells']['Linux:base:0']['latest_attempt'], 1)
            self.assertEqual(verdict['cells']['Linux:functional:0']['latest_attempt'], 1)
            self.assertEqual(verdict['cells']['Linux:e2e:0']['latest_attempt'], 2)

            # 3. Carried-over attempt-1 job + a NEW failed attempt-2 job for functional still fails closed!
            bad_rerun = {
                1: jobs_by_attempt[1],
                2: jobs_by_attempt[2] + [
                    {'id': 202, 'run_attempt': 2, 'name': 'validation / class functional (ubuntu-latest)',
                     'status': 'completed', 'conclusion': 'failure'},
                ],
            }
            with self.assertRaisesRegex(al.LedgerError, 'prior attempt receipts are invalidated'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=bad_rerun,
                    receipt_records=al.discover_receipts(receipts_dir),
                    candidate_sha=self.CANDIDATE_SHA,
                    workflow_ref_sha=self.WORKFLOW_SHA,
                    harness_digest=self.HARNESS_DIGEST,
                    artifacts=artifacts,
                )

            # 4. Future run_attempt > listing attempt or conflicting job names for same id fails closed.
            with self.assertRaisesRegex(al.LedgerError, 'exceeding listing attempt'):
                al._collect_normalized_jobs({
                    1: [{'id': 1, 'run_attempt': 2, 'name': 'validation / resolve'}],
                    2: [],
                }, 2)
            with self.assertRaisesRegex(al.LedgerError, 'conflicting job names'):
                al._collect_normalized_jobs({
                    1: [{'id': 1, 'run_attempt': 1, 'name': 'validation / resolve'}],
                    2: [{'id': 1, 'run_attempt': 1, 'name': 'validation / lint'}],
                }, 2)

        # 5. verify_nobuild_ledger also handles carried-over attempt-1 jobs cleanly!
        nobuild_jobs = {
            1: [
                {'id': 1, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'skipped'},
                {'id': 2, 'run_attempt': 1, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'failure'},
                {'id': 3, 'run_attempt': 1, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            ],
            2: [
                {'id': 1, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'skipped'},
                {'id': 22, 'run_attempt': 2, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'success'},
                {'id': 3, 'run_attempt': 1, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
            ],
        }
        nb_verdict = al.verify_nobuild_ledger(
            run_id=501, current_attempt=2, jobs_by_attempt=nobuild_jobs,
            candidate_sha=self.CANDIDATE_SHA, pr={'labels': [{'name': 'nobuild'}]},
        )
        self.assertEqual(nb_verdict['cells']['Linux:lint:0']['latest_attempt'], 2)
        self.assertEqual(nb_verdict['cells']['Linux:check (ubuntu-latest):0']['latest_attempt'], 1)

    def test_resolve_effective_jobs_causality_placeholders_and_dev_release_artifact_checks(self):
        al = self.al
        run_id = 701
        sha = self.CANDIDATE_SHA

        def job(jid, att, name, concl='success', status='completed', head_sha=sha, rid=run_id):
            return {
                'id': jid, 'run_attempt': att, 'name': name,
                'status': status, 'conclusion': concl,
                'head_sha': head_sha, 'run_id': rid,
            }

        base_jobs = {'validation / base (ubuntu-latest)', 'validation / base (macos-latest)'}
        class_jobs = {
            'validation / class functional (ubuntu-latest)',
            'validation / class functional (macos-latest)',
        }
        check_jobs = {'validation / check (ubuntu-latest)', 'validation / check (macos-latest)'}
        required = {'validation / resolve', 'validation / lint'} | base_jobs | class_jobs | check_jobs
        upstream_of_gates = tuple(sorted({'validation / resolve'} | base_jobs | class_jobs))
        causal_deps = {name: ('validation / resolve',) for name in base_jobs | class_jobs}
        for name in {'validation / lint'} | check_jobs:
            causal_deps[name] = upstream_of_gates
        placeholders = {
            'validation / base': base_jobs,
            'validation / classes': class_jobs,
            'validation / check': check_jobs,
        }

        # 1. Partial rerun after base failure on attempt 1 with unexpanded skipped `validation / classes`
        #    placeholder on attempt 1, expanded into concrete class jobs on attempt 2 -> ACCEPTED.
        partial_jobs = {
            1: [
                job(1, 1, 'validation / resolve', 'success'),
                job(2, 1, 'validation / base (ubuntu-latest)', 'failure'),
                job(3, 1, 'validation / base (macos-latest)', 'success'),
                job(4, 1, 'validation / classes', 'skipped'),
                job(5, 1, 'validation / lint', 'skipped'),
                job(6, 1, 'validation / check (ubuntu-latest)', 'skipped'),
                job(7, 1, 'validation / check (macos-latest)', 'skipped'),
            ],
            2: [
                job(1, 1, 'validation / resolve', 'success'),
                job(22, 2, 'validation / base (ubuntu-latest)', 'success'),
                job(3, 1, 'validation / base (macos-latest)', 'success'),
                job(24, 2, 'validation / class functional (ubuntu-latest)', 'success'),
                job(25, 2, 'validation / class functional (macos-latest)', 'success'),
                job(26, 2, 'validation / lint', 'success'),
                job(27, 2, 'validation / check (ubuntu-latest)', 'success'),
                job(28, 2, 'validation / check (macos-latest)', 'success'),
            ],
        }
        effective = al.resolve_effective_jobs(
            partial_jobs,
            current_attempt=2,
            required_jobs=required,
            run_id=run_id,
            expected_head_sha=sha,
            producer_attempts={'validation / resolve': 1},
            causal_dependencies=causal_deps,
            placeholder_expansions=placeholders,
        )
        self.assertEqual(effective['validation / resolve'][0], 1)
        self.assertEqual(effective['validation / base (ubuntu-latest)'][0], 2)
        self.assertEqual(effective['validation / base (macos-latest)'][0], 1)
        self.assertEqual(effective['validation / class functional (ubuntu-latest)'][0], 2)
        self.assertEqual(effective['validation / lint'][0], 2)

        # 2. If a job succeeded on attempt 1 and was skipped on attempt 2, its latest effective
        #    conclusion MUST be 'skipped' (never inherit attempt-1 'success').
        att2_skip = {
            1: [
                job(1, 1, 'validation / resolve', 'success'),
                job(2, 1, 'validation / base (ubuntu-latest)', 'success'),
                job(3, 1, 'validation / base (macos-latest)', 'success'),
                job(4, 1, 'validation / class functional (ubuntu-latest)', 'success'),
                job(5, 1, 'validation / class functional (macos-latest)', 'failure'),
                job(6, 1, 'validation / lint', 'skipped'),
                job(7, 1, 'validation / check (ubuntu-latest)', 'skipped'),
                job(8, 1, 'validation / check (macos-latest)', 'skipped'),
            ],
            2: [
                job(24, 2, 'validation / class functional (ubuntu-latest)', 'skipped'),
                job(25, 2, 'validation / class functional (macos-latest)', 'success'),
                job(26, 2, 'validation / lint', 'success'),
                job(27, 2, 'validation / check (ubuntu-latest)', 'success'),
                job(28, 2, 'validation / check (macos-latest)', 'success'),
            ],
        }
        eff_skip = al.resolve_effective_jobs(
            att2_skip,
            current_attempt=2,
            required_jobs=required,
            run_id=run_id,
            expected_head_sha=sha,
            producer_attempts={'validation / resolve': 1},
            causal_dependencies=causal_deps,
            placeholder_expansions=placeholders,
        )
        self.assertEqual(eff_skip['validation / class functional (ubuntu-latest)'][0], 2)
        self.assertEqual(eff_skip['validation / class functional (ubuntu-latest)'][1]['conclusion'], 'skipped')

        # 3. Causality bound: if `resolve` reran on attempt 2, a downstream job missing from attempt 2
        #    cannot reuse stale attempt-1 success.
        stale_after_resolve = {
            1: [
                job(1, 1, 'validation / resolve', 'success'),
                job(2, 1, 'validation / base (ubuntu-latest)', 'success'),
                job(3, 1, 'validation / base (macos-latest)', 'success'),
                job(4, 1, 'validation / class functional (ubuntu-latest)', 'success'),
                job(5, 1, 'validation / class functional (macos-latest)', 'success'),
                job(6, 1, 'validation / lint', 'success'),
                job(7, 1, 'validation / check (ubuntu-latest)', 'success'),
                job(8, 1, 'validation / check (macos-latest)', 'success'),
            ],
            2: [
                job(21, 2, 'validation / resolve', 'success'),
                job(22, 2, 'validation / base (ubuntu-latest)', 'success'),
                job(23, 2, 'validation / base (macos-latest)', 'success'),
                # validation / class functional (ubuntu-latest) omitted on attempt 2!
                job(25, 2, 'validation / class functional (macos-latest)', 'success'),
                job(26, 2, 'validation / lint', 'success'),
                job(27, 2, 'validation / check (ubuntu-latest)', 'success'),
                job(28, 2, 'validation / check (macos-latest)', 'success'),
            ],
        }
        with self.assertRaisesRegex(al.LedgerError, 'stale downstream job'):
            al.resolve_effective_jobs(
                stale_after_resolve,
                current_attempt=2,
                required_jobs=required,
                run_id=run_id,
                expected_head_sha=sha,
                producer_attempts={'validation / resolve': 2},
                causal_dependencies=causal_deps,
                placeholder_expansions=placeholders,
            )

        # 4. Causality bound: if `base` reran on attempt 2, downstream `validation / check` or
        #    `validation / lint` cannot reuse stale attempt-1 success.
        stale_after_base = {
            1: list(stale_after_resolve[1]),
            2: [
                job(22, 2, 'validation / base (ubuntu-latest)', 'success'),
                job(26, 2, 'validation / lint', 'success'),
                job(27, 2, 'validation / check (ubuntu-latest)', 'success'),
                # validation / check (macos-latest) omitted on attempt 2!
            ],
        }
        with self.assertRaisesRegex(al.LedgerError, 'stale downstream job'):
            al.resolve_effective_jobs(
                stale_after_base,
                current_attempt=2,
                required_jobs=required,
                run_id=run_id,
                expected_head_sha=sha,
                producer_attempts={'validation / resolve': 1},
                causal_dependencies=causal_deps,
                placeholder_expansions=placeholders,
            )

        # 5. Foreign extra job (even skipped on attempt 1) is NEVER ignored as a placeholder.
        foreign_extra = {
            1: partial_jobs[1] + [job(99, 1, 'validation / unknown-extra', 'skipped')],
            2: partial_jobs[2],
        }
        with self.assertRaisesRegex(al.LedgerError, 'unexpected job'):
            al.resolve_effective_jobs(
                foreign_extra,
                current_attempt=2,
                required_jobs=required,
                run_id=run_id,
                expected_head_sha=sha,
                producer_attempts={'validation / resolve': 1},
                causal_dependencies=causal_deps,
                placeholder_expansions=placeholders,
            )

        # 6. Defensive re-verification in dev-release.py:_resolve_validation_plan_artifact on attempt > 1:
        #    rejects None/invalid artifact_id, expired artifact, or foreign workflow_run origin even if
        #    resolve_producer_attempt were mocked/bypassed.
        dr_spec = importlib.util.spec_from_file_location('dev_release_mod', ROOT / 'scripts/dev-release.py')
        dr = importlib.util.module_from_spec(dr_spec)
        dr_spec.loader.exec_module(dr)

        selected = {'id': run_id, 'run_attempt': 2, 'head_sha': sha}
        plan_name = al.plan_artifact_name(run_id, 2)
        valid_art = {
            'id': 9001, 'name': plan_name, 'expired': False,
            'digest': 'sha256:' + 'a' * 64,
            'workflow_run': {'id': run_id, 'head_sha': sha},
        }

        class FakeLedger:
            LedgerError = al.LedgerError
            plan_artifact_name = staticmethod(al.plan_artifact_name)

            def __init__(self, prov):
                self._prov = prov

            def resolve_producer_attempt(self, *args, **kwargs):
                return self._prov

        def make_release(artifacts_list, prov):
            rel = object.__new__(dr.Controller)
            rel.pages = lambda endpoint, key: (
                artifacts_list if key == 'artifacts' else [job(21, 2, 'validation / resolve', 'success')]
            )
            rel._attempt_ledger = lambda: FakeLedger(prov)
            return rel

        good_prov = {'artifact_id': 9001, 'producer_attempt': 2, 'artifact_name': plan_name}
        art_out, prod_att = make_release([valid_art], good_prov)._resolve_validation_plan_artifact(selected)
        self.assertEqual(art_out['id'], 9001)
        self.assertEqual(prod_att, 2)

        for bad_arts, bad_prov, pattern in (
            ([valid_art], {'artifact_id': None, 'producer_attempt': 2, 'artifact_name': plan_name}, 'invalid validation plan provenance'),
            ([{**valid_art, 'expired': True}], good_prov, 'ambiguous or expired'),
            ([{**valid_art, 'workflow_run': {'id': run_id + 1, 'head_sha': sha}}], good_prov, 'foreign validation plan origin'),
            ([{**valid_art, 'workflow_run': {'id': run_id, 'head_sha': 'f' * 40}}], good_prov, 'foreign validation plan origin'),
        ):
            with self.assertRaisesRegex(dr.Refusal, pattern):
                make_release(bad_arts, bad_prov)._resolve_validation_plan_artifact(selected)

        # 7. End-to-end Controller.pr_checks on attempt == 2 exercises producer causality,
        #    superseded `validation / classes` placeholder handling, and attempt-2 skip rejection.
        rel_plan = tc.resolve(['release:fast'], 'release_pr', self.SOURCE_SHA, '0.15.1-rc.4')
        hosted = tc.catalog()['hosted_checks']
        all_required = {'validation / resolve', 'validation / lint'}
        all_required.update(
            f'validation / {j} (ubuntu-latest)'
            for j in ('base', 'check', *(f'class {c}' for c in rel_plan['selected']))
        )
        all_required.update(f'validation / {h}' for h in hosted)

        def expected_concl(name):
            local = name.removeprefix('validation / ')
            return 'skipped' if local in hosted and hosted[local] not in rel_plan['selected'] else 'success'

        def run_pr_checks(jobs_by_att, resolve_att):
            ctrl = object.__new__(dr.Controller)
            ctrl.args = dr.argparse.Namespace(repo='o/r')
            ctrl.state = {'plan': {'source': self.SOURCE_SHA, 'version': '0.15.1-rc.4', 'profile': 'fast',
                                   'policy': {'pr_validation': {'workflow': 'ci.yml'}}}}
            sel = {
                'id': run_id, 'run_attempt': 2, 'head_sha': sha, 'workflow_id': 1,
                'path': '.github/workflows/ci.yml', 'event': 'pull_request',
                'head_branch': 'release/v0.15.1-rc.4', 'pull_requests': [],
                'status': 'completed', 'conclusion': 'success',
            }
            ctrl.validation_policy = lambda source, policy: {'id': 1}
            ctrl.latest_pr_run = lambda pr, wf: sel
            ctrl.validation_plan = lambda s: (rel_plan, valid_art, tc, resolve_att)
            ctrl.api = lambda ep: sel
            ctrl.pages = lambda ep, key: jobs_by_att[int(ep.split('/attempts/')[1].split('/')[0])]
            fake_proc = subprocess.CompletedProcess(['gh'], 0, stdout='[]', stderr='')
            orig_run = dr.subprocess.run
            dr.subprocess.run = lambda *a, **kw: fake_proc
            try:
                return ctrl.pr_checks({'number': 1})
            finally:
                dr.subprocess.run = orig_run

        # 7a. Partial rerun: attempt 1 had failed base + unexpanded skipped `validation / classes`;
        #     attempt 2 reran base + expanded concrete classes + lint/check -> accepted.
        att1_partial = [
            job(1, 1, 'validation / resolve', 'success'),
            job(2, 1, 'validation / base (ubuntu-latest)', 'failure'),
            job(4, 1, 'validation / classes', 'skipped'),
            job(5, 1, 'validation / lint', 'skipped'),
            job(6, 1, 'validation / check (ubuntu-latest)', 'skipped'),
            *[job(10 + idx, 1, f'validation / {h}', expected_concl(f'validation / {h}'))
              for idx, h in enumerate(sorted(hosted))],
        ]
        att2_partial = [
            job(1, 1, 'validation / resolve', 'success'),
            job(22, 2, 'validation / base (ubuntu-latest)', 'success'),
            job(25, 2, 'validation / lint', 'success'),
            job(26, 2, 'validation / check (ubuntu-latest)', 'success'),
            *[job(100 + idx, 2, name, 'success')
              for idx, name in enumerate(sorted(n for n in all_required if n.startswith('validation / class ')))],
        ]
        res_ok = run_pr_checks({1: att1_partial, 2: att2_partial}, resolve_att=1)
        self.assertIsNotNone(res_ok)
        self.assertEqual(res_ok[0]['attempt'], 2)

        # 7b. Stale attempt-1 class job after `resolve` reran on attempt 2 -> refused.
        att1_full = [job(1 + idx, 1, name, expected_concl(name)) for idx, name in enumerate(sorted(all_required))]
        att2_missing_one = [
            job(200 + idx, 2, name, expected_concl(name))
            for idx, name in enumerate(sorted(all_required))
            if name != 'validation / class functional (ubuntu-latest)'
        ]
        with self.assertRaisesRegex(dr.Refusal, 'stale downstream job'):
            run_pr_checks({1: att1_full, 2: att2_missing_one}, resolve_att=2)

        # 7c. Job succeeded on attempt 1 and was skipped on attempt 2 -> refused (no stale inheritance).
        att2_skipped_class = [
            job(300, 2, 'validation / class functional (ubuntu-latest)', 'skipped'),
            job(301, 2, 'validation / lint', 'success'),
            job(302, 2, 'validation / check (ubuntu-latest)', 'success'),
        ]
        with self.assertRaisesRegex(dr.Refusal, 'rejected or skipped release validation'):
            run_pr_checks({1: att1_full, 2: att2_skipped_class}, resolve_att=1)

    def test_provenance_binding_resolve_job_and_recomputed_digests(self):
        al = self.al
        plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        expected_cells = [('Linux', 'functional', '0')]

        # resolve-job ignores carried-over attempt-1 job and returns exact attempt-2 job_id + job_name + harness_digest.
        fixture_jobs = {
            'jobs_by_attempt': {
                '2': [
                    {'id': 102, 'run_attempt': 1, 'name': 'validation / class functional (ubuntu-latest)', 'runner_name': 'r1'},
                    {'id': 202, 'run_attempt': 2, 'name': 'validation / class functional (ubuntu-latest)', 'runner_name': 'r2'},
                ],
            },
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture = root / 'jobs.json'
            fixture.write_text(json.dumps(fixture_jobs), encoding='utf-8')
            gh_env = root / 'gh.env'
            proc = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'resolve-job',
                '--api-fixture', str(fixture), '--run-id', '501', '--run-attempt', '2',
                '--platform', 'Linux', '--kind', 'functional', '--shard-id', '0',
                '--runner-name', 'r2', '--compute-harness-digest', '--github-env', str(gh_env),
            ], capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            env_text = gh_env.read_text(encoding='utf-8')
            self.assertIn('AF_JOB_ID=202\n', env_text)
            self.assertIn('AF_JOB_NAME=validation / class functional (ubuntu-latest)\n', env_text)
            self.assertRegex(env_text, r'AF_HARNESS_DIGEST=sha256:[a-f0-9]{64}\n')

            # emit-receipt auto-resolves job_id, job_name, harness_digest and recomputable directory digest.
            ev_dir = root / al.receipt_artifact_name('Linux', 'functional', '0', 501, 2)
            ev_dir.mkdir(parents=True)
            (ev_dir / 'report.json').write_text('{"ok":1}\n', encoding='utf-8')
            plan_path = root / 'plan.json'
            tc.write(plan_path, plan)
            proc_emit = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'emit-receipt',
                '--api-fixture', str(fixture), '--plan', str(plan_path),
                '--platform', 'Linux', '--kind', 'functional', '--shard-id', '0',
                '--run-id', '501', '--run-attempt', '2',
                '--candidate-sha', self.CANDIDATE_SHA,
                '--workflow-ref-sha', self.WORKFLOW_SHA,
                '--compute-harness-digest', '--evidence-dir', str(ev_dir),
                '--output', str(ev_dir / 'receipt.json'),
            ], capture_output=True, text=True)
            self.assertEqual(proc_emit.returncode, 0, proc_emit.stderr)
            emitted = tc.read(ev_dir / 'receipt.json')
            self.assertEqual(emitted['job_id'], 202)
            self.assertEqual(emitted['job_name'], 'validation / class functional (ubuntu-latest)')
            self.assertRegex(emitted['harness_digest'], r'^sha256:[a-f0-9]{64}$')
            self.assertEqual(emitted['artifact_digest'], al.directory_evidence_digest(ev_dir))

            # Tampering with sibling evidence file on disk fails closed!
            (ev_dir / 'report.json').write_text('{"ok":999}\n', encoding='utf-8')
            jobs_ok = {
                1: [],
                2: [{'id': 202, 'run_attempt': 2, 'name': 'validation / class functional (ubuntu-latest)',
                     'status': 'completed', 'conclusion': 'success'}],
            }
            with self.assertRaisesRegex(al.LedgerError, 'recomputed evidence digest'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=jobs_ok, receipt_records=al.discover_receipts(root),
                    candidate_sha=self.CANDIDATE_SHA,
                    workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=emitted['harness_digest'],
                )

            # Restore file, verify downloaded_zip_digest != API digest fails closed (not self-compared!).
            (ev_dir / 'report.json').write_text('{"ok":1}\n', encoding='utf-8')
            art_name = al.receipt_artifact_name('Linux', 'functional', '0', 501, 2)
            records = al.discover_receipts(root)
            records[0]['downloaded_zip_digest'] = 'sha256:' + '1' * 64
            with self.assertRaisesRegex(al.LedgerError, 'downloaded ZIP digest'):
                al.verify_attempt_ledger(
                    run_id=501, current_attempt=2, plan=plan, expected_cells=expected_cells,
                    jobs_by_attempt=jobs_ok, receipt_records=records,
                    candidate_sha=self.CANDIDATE_SHA,
                    workflow_ref_sha=self.WORKFLOW_SHA, harness_digest=emitted['harness_digest'],
                    artifacts=[self._api_artifact(art_name, artifact_id=55, digest='sha256:' + '2' * 64)],
                )

            # Missing job_id / harness_digest on hosted receipt fails closed!
            for missing_field in ('job_id', 'job_name', 'workflow_ref_sha', 'harness_digest'):
                bad_r = dict(emitted, **{missing_field: None})
                with self.assertRaisesRegex(al.LedgerError, f'missing required provenance field: {missing_field}'):
                    al.validate_receipt(bad_r, hosted=True)

    def test_trust_boundary_hmac_app_identity_transient_errors_pagination_and_merge_admission(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        base_sha = '9' * 40
        t0 = '2026-12-23T08:00:00+00:00'
        t_180m = '2026-12-23T11:00:00+00:00'  # 10,800s == 180m class timeout (< 12,600s default TTL)
        t_220m = '2026-12-23T11:40:00+00:00'  # 13,200s > 12,600s default TTL

        # 1. Default heartbeat TTL (12600s) does NOT prematurely expire a quiet 180-minute class job.
        self.assertGreater(al.DEFAULT_HEARTBEAT_TTL_SECONDS, 180 * 60)
        snap_active = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'in_progress',
                        'conclusion': None, 'updated_at': t0}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
        )
        res_180m = al.reconcile_candidate(None, snap_active, now=t_180m)
        self.assertEqual(res_180m['state']['verdict_status'], 'in_progress')
        self.assertIsNone(res_180m['state']['verdict_conclusion'])
        res_220m = al.reconcile_candidate(res_180m['state'], snap_active, now=t_220m)
        self.assertEqual(res_220m['state']['verdict_conclusion'], 'failure')
        self.assertEqual(res_220m['reason'], 'heartbeat_lease_expired')

        # 2. Transient API error defers as in_progress (never emits false completed/failure!).
        snap_green = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
        )
        res_transient = al.reconcile_candidate(
            None, snap_green, ledger_transient_error='HTTP 503 service unavailable', now=t0,
        )
        self.assertEqual(res_transient['state']['verdict_status'], 'in_progress')
        self.assertIsNone(res_transient['state']['verdict_conclusion'])
        self.assertEqual(res_transient['reason'], 'transient_verification_error')

        class TransientFailClient:
            def list_all_attempt_jobs(self, run_id, current_attempt):
                raise al.TransientApiError('502 bad gateway')

        verdict, err, is_transient = al._verify_ci_run_remotely(TransientFailClient(), sha, 100, 1)
        self.assertIsNone(verdict)
        self.assertTrue(is_transient)
        self.assertIn('502', err)

        # 3. HMAC-authenticated generation marker rejects forged / tampered / unsigned markers.
        hmac_key = 'reconciler-secret-key'
        st = {
            'schema': al.CANDIDATE_GENERATION_SCHEMA, 'head_sha': sha,
            'candidate_generation': 3, 'generation_digest': snap_green['generation_digest'],
            'workflows': {}, 'pr_state': None, 'awaiting_workflows': {},
            'verdict_status': 'completed', 'verdict_conclusion': 'success', 'reason': 'verified',
            'verified_ledger_run_id': 100, 'verified_ledger_attempt': 1, 'heartbeat_at': t0,
        }
        signed_marker = al.encode_generation_marker(st, hmac_key=hmac_key)
        self.assertEqual(al.decode_generation_marker(signed_marker, hmac_key=hmac_key), st)
        with self.assertRaisesRegex(al.LedgerError, 'HMAC'):
            al.decode_generation_marker(signed_marker.replace('"candidate_generation":3', '"candidate_generation":9'), hmac_key=hmac_key)
        with self.assertRaisesRegex(al.LedgerError, 'missing valid HMAC'):
            al.decode_generation_marker(al.encode_generation_marker(st), hmac_key=hmac_key)

        # 4. Untrusted app check-run is ignored by _fetch_authenticated_state; trusted app + HMAC enables sweep fast-path.
        class AuthStateClient:
            def __init__(self, check_runs):
                self.check_runs = check_runs
                self.artifact_downloads = 0

            def list_workflows(self):
                return [{'id': 1, 'name': 'CI'}, {'id': 2, 'name': 'PR report'}]

            def list_check_runs(self, head_sha, check_name=None):
                return list(self.check_runs)

            def list_workflow_runs(self, wf_id, head_sha):
                if wf_id == 1:
                    return [{'id': 100, 'workflow_id': 1, 'name': 'CI', 'run_attempt': 1,
                             'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}]
                return [{'id': 200, 'workflow_id': 2, 'name': 'PR report', 'run_attempt': 1,
                         'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}]

            def list_run_jobs(self, run_id):
                return []

            def list_pull_requests_for_commit(self, head_sha):
                return []

            def list_all_attempt_jobs(self, run_id, current_attempt):
                self.artifact_downloads += 1
                return {1: []}

        # Forged check run from github-actions (when trusted_app_slug='af-reconciler') is ignored!
        forged_client = AuthStateClient([{
            'id': 999, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed', 'conclusion': 'success',
            'app': {'id': 15368, 'slug': 'github-actions'},
            'output': {'summary': al.encode_generation_marker(st)},
        }])
        parsed_state, is_auth = al._fetch_authenticated_state(
            forged_client, sha, hmac_key=hmac_key, trusted_app_slug='af-reconciler',
        )
        self.assertIsNone(parsed_state)
        self.assertFalse(is_auth)

        # Authentic check run from trusted app with valid HMAC skips redundant sweep downloads!
        snap_no_pr = al.build_candidate_snapshot(
            sha,
            {'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                     'conclusion': 'success', 'updated_at': t0}]},
            required_workflows=('CI',),
        )
        st_no_pr = {**st, 'generation_digest': snap_no_pr['generation_digest']}
        trusted_client = AuthStateClient([{
            'id': 1000, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed', 'conclusion': 'success',
            'app': {'id': 4242, 'slug': 'af-reconciler'},
            'output': {'summary': al.encode_generation_marker(st_no_pr, hmac_key=hmac_key)},
        }])
        check_res = al._reconcile_live_sha(
            trusted_client, sha, hmac_key=hmac_key, trusted_app_slug='af-reconciler',
            skip_verified_downloads=True, check_only=True,
        )
        self.assertFalse(check_res['needs_verification'])
        sweep_res = al._reconcile_live_sha(
            trusted_client, sha, hmac_key=hmac_key, trusted_app_slug='af-reconciler',
            skip_verified_downloads=True,
        )
        self.assertEqual(sweep_res['action'], 'noop_verified')
        self.assertEqual(trusted_client.artifact_downloads, 0)

        # 5. list_open_pull_requests paginates past 100 PRs across multiple pages.
        class PagedPrClient(al.GhApiClient):
            def __init__(self):
                super().__init__('o/r')
                self.pages_seen = []

            def _gh_json(self, endpoint, *, method='GET', payload=None):
                self.pages_seen.append(endpoint)
                if endpoint.endswith('&page=1'):
                    return [{'number': i, 'head': {'sha': f'{i:040x}'}} for i in range(1, 101)]
                return [{'number': i, 'head': {'sha': f'{i:040x}'}} for i in range(101, 126)]

        paged = PagedPrClient()
        open_prs = paged.list_open_pull_requests()
        self.assertEqual(len(open_prs), 125)
        self.assertEqual(len(paged.pages_seen), 2)

        # 6. merge-admission CLI subcommand verifies authenticated state + live snapshot + nobuild ledger.
        nobuild_pr = {
            'number': 77, 'state': 'open', 'body': 'pin', 'draft': False,
            'head': {'ref': 'release/pin-v0.16.0-rc.10', 'sha': sha},
            'base': {'ref': 'main', 'sha': base_sha},
            'labels': [{'name': 'nobuild'}],
        }
        snap_nb = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t0}],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                               'conclusion': 'success', 'updated_at': t0}],
            },
            pr=nobuild_pr,
        )
        st_nb = {
            'schema': al.CANDIDATE_GENERATION_SCHEMA, 'head_sha': sha,
            'candidate_generation': 1, 'generation_digest': snap_nb['generation_digest'],
            'workflows': {}, 'pr_state': snap_nb['pr_state'], 'awaiting_workflows': {},
            'verdict_status': 'completed', 'verdict_conclusion': 'success', 'reason': 'verified',
            'verified_ledger_run_id': 100, 'verified_ledger_attempt': 1, 'heartbeat_at': t0,
        }
        with tempfile.TemporaryDirectory() as tmp:
            fix_path = Path(tmp) / 'merge-fixture.json'
            fix_path.write_text(json.dumps({
                'workflows': [{'id': 1, 'name': 'CI'}, {'id': 2, 'name': 'PR report'}],
                'workflow_runs': {
                    '1': [{'id': 100, 'workflow_id': 1, 'name': 'CI', 'run_attempt': 1,
                           'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}],
                    '2': [{'id': 200, 'workflow_id': 2, 'name': 'PR report', 'run_attempt': 1,
                           'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}],
                },
                'check_runs': {
                    sha: [{
                        'id': 500, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed', 'conclusion': 'success',
                        'app': {'id': 4242, 'slug': 'af-reconciler'},
                        'output': {'summary': al.encode_generation_marker(st_nb, hmac_key=hmac_key)},
                    }],
                },
                'pull_requests': [nobuild_pr],
                'pull_request_files': {'77': [{'filename': '.af/af.lock'}]},
                'jobs_by_attempt': {
                    '100': {
                        '1': [
                            {'id': 1, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'skipped'},
                            {'id': 2, 'run_attempt': 1, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'success'},
                            {'id': 3, 'run_attempt': 1, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                        ],
                    },
                },
            }), encoding='utf-8')
            ok_ma = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'merge-admission',
                '--api-fixture', str(fix_path), '--head-sha', sha,
                '--trusted-app-slug', 'af-reconciler', '--state-hmac-key', hmac_key,
            ], capture_output=True, text=True)
            self.assertEqual(ok_ma.returncode, 0, ok_ma.stderr)
            self.assertTrue(json.loads(ok_ma.stdout)['admitted'])

            # Wrong HMAC key fails merge-admission closed!
            bad_ma = subprocess.run([
                sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'merge-admission',
                '--api-fixture', str(fix_path), '--head-sha', sha,
                '--trusted-app-slug', 'af-reconciler', '--state-hmac-key', 'wrong-key',
            ], capture_output=True, text=True)
            self.assertNotEqual(bad_ma.returncode, 0)
            self.assertIn('merge admission refused', bad_ma.stderr)

    def test_dev_release_cross_attempt_plan_and_carried_over_jobs(self):
        al = self.al
        spec = importlib.util.spec_from_file_location('dev_release_b4', ROOT / 'scripts/dev-release.py')
        dr = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(dr)

        sha = self.CANDIDATE_SHA
        plan = tc.resolve(['release:fast'], 'release_pr', self.SOURCE_SHA, '0.16.0-rc.10')
        plan_zip = self._zip_bytes({'plan.json': json.dumps(plan)})
        plan_digest = al.bytes_sha256(plan_zip)
        art1 = {
            'id': 701,
            'name': al.plan_artifact_name(501, 1),
            'expired': False,
            'digest': plan_digest,
            'workflow_run': {'id': 501, 'head_sha': sha},
        }

        class StubController(dr.Controller):
            def __init__(self, jobs_by_attempt, artifacts):
                self._jobs_by_attempt = jobs_by_attempt
                self._artifacts = artifacts

            def pages(self, endpoint, key):
                if endpoint.endswith('/artifacts'):
                    return list(self._artifacts)
                if '/attempts/' in endpoint and endpoint.endswith('/jobs'):
                    att = int(endpoint.split('/attempts/')[1].split('/')[0])
                    return list(self._jobs_by_attempt[att])
                raise AssertionError(f'unexpected endpoint: {endpoint}')

        selected_a2 = {'id': 501, 'run_attempt': 2, 'head_sha': sha}

        # Case 1: Partial rerun (attempt 2) with resolve carried over from attempt 1 (run_attempt=1)
        # resolves attempt 1's validation-plan-501-1 artifact cleanly!
        ctrl_carried = StubController(
            {
                1: [
                    {'id': 10, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 11, 'run_attempt': 1, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'failure'},
                ],
                2: [
                    {'id': 10, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 21, 'run_attempt': 2, 'name': 'validation / class e2e (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                ],
            },
            [art1],
        )
        found = ctrl_carried.validation_plan_artifact(selected_a2)
        self.assertEqual(found['id'], 701)

        # Case 2: Attempt 2 actually reran resolve (run_attempt=2) without uploading attempt-2 plan -> returns None!
        ctrl_reran_resolve = StubController(
            {
                1: [{'id': 10, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'}],
                2: [{'id': 20, 'run_attempt': 2, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'}],
            },
            [art1],
        )
        self.assertIsNone(ctrl_reran_resolve.validation_plan_artifact(selected_a2))

        # Case 3: Attempt 2 reran resolve and failed -> refuses with checks_rejected!
        ctrl_failed_resolve = StubController(
            {
                1: [{'id': 10, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'}],
                2: [{'id': 20, 'run_attempt': 2, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'failure'}],
            },
            [art1],
        )
        with self.assertRaisesRegex(dr.Refusal, 'checks_rejected'):
            ctrl_failed_resolve.validation_plan_artifact(selected_a2)

    def test_reconciler_handles_main_advancement_label_edits_pr_lines_refresh_and_forged_markers(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        base_sha_old = '8' * 40
        base_sha_new = '9' * 40
        t0 = '2026-12-23T08:00:00+00:00'
        t1 = '2026-12-23T08:05:00+00:00'

        def ledger_ok(run_id, attempt):
            return {
                'schema': al.LEDGER_VERDICT_SCHEMA,
                'status': 'verified',
                'run_id': run_id,
                'current_attempt': attempt,
                'candidate_sha': sha,
                'plan_sha256': '1' * 64,
                'cells': {},
            }

        # 1. Unrelated merge advancing main (base.sha changes, base.ref stays 'main') MUST NOT
        # invalidate a green PR or deadlock open PRs.
        pr_base1 = {
            'number': 55, 'body': 'report\n<!-- af-pr-lines:v1 -->\nold\n<!-- /af-pr-lines -->',
            'labels': [{'name': 'release:fast'}],
            'base': {'ref': 'main', 'sha': base_sha_old}, 'draft': False,
        }
        pr_base2 = {**pr_base1, 'base': {'ref': 'main', 'sha': base_sha_new}}
        wfs_green = {
            'CI': [{'id': 100, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                    'conclusion': 'success', 'updated_at': t0}],
            'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                           'conclusion': 'success', 'updated_at': t0}],
        }
        snap1 = al.build_candidate_snapshot(sha, wfs_green, pr=pr_base1)
        res1 = al.reconcile_candidate(None, snap1, ledger_verdict=ledger_ok(100, 1), now=t0)
        self.assertEqual(res1['state']['verdict_conclusion'], 'success')

        snap_main_moved = al.build_candidate_snapshot(sha, wfs_green, pr=pr_base2)
        self.assertEqual(snap_main_moved['generation_digest'], snap1['generation_digest'])
        res_main_moved = al.reconcile_candidate(res1['state'], snap_main_moved, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_main_moved['state']['verdict_conclusion'], 'success')
        self.assertEqual(res_main_moved['state']['candidate_generation'], 1)

        # Retargeting base.ref (main -> release/0.16) DOES invalidate both CI and PR report!
        pr_retarget = {**pr_base1, 'base': {'ref': 'release/0.16', 'sha': base_sha_new}}
        snap_retarget = al.build_candidate_snapshot(sha, wfs_green, pr=pr_retarget)
        res_retarget = al.reconcile_candidate(res1['state'], snap_retarget, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_retarget['state']['verdict_status'], 'in_progress')
        self.assertEqual(set(res_retarget['state']['awaiting_workflows']), {'CI', 'PR report'})

        # 2. Label edit requires CI (NOT PR report) to advance, so it never deadlocks PR report!
        pr_relabeled = {**pr_base1, 'labels': [{'name': 'release:full'}]}
        snap_relabeled = al.build_candidate_snapshot(sha, wfs_green, pr=pr_relabeled)
        res_relabeled = al.reconcile_candidate(res1['state'], snap_relabeled, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_relabeled['state']['verdict_status'], 'in_progress')
        self.assertEqual(set(res_relabeled['state']['awaiting_workflows']), {'CI'})
        # Once CI run 101 passes (while PR report stays at 200), verdict becomes success!
        snap_ci_101 = al.build_candidate_snapshot(
            sha,
            {
                'CI': [{'id': 101, 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                        'conclusion': 'success', 'updated_at': t1}],
                'PR report': wfs_green['PR report'],
            },
            pr=pr_relabeled,
        )
        res_ci_101 = al.reconcile_candidate(res_relabeled['state'], snap_ci_101, ledger_verdict=ledger_ok(101, 1), now=t1)
        self.assertEqual(res_ci_101['state']['verdict_conclusion'], 'success')
        self.assertEqual(res_ci_101['state']['awaiting_workflows'], {})

        # 3. ADR-0270 PR report lines-block auto-refresh while in_progress does NOT deadlock;
        # post-completion edit to the lines block or any edit outside it DOES invalidate!
        snap_pr_running = al.build_candidate_snapshot(
            sha,
            {
                'CI': wfs_green['CI'],
                'PR report': [{'id': 200, 'run_attempt': 1, 'head_sha': sha, 'status': 'in_progress',
                               'conclusion': None, 'updated_at': t0}],
            },
            pr=pr_base1,
        )
        res_running = al.reconcile_candidate(None, snap_pr_running, now=t0)
        pr_lines_refreshed = {
            **pr_base1,
            'body': 'report\n<!-- af-pr-lines:v1 -->\nrefreshed-by-pr-report\n<!-- /af-pr-lines -->',
        }
        snap_pr_done = al.build_candidate_snapshot(sha, wfs_green, pr=pr_lines_refreshed)
        res_refreshed = al.reconcile_candidate(res_running['state'], snap_pr_done, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_refreshed['state']['verdict_conclusion'], 'success')
        self.assertEqual(res_refreshed['state']['awaiting_workflows'], {})

        # Post-completion edit to af-pr-lines block invalidates and awaits PR report > 200!
        pr_lines_post_edit = {
            **pr_base1,
            'body': 'report\n<!-- af-pr-lines:v1 -->\nmanual-edit\n<!-- /af-pr-lines -->',
        }
        snap_post_edit = al.build_candidate_snapshot(sha, wfs_green, pr=pr_lines_post_edit)
        res_post_edit = al.reconcile_candidate(res_refreshed['state'], snap_post_edit, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_post_edit['state']['verdict_status'], 'in_progress')
        self.assertIn('PR report', res_post_edit['state']['awaiting_workflows'])

        # Edit outside af-pr-lines even while PR report was in_progress still awaits a newer run!
        pr_core_edit = {
            **pr_base1,
            'body': 'changed-task-report\n<!-- af-pr-lines:v1 -->\nold\n<!-- /af-pr-lines -->',
        }
        snap_core_edit = al.build_candidate_snapshot(sha, wfs_green, pr=pr_core_edit)
        res_core_edit = al.reconcile_candidate(res_running['state'], snap_core_edit, ledger_verdict=ledger_ok(100, 1), now=t1)
        self.assertEqual(res_core_edit['state']['verdict_status'], 'in_progress')
        self.assertIn('PR report', res_core_edit['state']['awaiting_workflows'])

        # 4. Synthetic merge commit verification accepts main advancing (compare status == 'ahead')
        # and refuses diverged/forged merge bases!
        plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        live_pr = {'head': {'ref': 'feat/x', 'sha': sha}, 'base': {'ref': 'main', 'sha': base_sha_new},
                   'labels': [{'name': 'test:functional'}]}
        trusted_plan, platforms = al.resolve_expected_plan_from_trusted_policy(
            {'event': 'pull_request'},
            head_sha=sha,
            pr=live_pr,
            candidate_plan=plan,
            resolve_fn=tc.resolve,
            event_context_fn=tc.event_context,
            commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha_old}, {'sha': sha}]},
            compare_commits_fn=lambda b, h: {'status': 'ahead'} if (b, h) == (base_sha_old, base_sha_new) else {'status': 'diverged'},
        )
        self.assertEqual(trusted_plan, plan)
        self.assertEqual(platforms, ['Linux'])

        with self.assertRaisesRegex(al.LedgerError, 'is not an ancestor of live PR base'):
            al.resolve_expected_plan_from_trusted_policy(
                {'event': 'pull_request'},
                head_sha=sha,
                pr=live_pr,
                candidate_plan=plan,
                resolve_fn=tc.resolve,
                event_context_fn=tc.event_context,
                commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha_old}, {'sha': sha}]},
                compare_commits_fn=lambda b, h: {'status': 'diverged'},
            )

        # 5. Forged higher-ID check run with invalid HMAC cannot reset or hide authentic state!
        hmac_key = 'reconciler-secret-key'
        authentic_marker = al.encode_generation_marker(res_post_edit['state'], hmac_key=hmac_key)

        class ForgedOverlayClient:
            def list_check_runs(self, head_sha, check_name=None):
                return [
                    {
                        'id': 100, 'name': al.CANONICAL_CHECK_NAME, 'status': 'in_progress',
                        'app': {'id': 4242, 'slug': 'af-reconciler'},
                        'output': {'summary': authentic_marker},
                    },
                    {
                        'id': 999, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed',
                        'conclusion': 'success',
                        'app': {'id': 4242, 'slug': 'af-reconciler'},
                        'output': {'summary': al.encode_generation_marker(res1['state'])},
                    },
                ]

        recovered_state, is_auth = al._fetch_authenticated_state(
            ForgedOverlayClient(), sha, hmac_key=hmac_key, trusted_app_slug='af-reconciler',
        )
        self.assertTrue(is_auth)
        self.assertEqual(recovered_state, res_post_edit['state'])



    def _load_attempt_ledger_mod(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location('attempt_ledger_mod', Path(__file__).resolve().parent / 'attempt-ledger.py')
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod

    def test_regressive_snapshot_blocks_simultaneous_advance_and_sibling_regression(self):
        attempt_ledger = self._load_attempt_ledger_mod()
        cur = {
            'workflows': {
                'CI': {'run_id': 100, 'run_attempt': 2},
                'PR report': {'run_id': 200, 'run_attempt': 2},
            },
            'pr_state': {'state': 'open', 'draft': False},
        }
        # CI advances while PR report regresses
        live_mixed = {
            'workflows': {
                'CI': {'run_id': 100, 'run_attempt': 3},
                'PR report': {'run_id': 200, 'run_attempt': 1},
            },
            'pr_state': {'state': 'open', 'draft': False},
        }
        self.assertTrue(attempt_ledger._is_regressive_snapshot(cur, live_mixed))
        # PR metadata changes while CI regresses
        live_pr_changed = {
            'workflows': {
                'CI': {'run_id': 100, 'run_attempt': 1},
                'PR report': {'run_id': 200, 'run_attempt': 2},
            },
            'pr_state': {'state': 'open', 'draft': True},
        }
        self.assertTrue(attempt_ledger._is_regressive_snapshot(cur, live_pr_changed))

    def test_directory_and_zip_evidence_digest_match_with_prefix_siblings(self):
        import io, zipfile
        attempt_ledger = self._load_attempt_ledger_mod()
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / 'diagnostics').mkdir()
            (root / 'diagnostics' / 'a.txt').write_text('nested\n')
            (root / 'diagnostics.json').write_text('{"ok":true}\n')
            (root / 'diagnostics-extra.txt').write_text('extra\n')
            dir_dig = attempt_ledger.directory_evidence_digest(root)
            buf = io.BytesIO()
            with zipfile.ZipFile(buf, 'w') as zf:
                zf.writestr('diagnostics/a.txt', 'nested\n')
                zf.writestr('diagnostics.json', '{"ok":true}\n')
                zf.writestr('diagnostics-extra.txt', 'extra\n')
                zf.writestr('receipt.json', '{}')
            with zipfile.ZipFile(io.BytesIO(buf.getvalue()), 'r') as zf:
                zip_dig = attempt_ledger.zip_evidence_digest(zf, 'receipt.json')
            self.assertEqual(dir_dig, zip_dig)


    def test_pr_report_self_refresh_intermediate_in_progress_does_not_deadlock(self):
        al = self._load_attempt_ledger_mod()
        pr = {'state': 'open', 'draft': False, 'base_ref': 'main', 'labels_sha256': 'l1', 'body_core_sha256': 'c1', 'body_sha256': 'h1'}
        s1 = {'head_sha': 'a'*40, 'generation_digest': 'g1', 'required_workflows': ['CI', 'PR report'], 'pr_state': dict(pr), 'workflows': {'CI': {'run_id': 100, 'run_attempt': 1, 'status': 'in_progress', 'conclusion': None, 'updated_at': '2026-12-24T10:00:00Z'}, 'PR report': {'run_id': 200, 'run_attempt': 1, 'status': 'in_progress', 'conclusion': None, 'updated_at': '2026-12-24T10:00:00Z'}}}
        r1 = al.reconcile_candidate(None, s1, now='2026-12-24T10:00:05Z')
        s2 = {**s1, 'generation_digest': 'g2', 'pr_state': {**pr, 'body_sha256': 'h2'}}
        r2 = al.reconcile_candidate(r1['state'], s2, now='2026-12-24T10:00:10Z')
        self.assertNotIn('PR report', r2['state'].get('awaiting_workflows', {}))
        s3 = {**s2, 'workflows': {'CI': {'run_id': 100, 'run_attempt': 1, 'status': 'completed', 'conclusion': 'success', 'updated_at': '2026-12-24T10:01:00Z'}, 'PR report': {'run_id': 200, 'run_attempt': 1, 'status': 'completed', 'conclusion': 'success', 'updated_at': '2026-12-24T10:01:00Z'}}}
        r3 = al.reconcile_candidate(r2['state'], s3, now='2026-12-24T10:01:05Z', ledger_verdict={'schema': al.LEDGER_VERDICT_SCHEMA, 'status': 'verified', 'candidate_sha': 'a'*40, 'run_id': 100, 'current_attempt': 1})
        self.assertEqual(r3['state']['verdict_conclusion'], 'success')

    def test_reconciler_derives_platforms_strictly_from_trusted_workflow_policy(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        base_sha = '9' * 40
        release_plan = tc.resolve(['test:functional'], 'release_pr', self.SOURCE_SHA, '0.16.0')
        release_pr = {
            'number': 88,
            'head': {'ref': 'release/v0.16.0', 'sha': sha},
            'base': {'ref': 'main', 'sha': base_sha},
            'labels': [{'name': 'test:functional'}],
        }
        pin_plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        pin_pr = {
            'number': 89,
            'head': {'ref': 'release/pin-v0.16.0', 'sha': sha},
            'base': {'ref': 'main', 'sha': base_sha},
            'labels': [{'name': 'test:functional'}],
        }

        # Against trusted repo workflows (.github/workflows/ci.yml calls validate.yml without release: true),
        # both release/v* and release/pin-* PRs expect Linux-only receipts matching ci.yml 100%.
        resolved_plan, platforms = al.resolve_expected_plan_from_trusted_policy(
            {'event': 'pull_request'},
            head_sha=sha,
            pr=release_pr,
            candidate_plan=release_plan,
            resolve_fn=tc.resolve,
            event_context_fn=tc.event_context,
            commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha}, {'sha': sha}]},
        )
        self.assertEqual(resolved_plan, release_plan)
        self.assertEqual(platforms, ['Linux'])

        resolved_pin, pin_platforms = al.resolve_expected_plan_from_trusted_policy(
            {'event': 'pull_request'},
            head_sha=sha,
            pr=pin_pr,
            candidate_plan=pin_plan,
            resolve_fn=tc.resolve,
            event_context_fn=tc.event_context,
            commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha}, {'sha': sha}]},
        )
        self.assertEqual(resolved_pin, pin_plan)
        self.assertEqual(pin_platforms, ['Linux'])

        # End-to-end _verify_ci_run_remotely accepts Linux-only receipts for a release/v0.16.0 PR.
        plan_zip = self._zip_bytes({'plan.json': json.dumps(release_plan)})
        base_ev = b'{"step":"base"}\n'
        func_ev = json.dumps({'plan': release_plan, 'classes': {'functional': {'passed': 1}}}).encode('utf-8')
        base_r = self._hosted_receipt(
            release_plan, platform='Linux', kind='base', run_id=300, run_attempt=1, job_id=31,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=al.bytes_sha256(f'base-metrics.jsonl\0{len(base_ev)}\0'.encode('utf-8') + base_ev),
        )
        func_r = self._hosted_receipt(
            release_plan, platform='Linux', kind='functional', run_id=300, run_attempt=1, job_id=32,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=al.bytes_sha256(f'report.json\0{len(func_ev)}\0'.encode('utf-8') + func_ev),
        )
        base_zip = self._zip_bytes({'base-metrics.jsonl': base_ev, 'receipt.json': json.dumps(base_r)})
        func_zip = self._zip_bytes({'class-evidence/report.json': func_ev, 'class-evidence/receipt.json': json.dumps(func_r)})

        self_outer = self

        class LinuxOnlyReleasePrClient:
            def get_workflow_run(self, run_id):
                return {'id': run_id, 'event': 'pull_request', 'head_sha': sha}

            def get_commit(self, commit_sha):
                return {'sha': commit_sha, 'parents': [{'sha': base_sha}, {'sha': sha}]}

            def list_pull_request_files(self, pr_number):
                return [{'filename': 'CHANGELOG.md'}]

            def get_commit_harness_digest(self, commit_sha):
                assert commit_sha == base_sha
                return self_outer.HARNESS_DIGEST

            def list_all_attempt_jobs(self, run_id, current_attempt):
                return {1: [
                    {'id': 30, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 31, 'run_attempt': 1, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                    {'id': 32, 'run_attempt': 1, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                ]}

            def list_run_artifacts(self, run_id):
                return [
                    {'id': 1, 'name': al.plan_artifact_name(300, 1), 'expired': False,
                     'digest': al.bytes_sha256(plan_zip), 'workflow_run': {'id': 300, 'head_sha': sha}},
                    {'id': 2, 'name': al.receipt_artifact_name('Linux', 'base', '0', 300, 1), 'expired': False,
                     'digest': al.bytes_sha256(base_zip), 'workflow_run': {'id': 300, 'head_sha': sha}},
                    {'id': 3, 'name': al.receipt_artifact_name('Linux', 'functional', '0', 300, 1), 'expired': False,
                     'digest': al.bytes_sha256(func_zip), 'workflow_run': {'id': 300, 'head_sha': sha}},
                ]

            def download_artifact_zip(self, artifact_id):
                return {1: plan_zip, 2: base_zip, 3: func_zip}[artifact_id]

        verdict, err, is_transient = al._verify_ci_run_remotely(
            LinuxOnlyReleasePrClient(), sha, 300, 1, pr=release_pr,
        )
        self.assertIsNone(err)
        self.assertFalse(is_transient)
        self.assertEqual(verdict['status'], 'verified')

        # When trusted ci.yml explicitly sets `with: release: true`, reconciler requires Linux + macOS.
        with tempfile.TemporaryDirectory() as tmp:
            wf_dir = Path(tmp) / '.github/workflows'
            wf_dir.mkdir(parents=True)
            (wf_dir / 'validate.yml').write_text(
                'name: Validate\non:\n  workflow_call:\n    inputs:\n      release:\n        type: boolean\n        default: false\n',
                encoding='utf-8',
            )
            (wf_dir / 'ci.yml').write_text(
                'name: CI\njobs:\n  validation:\n    uses: ./.github/workflows/validate.yml\n    with:\n      release: true\n',
                encoding='utf-8',
            )
            _, dual_platforms = al.resolve_expected_plan_from_trusted_policy(
                {'event': 'pull_request'},
                head_sha=sha,
                pr=release_pr,
                candidate_plan=release_plan,
                resolve_fn=tc.resolve,
                event_context_fn=tc.event_context,
                commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha}, {'sha': sha}]},
                trusted_workflow_root=tmp,
            )
            self.assertEqual(dual_platforms, ['Linux', 'macOS'])
            verdict_dual, err_dual, _ = al._verify_ci_run_remotely(
                LinuxOnlyReleasePrClient(), sha, 300, 1, pr=release_pr, trusted_workflow_root=tmp,
            )
            self.assertIsNone(verdict_dual)
            self.assertIn("missing job for required cell ('macOS'", err_dual)

            # Dynamic expression in ci.yml fails closed rather than guessing platforms.
            (wf_dir / 'ci.yml').write_text(
                "name: CI\njobs:\n  validation:\n    uses: ./.github/workflows/validate.yml\n    with:\n      release: ${{ startsWith(github.head_ref, 'release/') }}\n",
                encoding='utf-8',
            )
            with self.assertRaisesRegex(al.LedgerError, 'unsupported non-boolean value'):
                al.resolve_expected_plan_from_trusted_policy(
                    {'event': 'pull_request'},
                    head_sha=sha,
                    pr=release_pr,
                    candidate_plan=release_plan,
                    resolve_fn=tc.resolve,
                    event_context_fn=tc.event_context,
                    commit_lookup_fn=lambda s: {'sha': s, 'parents': [{'sha': base_sha}, {'sha': sha}]},
                    trusted_workflow_root=tmp,
                )

    def test_reconciler_fails_closed_on_candidate_modified_validation_or_harness_code(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        base_sha = '9' * 40
        t0 = '2026-12-23T08:00:00+00:00'
        hmac_key = 'reconciler-secret-key'
        app_slug = 'af-reconciler'

        plan = tc.resolve(['test:functional'], 'pr', self.SOURCE_SHA)
        plan_zip = self._zip_bytes({'plan.json': json.dumps(plan)})
        base_ev = b'{"step":"base"}\n'
        func_ev = json.dumps({'plan': plan, 'classes': {'functional': {'passed': 1}}}).encode('utf-8')
        base_r = self._hosted_receipt(
            plan, platform='Linux', kind='base', run_id=400, run_attempt=1, job_id=41,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=al.bytes_sha256(f'base-metrics.jsonl\0{len(base_ev)}\0'.encode('utf-8') + base_ev),
        )
        func_r = self._hosted_receipt(
            plan, platform='Linux', kind='functional', run_id=400, run_attempt=1, job_id=42,
            workflow_ref_sha=self.SOURCE_SHA, harness_digest=self.HARNESS_DIGEST,
            artifact_digest=al.bytes_sha256(f'report.json\0{len(func_ev)}\0'.encode('utf-8') + func_ev),
        )
        base_zip = self._zip_bytes({'base-metrics.jsonl': base_ev, 'receipt.json': json.dumps(base_r)})
        func_zip = self._zip_bytes({'class-evidence/report.json': func_ev, 'class-evidence/receipt.json': json.dumps(func_r)})

        self_outer = self

        def make_client(pr_files, *, base_harness_digest=None, labels=None):
            published = []
            pr_obj = {
                'number': 91, 'state': 'open', 'body': 'report', 'draft': False,
                'head': {'ref': 'feat/tamper', 'sha': sha},
                'base': {'ref': 'main', 'sha': base_sha},
                'labels': [{'name': lbl} for lbl in (labels if labels is not None else ['test:functional'])],
            }

            class CandidateBoundaryClient:
                def list_workflows(self):
                    return [{'id': 1, 'name': 'CI'}, {'id': 2, 'name': 'PR report'}]

                def list_check_runs(self, head_sha, check_name=None):
                    return []

                def list_workflow_runs(self, wf_id, head_sha):
                    if wf_id == 1:
                        return [{'id': 400, 'workflow_id': 1, 'name': 'CI', 'event': 'pull_request',
                                 'run_attempt': 1, 'head_sha': sha, 'status': 'completed',
                                 'conclusion': 'success', 'updated_at': t0}]
                    return [{'id': 500, 'workflow_id': 2, 'name': 'PR report', 'run_attempt': 1,
                             'head_sha': sha, 'status': 'completed', 'conclusion': 'success', 'updated_at': t0}]

                def get_workflow_run(self, run_id):
                    return {'id': run_id, 'event': 'pull_request', 'head_sha': sha}

                def list_run_jobs(self, run_id):
                    return []

                def list_pull_requests_for_commit(self, head_sha):
                    return [pr_obj]

                def list_pull_request_files(self, pr_number):
                    return list(pr_files)

                def get_commit(self, commit_sha):
                    return {'sha': commit_sha, 'parents': [{'sha': base_sha}, {'sha': sha}]}

                def get_commit_harness_digest(self, commit_sha):
                    if commit_sha == base_sha:
                        return base_harness_digest or self_outer.HARNESS_DIGEST
                    # Candidate commit has self-signed matching digest, which MUST NOT be trusted!
                    return self_outer.HARNESS_DIGEST

                def list_all_attempt_jobs(self, run_id, current_attempt):
                    if labels and 'nobuild' in labels:
                        return {1: [
                            {'id': 1, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'skipped'},
                            {'id': 2, 'run_attempt': 1, 'name': 'validation / lint', 'status': 'completed', 'conclusion': 'success'},
                            {'id': 3, 'run_attempt': 1, 'name': 'validation / check (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                        ]}
                    return {1: [
                        {'id': 40, 'run_attempt': 1, 'name': 'validation / resolve', 'status': 'completed', 'conclusion': 'success'},
                        {'id': 41, 'run_attempt': 1, 'name': 'validation / base (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                        {'id': 42, 'run_attempt': 1, 'name': 'validation / class functional (ubuntu-latest)', 'status': 'completed', 'conclusion': 'success'},
                    ]}

                def list_run_artifacts(self, run_id):
                    return [
                        {'id': 1, 'name': al.plan_artifact_name(400, 1), 'expired': False,
                         'digest': al.bytes_sha256(plan_zip), 'workflow_run': {'id': 400, 'head_sha': sha}},
                        {'id': 2, 'name': al.receipt_artifact_name('Linux', 'base', '0', 400, 1), 'expired': False,
                         'digest': al.bytes_sha256(base_zip), 'workflow_run': {'id': 400, 'head_sha': sha}},
                        {'id': 3, 'name': al.receipt_artifact_name('Linux', 'functional', '0', 400, 1), 'expired': False,
                         'digest': al.bytes_sha256(func_zip), 'workflow_run': {'id': 400, 'head_sha': sha}},
                    ]

                def download_artifact_zip(self, artifact_id):
                    return {1: plan_zip, 2: base_zip, 3: func_zip}[artifact_id]

                def publish_check_run(self, head_sha, state, diagnostics, **_kw):
                    published.append((head_sha, state, diagnostics))

            return CandidateBoundaryClient(), pr_obj, published

        # Negative tests: modifying any protected validation workflow, ledger script, or harness file
        # cannot produce a passing reconciled verdict even with well-formed candidate receipts!
        for protected_file in (
            '.github/workflows/validate.yml',
            '.github/workflows/ci.yml',
            'scripts/attempt-ledger.py',
            'scripts/test-classes.py',
            'scripts/performance/perflab/kernel_guard.py',
            'crates/af/build.rs',
        ):
            with self.subTest(protected_file=protected_file):
                client, pr_obj, published = make_client([{'filename': protected_file}])
                verdict, err, is_transient = al._verify_ci_run_remotely(client, sha, 400, 1, pr=pr_obj)
                self.assertIsNone(verdict)
                self.assertFalse(is_transient)
                self.assertIn('modifies protected validation/harness code', err)

                reconciled = al._reconcile_live_sha(
                    client, sha, hmac_key=hmac_key, trusted_app_slug=app_slug,
                )
                self.assertEqual(reconciled['state']['verdict_status'], 'completed')
                self.assertEqual(reconciled['state']['verdict_conclusion'], 'failure')
                self.assertEqual(reconciled['state']['reason'], 'attempt_ledger_unverified')
                self.assertEqual(len(published), 1)
                self.assertEqual(published[0][1]['verdict_conclusion'], 'failure')

        # Even if a candidate modifies a harness-covered file like Cargo.toml (changing harness_digest
        # relative to trusted base), verifying against trusted base's harness_digest fails closed!
        different_base_digest = 'sha256:' + 'f' * 64
        client_cargo, pr_cargo, _ = make_client(
            [{'filename': 'Cargo.toml'}],
            base_harness_digest=different_base_digest,
        )
        verdict, err, is_transient = al._verify_ci_run_remotely(client_cargo, sha, 400, 1, pr=pr_cargo)
        self.assertIsNone(verdict)
        self.assertFalse(is_transient)
        self.assertIn('harness_digest', err)

        # nobuild PR modifying validate.yml ALSO fails closed!
        client_nb, pr_nb, _ = make_client(
            [{'filename': '.github/workflows/validate.yml'}],
            labels=['nobuild'],
        )
        verdict_nb, err_nb, is_transient_nb = al._verify_ci_run_remotely(client_nb, sha, 400, 1, pr=pr_nb)
        self.assertIsNone(verdict_nb)
        self.assertFalse(is_transient_nb)
        self.assertIn('modifies protected validation/harness code', err_nb)

    def test_reconciler_requires_dedicated_publisher_identity_and_hmac_without_github_token_fallback(self):
        al = self.al
        sha = self.CANDIDATE_SHA
        t0 = '2026-12-23T08:00:00+00:00'

        # Workflow must never fall back to github.token and must fail closed when secrets/vars are absent.
        reconcile_yml = (ROOT / '.github/workflows/reconcile-checks.yml').read_text(encoding='utf-8')
        self.assertNotIn('github.token', reconcile_yml)
        self.assertNotIn('GITHUB_TOKEN', reconcile_yml)
        self.assertNotIn('checks: write', reconcile_yml)
        self.assertIn('GH_TOKEN: ${{ secrets.AF_RECONCILER_TOKEN }}', reconcile_yml)
        self.assertIn('secrets.AF_RECONCILER_TOKEN is required', reconcile_yml)
        self.assertIn('secrets.AF_RECONCILER_STATE_KEY is required', reconcile_yml)

        st = {
            'schema': al.CANDIDATE_GENERATION_SCHEMA, 'head_sha': sha,
            'candidate_generation': 1, 'generation_digest': '1' * 64,
            'workflows': {}, 'pr_state': None, 'awaiting_workflows': {},
            'verdict_status': 'completed', 'verdict_conclusion': 'success',
            'reason': 'verified', 'heartbeat_at': t0,
        }

        class DummyClient(al.GhApiClient):
            def __init__(self):
                super().__init__('o/r')

            def list_check_runs(self, head_sha, check_name=None):
                return [{
                    'id': 1, 'name': al.CANONICAL_CHECK_NAME, 'status': 'completed',
                    'conclusion': 'success', 'app': {'id': 15368, 'slug': 'github-actions'},
                    'output': {'summary': al.encode_generation_marker(st)},
                }]

            def _gh_json(self, endpoint, *, method='GET', payload=None):
                raise AssertionError('must fail closed before calling GitHub API')

        dummy = DummyClient()
        invalid_trust_configs = [
            ('missing_all', {'hmac_key': None, 'trusted_app_slug': None, 'trusted_app_id': None}),
            ('missing_hmac', {'hmac_key': None, 'trusted_app_slug': 'af-reconciler', 'trusted_app_id': None}),
            ('missing_publisher', {'hmac_key': 'secret', 'trusted_app_slug': None, 'trusted_app_id': None}),
            ('github_actions_slug', {'hmac_key': 'secret', 'trusted_app_slug': 'github-actions', 'trusted_app_id': None}),
            ('github_actions_id', {'hmac_key': 'secret', 'trusted_app_slug': None, 'trusted_app_id': 15368}),
        ]
        for label, cfg in invalid_trust_configs:
            with self.subTest(config=label):
                with self.assertRaises(al.LedgerError):
                    al._fetch_authenticated_state(dummy, sha, **cfg)
                with self.assertRaises(al.LedgerError):
                    dummy.publish_check_run(sha, st, [], **cfg)
                with self.assertRaises(al.LedgerError):
                    al._reconcile_live_sha(dummy, sha, **cfg)

        # CLI `reconcile` and `merge-admission` fail closed without dedicated publisher identity,
        # HMAC key, or GH_TOKEN (for live --repo mode).
        clean_env = {k: v for k, v in os.environ.items()
                     if k not in ('GH_TOKEN', 'AF_RECONCILER_STATE_KEY', 'AF_RECONCILER_APP_SLUG', 'AF_RECONCILER_APP_ID')}
        missing_auth = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'reconcile',
             '--repo', 'o/r', '--head-sha', sha],
            capture_output=True, text=True, env=clean_env,
        )
        self.assertNotEqual(missing_auth.returncode, 0)
        self.assertIn('AF_RECONCILER_STATE_KEY', missing_auth.stderr)

        missing_token = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'reconcile',
             '--repo', 'o/r', '--head-sha', sha,
             '--state-hmac-key', 'secret', '--trusted-app-slug', 'af-reconciler'],
            capture_output=True, text=True, env=clean_env,
        )
        self.assertNotEqual(missing_token.returncode, 0)
        self.assertIn('AF_RECONCILER_TOKEN', missing_token.stderr)

        forged_app_cli = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/attempt-ledger.py'), 'merge-admission',
             '--repo', 'o/r', '--head-sha', sha,
             '--state-hmac-key', 'secret', '--trusted-app-slug', 'github-actions'],
            capture_output=True, text=True, env=clean_env,
        )
        self.assertNotEqual(forged_app_cli.returncode, 0)
        self.assertIn('never github-actions', forged_app_cli.stderr)

    def test_safe_zip_members_rejects_noncanonical_dot_prefix(self):
        import io, zipfile
        al = self._load_attempt_ledger_mod()
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, 'w') as zf:
            zf.writestr('./af-tests.tar.zst', 'evil')
        with zipfile.ZipFile(io.BytesIO(buf.getvalue()), 'r') as zf:
            with self.assertRaises(al.LedgerError):
                al._safe_zip_members(zf, 1024 * 1024)


class StrictFlakesAndOfflineIsolation(unittest.TestCase):
    sha = 'a' * 40
    held = 'af::it cli_surface::usage_errors_name_only_the_failing_command'

    @staticmethod
    def load_script(name, filename):
        spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / filename)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def quarantine_entry(self, **overrides):
        entry = {'state': 'quarantined', 'since': '2026-10-20', 'expires': '2026-11-03',
                 'evidence': ['gate-flake-1'], 'issue': 466}
        entry.update(overrides)
        return entry

    def test_merge_group_context_and_strict_flake_contexts_cover_all_release_contexts(self):
        self.assertIn('merge_group', tc.CONTEXTS)
        expected_strict = {'release_pr', 'release', 'tagged_release', 'tagged_release_pr', 'merge_group'}
        self.assertEqual(set(tc.STRICT_FLAKE_CONTEXTS), expected_strict)
        # Every release and merge_group context in CONTEXTS enables strict flakes;
        # ordinary PR, gate, and local contexts do not unless explicitly requested.
        for context in tc.CONTEXTS:
            version = '1.2.3-rc.1' if context in tc.TAGGED_CONTEXT.values() else None
            plan = tc.resolve([], context, self.sha, version)
            expected = context in expected_strict
            self.assertEqual(tc.strict_flakes_enabled(plan), expected, context)
            self.assertTrue(tc.strict_flakes_enabled(plan, strict_flakes=True), context)
        # merge_group defaults to FAST and parses merge_group webhook payloads (v4 schema).
        mg_plan = tc.resolve([], 'merge_group', self.sha)
        self.assertEqual(mg_plan['selected'], tc.FAST)
        self.assertEqual(tc.validate_plan(mg_plan), mg_plan)
        mg_event = {'merge_group': {'head_sha': self.sha, 'base_ref': 'refs/heads/main'}}
        self.assertEqual(tc.event_context(mg_event), 'merge_group')
        self.assertEqual(tc.event_labels(mg_event), [])
        tc.check_release_pr(mg_event)
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / 'plan.json'
            subprocess.run([sys.executable, str(ROOT / 'scripts/test-classes.py'), 'plan',
                            '--context', 'merge_group', '--sha', self.sha, '--output', str(output)],
                           check=True, capture_output=True)
            self.assertEqual(tc.read(output), mg_plan)
        tc.schema_parity()

    def test_run_class_propagates_strict_flakes_and_diagnostics_dir_by_context(self):
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        for context, version, expect_strict in (
            ('pr', None, False),
            ('gate', None, False),
            ('local', None, False),
            ('release_pr', None, True),
            ('merge_group', None, True),
            ('release', None, True),
            ('tagged_release', '1.2.3', True),
            ('tagged_release_pr', '1.2.3-rc.1', True),
        ):
            with self.subTest(context=context), tempfile.TemporaryDirectory() as tmp:
                out = Path(tmp) / 'out'
                plan = tc.resolve(['test:uix'], context, self.sha, version)
                recorded_commands = []

                def fake_call(command, label, stage='tests'):
                    recorded_commands.append((label, list(command)))
                    if label == 'class-build':
                        tc.write(out / 'nextest-list.json', fixture)
                    elif label == 'rust-uix':
                        shared = Path(tmp) / 'shared-junit.xml'
                        shared.write_text(
                            '<?xml version="1.0" encoding="UTF-8"?>\n'
                            '<testsuites name="nextest-run" tests="1">\n'
                            '  <testsuite name="af::it" tests="1">\n'
                            '    <testcase classname="af::it" '
                            'name="cli_surface::usage_errors_name_only_the_failing_command" '
                            'time="0.1"/>\n'
                            '  </testsuite>\n'
                            '</testsuites>\n'
                        )
                        (Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'store/ci').mkdir(
                            parents=True, exist_ok=True)
                        shutil.copyfile(
                            shared, Path(os.environ['AF_GATE_NEXTEST_RUN']) / 'store/ci/junit.xml')

                with mock.patch.dict(os.environ, {'AF_GATE_NEXTEST_RUN': str(Path(tmp) / 'run')}), \
                        mock.patch.object(tc, 'audit_source'), \
                        mock.patch.object(tc, 'call', side_effect=fake_call):
                    tc.run_class(plan, 'uix', out, 4)
                rust_cmds = [cmd for label, cmd in recorded_commands if label == 'rust-uix']
                self.assertEqual(len(rust_cmds), 1)
                cmd = rust_cmds[0]
                self.assertIn('--diagnostics-dir', cmd)
                self.assertEqual(
                    cmd[cmd.index('--diagnostics-dir') + 1],
                    str(out.resolve() / 'diagnostics' / 'first-failure' / 'rust-uix'),
                )
                self.assertEqual('--strict-flakes' in cmd, expect_strict, (context, cmd))

    def test_stable_and_full_release_disallow_active_quarantine_before_partition_and_aggregate(self):
        fixture = tc.read(ROOT / 'fixtures/test-classes/inventory.json')
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        qpath = Path(tmp.name) / 'test-quarantine.json'
        tc.write(qpath, {'schema': 'af.test-quarantine/1',
                         'tests': {self.held: self.quarantine_entry()}})
        disallowed_plans = [
            tc.resolve([], 'tagged_release', self.sha, '1.2.3'),
            tc.resolve([], 'tagged_release_pr', self.sha, '1.2.3'),
            tc.resolve([], 'release_pr', self.sha, '1.2.3'),
            tc.resolve(['release:fast'], 'release', self.sha, '1.2.3'),
            tc.resolve(['release:full'], 'release', self.sha),
            tc.resolve(['release:full'], 'release_pr', self.sha),
            tc.resolve(['release:full'], 'merge_group', self.sha),
        ]
        allowed_plans = [
            tc.resolve([], 'pr', self.sha),
            tc.resolve(['release:full'], 'pr', self.sha),
            tc.resolve([], 'tagged_release_pr', self.sha, '1.2.3-rc.1'),
            tc.resolve(['release:fast'], 'release_pr', self.sha),
            tc.resolve([], 'release_pr', self.sha, '1.2.3-rc.1'),
        ]
        with mock.patch.object(tc, 'QUARANTINE', qpath), \
                mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': '2026-10-29'}):
            for plan in disallowed_plans:
                with self.subTest(disallowed=(plan['context'], plan['profile'], plan['version'])):
                    self.assertTrue(tc.quarantine_disallowed(plan))
                    with self.assertRaisesRegex(ValueError, 'disallowed.*fix:'):
                        tc.partition(fixture, plan=plan)
                    with self.assertRaisesRegex(ValueError, 'disallowed.*fix:'):
                        tc.aggregate(plan, {})
                    with self.assertRaisesRegex(ValueError, 'disallowed.*fix:'):
                        tc.report(plan, [])
                    with mock.patch.object(tc, 'audit_source'), \
                            self.assertRaisesRegex(ValueError, 'disallowed.*fix:'):
                        tc.run_class(plan, plan['selected'][0], Path(tmp.name) / 'out', 4)
            for plan in allowed_plans:
                with self.subTest(allowed=(plan['context'], plan['profile'], plan['version'])):
                    self.assertFalse(tc.quarantine_disallowed(plan))
                    entries = tc.partition(fixture, plan=plan)
                    self.assertTrue(any(e['class'] == tc.QUARANTINED for e in entries))
            # Direct nextest-gate entry enforces plan quarantine policy and strict-flakes.
            stable_plan_path = Path(tmp.name) / 'stable-plan.json'
            tc.write(stable_plan_path, disallowed_plans[0])
            with mock.patch.object(sys, 'argv', ['test-classes.py', 'nextest-gate', '--plan',
                                                 str(stable_plan_path), '--', '--profile', 'ci']), \
                    mock.patch.object(tc.os, 'execv') as execv:
                with self.assertRaisesRegex(ValueError, 'disallowed.*fix:'):
                    tc.main()
                execv.assert_not_called()
            rc_plan_path = Path(tmp.name) / 'rc-plan.json'
            tc.write(rc_plan_path, tc.resolve([], 'tagged_release_pr', self.sha, '1.2.3-rc.1'))
            with mock.patch.object(sys, 'argv', ['test-classes.py', 'nextest-gate', '--plan',
                                                 str(rc_plan_path), '--offline',
                                                 '--diagnostics-dir', tmp.name, '--',
                                                 '--profile', 'ci']), \
                    mock.patch.object(tc.os, 'execv') as execv:
                tc.main()
            _, command = execv.call_args.args
            self.assertIn('--strict-flakes', command)
            self.assertIn('--offline', command)
            self.assertIn('--diagnostics-dir', command)
            self.assertIn('-E', command)
        # Expired quarantine entries fail closed before partition and aggregation even on RC/fast.
        with mock.patch.object(tc, 'QUARANTINE', qpath), \
                mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': '2026-11-04'}):
            rc_plan = tc.resolve([], 'tagged_release_pr', self.sha, '1.2.3-rc.1')
            with self.assertRaisesRegex(ValueError, 'expired on 2026-11-03'):
                tc.partition(fixture, plan=rc_plan)
            with self.assertRaisesRegex(ValueError, 'expired on 2026-11-03'):
                tc.aggregate(rc_plan, {})

    def test_nextest_gate_first_failure_diagnostics_isolated_from_junit_discovery_and_strict_exits_100(self):
        gate = self.load_script('nextest_gate_b3', 'nextest-gate.py')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out = root / 'out'
            out.mkdir()
            run_dir = root / 'run'
            junit = run_dir / 'store' / 'ci' / 'junit.xml'
            junit.parent.mkdir(parents=True)
            junit.write_text(
                '<?xml version="1.0" encoding="UTF-8"?>\n'
                '<testsuites name="nextest-run" tests="2" failures="1">\n'
                '  <testsuite name="af::it" tests="2">\n'
                '    <testcase classname="af::it" name="cli_surface::help_lists_every_command" '
                'time="0.10"/>\n'
                '    <testcase classname="af::it" '
                'name="cli_surface::usage_errors_name_only_the_failing_command" time="0.20">'
                '<failure message="parallel flake">timed out under contention</failure>'
                '<system-err>worker stderr</system-err></testcase>\n'
                '  </testsuite>\n'
                '</testsuites>\n'
            )

            def settle(strict):
                diagnostics = io.StringIO()
                with (redirect_stdout(diagnostics), redirect_stderr(diagnostics),
                      mock.patch.dict(os.environ, {'AF_GATE_TEST_REPORT': str(root / 'fixture.jsonl')}),
                      mock.patch.object(gate, 'isolated_runner',
                                        return_value=lambda _test, _sec: True)):
                    code = gate.settle_failures(
                        gate.TESTS_FAILED, ['--profile', 'ci', '--test-threads', '4'],
                        run_dir, junit, strict_flakes=strict, diagnostics_dir=out)
                self.assertIn(f'flaky: {self.held}', diagnostics.getvalue().splitlines())
                self.assertEqual('strict-flakes: failing gate (exit 100)' in diagnostics.getvalue(),
                                 strict)
                return code

            self.assertEqual(settle(strict=True), 100)
            self.assertEqual(settle(strict=False), 0)
            # First-failure artifacts live under out/diagnostics/first-failure/, never out/*.xml.
            diag_junit = out / 'diagnostics' / 'first-failure' / 'junit.xml'
            diag_evidence = out / 'diagnostics' / 'first-failure' / 'flake-evidence.json'
            self.assertTrue(diag_junit.is_file())
            self.assertTrue(diag_evidence.is_file())
            self.assertEqual(list(out.glob('*.xml')), [])
            # Copy one authoritative shard XML to out/rust.xml and confirm tc.report() sees only it.
            shutil.copyfile(junit, out / 'rust.xml')
            plan = tc.resolve(['test:uix'], 'release_pr', self.sha)
            reported = tc.report(plan, sorted(out.glob('*.xml')))
            self.assertEqual(len(reported['junit_runs']), 1)
            self.assertEqual(reported['classes']['uix']['count'], 2)
            # Re-verify strict evidence JSON payload structure.
            self.assertEqual(settle(strict=True), 100)
            evidence = tc.read(diag_evidence)
            self.assertEqual(evidence['schema'], 'af.flake-evidence/1')
            self.assertTrue(evidence['strict_flakes'])
            self.assertEqual(evidence['exit_code'], 100)
            self.assertEqual(evidence['first_failure_junit'], 'junit.xml')
            self.assertEqual(evidence['failed_twice'], [])
            self.assertEqual(len(evidence['flaky']), 1)
            self.assertEqual(evidence['flaky'][0]['name'], self.held)
            self.assertIn('timed out under contention', evidence['flaky'][0]['output'])

    def test_nextest_toml_defines_resource_groups_and_ci_overrides(self):
        report_mod = self.load_script('test_time_report_b3', 'test-time-report.py')
        config_path = ROOT / '.config/nextest.toml'
        parsed = report_mod.parse_toml(config_path.read_text(encoding='utf-8'), config_path)
        self.assertEqual(parsed['test-groups'], {
            'heavy-publish': {'max-threads': 1},
            'heavy-process': {'max-threads': 2},
            'heavy-store': {'max-threads': 2},
        })
        ci_overrides = parsed['profile']['ci']['overrides']
        by_group = {entry['test-group']: entry['filter'] for entry in ci_overrides}
        self.assertEqual(set(by_group), {'heavy-publish', 'heavy-process', 'heavy-store'})
        self.assertIn('binary_id(=af-runtime::perf_probe)', by_group['heavy-publish'])
        self.assertIn('scenario::performance::', by_group['heavy-publish'])
        for mod in ('task_heavy::', 'task_starters::', 'task_agent_loop::', 'fleet::'):
            self.assertIn(mod, by_group['heavy-process'])
        self.assertIn('binary_id(=af-store)', by_group['heavy-store'])
        # Exclusive patterns continue to cover only the 14 num-test-threads tests.
        patterns = report_mod.exclusive_patterns(config_path, True)
        self.assertEqual(len(patterns), 14)

    def test_offline_isolation_wrapper_platforms_and_fail_closed_contracts(self):
        iso = self.load_script('offline_isolation_b3', 'offline-isolation.py')
        with tempfile.TemporaryDirectory() as tmp:
            proc_net = Path(tmp) / 'proc_net'
            proc_net.mkdir()
            # 1. Linux host with eth0 + working unshare -> wraps in non-root --_exec-in-netns.
            (proc_net / 'dev').write_text(
                'Inter-|   Receive | Transmit\n'
                ' face |bytes packets|bytes packets\n'
                '    lo: 0 0 0 0\n'
                '  eth0: 0 0 0 0\n'
            )
            (proc_net / 'route').write_text('Iface\tDestination\tGateway\neth0\t00000000\t0100000A\n')
            plan = iso.resolve_isolation(
                ['cargo', 'nextest', 'run'],
                platform='linux',
                which=lambda tool: f'/usr/bin/{tool}',
                proc_net=proc_net,
                probe_unshare_fn=lambda _bin: (True, 'ok'),
            )
            self.assertEqual(plan['backend'], 'linux-unshare')
            self.assertEqual(plan['argv'][:4], [
                sys.executable, str(iso.SCRIPT_PATH), '--_exec-in-netns', '--',
            ])
            self.assertEqual(plan['argv'][4:], ['cargo', 'nextest', 'run'])
            self.assertNotIn('-rn', plan['argv'])
            self.assertEqual(plan['env']['AF_SELF_OFFLINE'], '1')
            self.assertEqual(plan['env']['AF_OFFLINE_ISOLATION'], '1')

            # 2. Linux host with eth0 + failing unshare -> FAILS CLOSED (never silent env fallback).
            with self.assertRaisesRegex(iso.OfflineIsolationError, 'unshare.*failed'):
                iso.resolve_isolation(
                    ['cargo', 'nextest', 'run'],
                    platform='linux',
                    which=lambda tool: f'/usr/bin/{tool}',
                    proc_net=proc_net,
                    probe_unshare_fn=lambda _bin: (False, 'Operation not permitted'),
                )

            # 3. Linux already inside a verified loopback-only netns (--network=none).
            (proc_net / 'dev').write_text(
                'Inter-|   Receive | Transmit\n'
                ' face |bytes packets|bytes packets\n'
                '    lo: 0 0 0 0\n'
            )
            (proc_net / 'route').write_text('Iface\tDestination\tGateway\n')
            (proc_net / 'ipv6_route').write_text(
                '00000000000000000000000000000001 80 0 0 0 0 0 0 0 lo\n'
            )
            netns_plan = iso.resolve_isolation(
                ['cargo', 'nextest', 'run'],
                platform='linux',
                which=lambda _tool: None,
                proc_net=proc_net,
            )
            self.assertEqual(netns_plan['backend'], 'linux-existing-loopback-netns')
            self.assertEqual(netns_plan['argv'], ['cargo', 'nextest', 'run'])

            # 4. macOS sandbox-exec wraps with outbound-deny Seatbelt profile permitting localhost.
            mac_plan = iso.resolve_isolation(
                ['cargo', 'nextest', 'run'],
                platform='darwin',
                which=lambda tool: '/usr/bin/sandbox-exec' if tool == 'sandbox-exec' else None,
                probe_sandbox_fn=lambda _bin: (True, 'ok'),
            )
            self.assertEqual(mac_plan['backend'], 'darwin-sandbox-exec')
            self.assertEqual(mac_plan['argv'][:3], ['/usr/bin/sandbox-exec', '-p', iso.MACOS_SBPL_PROFILE])
            self.assertIn('(deny network-outbound (remote ip "*:*"))', iso.MACOS_SBPL_PROFILE)
            self.assertIn('(allow network-outbound (remote ip "localhost:*"))', iso.MACOS_SBPL_PROFILE)
            self.assertEqual(mac_plan['argv'][3:], ['--', 'cargo', 'nextest', 'run'])

            # 5. Unsupported OS fails closed; empty-string non-executable args are preserved;
            # --check rejects extra command arguments.
            with self.assertRaisesRegex(iso.OfflineIsolationError, 'unsupported'):
                iso.resolve_isolation(['cargo', 'nextest', 'run'], platform='win32')
            empty_arg_plan = iso.resolve_isolation(
                ['python3', '-c', 'pass', ''],
                platform='linux',
                which=lambda _tool: None,
                proc_net=proc_net,
            )
            self.assertEqual(empty_arg_plan['argv'], ['python3', '-c', 'pass', ''])
            self.assertEqual(iso.main(['--check', '--', '/usr/bin/true']), 2)

        # 6. End-to-end execution check on the current host when isolation is available:
        # loopback bind must succeed, outbound TCP connect to a non-loopback IP must fail,
        # non-root UID/capabilities/EACCES semantics must be preserved, and worker-admission's
        # /tmp ownership verification must still succeed under the user namespace.
        check = subprocess.run([sys.executable, str(ROOT / 'scripts/offline-isolation.py'), '--check'],
                               capture_output=True, text=True)
        if check.returncode == 0:
            host_uid = os.getuid()
            host_euid = os.geteuid()
            probe_code = (
                'import importlib.util, os, pathlib, socket, sys, tempfile\n'
                'assert os.environ.get("AF_SELF_OFFLINE") == "1"\n'
                'assert os.environ.get("AF_OFFLINE_ISOLATION") == "1"\n'
                f'assert os.getuid() == {host_uid}, f"uid changed: {{os.getuid()}}"\n'
                f'assert os.geteuid() == {host_euid}, f"euid changed: {{os.geteuid()}}"\n'
                'if sys.platform.startswith("linux") and os.geteuid() != 0:\n'
                '    status = pathlib.Path("/proc/self/status").read_text(encoding="utf-8")\n'
                '    caps = dict(line.split(":", 1) for line in status.splitlines() if ":" in line)\n'
                '    assert caps["CapEff"].strip() == "0000000000000000", f"CapEff leaked: {caps[\'CapEff\']}"\n'
                '    with tempfile.NamedTemporaryFile(delete=False) as tf:\n'
                '        p = tf.name\n'
                '    try:\n'
                '        os.chmod(p, 0)\n'
                '        try:\n'
                '            open(p, "rb").read()\n'
                '            raise AssertionError("chmod 000 succeeded; CAP_DAC_OVERRIDE leaked")\n'
                '        except PermissionError:\n'
                '            pass\n'
                '    finally:\n'
                '        os.chmod(p, 0o600)\n'
                '        os.unlink(p)\n'
                f'    spec = importlib.util.spec_from_file_location("wa", {str(ROOT / "scripts/worker-admission.py")!r})\n'
                '    wa = importlib.util.module_from_spec(spec)\n'
                '    spec.loader.exec_module(wa)\n'
                '    wa._verify_directory_safety(pathlib.Path(os.path.realpath("/tmp")), require_root=True)\n'
                's = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n'
                's.bind(("127.0.0.1", 0))\n'
                's.close()\n'
                'out = socket.socket(socket.AF_INET, socket.SOCK_STREAM)\n'
                'out.settimeout(1.0)\n'
                'try:\n'
                '    out.connect(("192.0.2.1", 80))\n'
                'except OSError:\n'
                '    sys.exit(0)\n'
                'finally:\n'
                '    out.close()\n'
                'sys.exit(1)\n'
            )
            run = subprocess.run([sys.executable, str(ROOT / 'scripts/offline-isolation.py'), '--',
                                  sys.executable, '-c', probe_code], capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stdout + run.stderr)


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


class ArchiveSharding(unittest.TestCase):
    sha = 'a' * 40

    def sample_inventory(self):
        return {
            'rust-suites': {
                'af-contracts': {
                    'testcases': {
                        'alpha': {'ignored': False},
                        'beta': {'ignored': False},
                        'gamma': {'ignored': False},
                        'delta': {'ignored': False},
                        'epsilon': {'ignored': False},
                        'zeta': {'ignored': False},
                        'perf_trace::trace_case': {'ignored': False},
                    }
                },
                'af-process': {
                    'testcases': {
                        'e2e_one': {'ignored': False},
                        'e2e_two': {'ignored': False},
                        'e2e_three': {'ignored': False},
                        'e2e_four': {'ignored': False},
                    }
                },
                'af::it': {
                    'testcases': {
                        'cli_surface::ui_one': {'ignored': False},
                        'cli_surface::ui_two': {'ignored': False},
                    }
                },
                'af-runtime::perf_probe': {
                    'testcases': {
                        'calibration_build_one': {'ignored': False},
                        'calibration_build_two': {'ignored': False},
                    }
                },
            }
        }

    def test_build_archive_limits_perf_targets_after_auditing_full_default_inventory(self):
        default = self.sample_inventory()
        variants = {
            'trace': ('af-contracts', 'perf_trace::feature_only',
                      ['-p', 'af-contracts', '--lib'], 'af-contracts/perf-trace,af-contracts/perf-calibration'),
            'calibration': ('af-runtime::perf_probe', 'calibration_build_feature_only',
                            ['-p', 'af-runtime', '--test', 'perf_probe'], 'af-runtime/perf-calibration'),
        }
        cat = tc.catalog()
        held_id = 'af-process e2e_one'
        entry = {'state': 'quarantined', 'since': '2026-10-20', 'expires': '2026-11-03',
                 'evidence': ['gate-flake-1']}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            out = root / 'archive'
            quarantine_path = root / 'quarantine.json'
            tc.write(quarantine_path, {'schema': 'af.test-quarantine/1', 'tests': {held_id: entry}})
            built_af = root / 'debug' / 'af'
            built_af.parent.mkdir()
            built_af.write_text('candidate af')
            inventory_by_archive = {'af-tests.tar.zst': default}
            for label, (binary, feature_only, _, _) in variants.items():
                # The old workspace list adds feature-gated tests to the default suites.
                workspace_list = copy.deepcopy(default)
                suite = workspace_list['rust-suites'][binary]
                suite['testcases'][feature_only] = {'ignored': False}
                inventory_by_archive[f'af-tests-feature-{label}.tar.zst'] = {
                    'rust-suites': {binary: suite},
                }
                held = tc.quarantine(cat, today=tc.dt.date(2026, 10, 20), value=tc.read(quarantine_path))
                old_entries = tc.partition(workspace_list, cat=cat, held=held)
                _, pattern = tc.FEATURE_SELECTORS[label]
                old_selected = {(e['binary'], e['test']) for e in old_entries
                                if e['binary'] == binary and pattern in e['test'] and not e['ignored']}
                self.assertIn((binary, feature_only), old_selected)
                self.assertEqual(tc.feature_archive_tests(
                    inventory_by_archive[f'af-tests-feature-{label}.tar.zst'], label, cat, held),
                    old_selected)

            def cargo(command, *, check, cwd, stdout=None):
                if command[1] == 'build':
                    self.assertEqual(command, ['cargo', 'build', '--locked', '--bin', 'af'])
                    return
                archive = Path(command[command.index('--archive-file') + 1])
                if command[2] == 'list':
                    self.assertEqual(command, ['cargo', 'nextest', 'list', '--archive-file', str(archive),
                                               '--workspace-remap', '.', '--message-format', 'json'])
                    json.dump(inventory_by_archive[archive.name], stdout)
                else:
                    archive.write_bytes(archive.name.encode())

            expected_commands = [['cargo', 'nextest', 'archive', '--workspace', '--locked',
                                  '--archive-file', str(out / 'af-tests.tar.zst')]]
            for label, (_, _, targets, features) in variants.items():
                expected_commands.append(['cargo', 'nextest', 'archive', '--locked', *targets,
                                          '--features', features, '--archive-file',
                                          str(out / f'af-tests-feature-{label}.tar.zst')])

            fast = tc.resolve(context='pr')
            full = tc.resolve(['release:full'], 'pr')
            with (mock.patch.object(tc, 'QUARANTINE', quarantine_path),
                  mock.patch.dict(os.environ, {'CARGO_TARGET_DIR': str(root),
                                               'AF_TEST_QUARANTINE_TODAY': '2026-10-20'}),
                  mock.patch.object(tc, 'catalog', return_value=cat),
                  mock.patch.object(tc.subprocess, 'run', side_effect=cargo) as run,
                  mock.patch.object(tc.subprocess, 'check_output', return_value='rustc 1.88.0')):
                for plan, expected in ((fast, expected_commands[:1]), (full, expected_commands)):
                    with self.subTest(profile=plan['profile']):
                        run.reset_mock()
                        manifest, shards = tc.build_test_archive(plan, out, 'Linux')
                        archives = [args[0] for args, _ in run.call_args_list if args[0][2] == 'archive']
                        self.assertEqual(archives, expected)
                        self.assertEqual(list(manifest['feature_archives']), list(variants) if plan == full else [])
                        for label, metadata in manifest['feature_archives'].items():
                            self.assertEqual(metadata['features'], variants[label][3])
                        self.assertEqual(set(shards['classes']), set(plan['selected']))
                        self.assertEqual(manifest['af_binary']['sha256'], tc.sha256_file(built_af))
                        tc.verify_archive_manifest(out / 'archive-manifest.json', out, expected_plan=plan)

                # The supported non-archive fallback still lists the full workspace per variant.
                with mock.patch.object(tc.subprocess, 'run') as fallback:
                    tc.build_inventory(full, 'perf', out, 'plan')
                prefix = ['cargo', 'nextest', 'list', '--workspace', '--locked']
                self.assertEqual([args[0] for args, _ in fallback.call_args_list], [
                    prefix + flags + ['--message-format', 'json']
                    for flags in ([], *(['--features', row[3]] for row in variants.values()))
                ])

                trace = inventory_by_archive['af-tests-feature-trace.tar.zst']
                original_cases = trace['rust-suites']['af-contracts']['testcases']
                for name, refusal in (('alpha', 'no runnable tests'),
                                      ('perf_unclassified_as_perf', 'crosses the primary class')):
                    with self.subTest(refusal=refusal):
                        trace['rust-suites']['af-contracts']['testcases'] = {name: {'ignored': False}}
                        with self.assertRaisesRegex(ValueError, refusal):
                            tc.build_test_archive(full, out, 'Linux')
                trace['rust-suites']['af-contracts']['testcases'] = original_cases

                run.reset_mock()
                del default['rust-suites']['af-process']['testcases']['e2e_one']
                with self.assertRaisesRegex(ValueError, 'e2e_one: not in the test inventory'):
                    tc.build_test_archive(full, out, 'Linux')
                self.assertEqual([args[0] for args, _ in run.call_args_list if args[0][2] == 'archive'],
                                 expected_commands[:1])

    def test_six_contexts_retain_e2e_on_release_pr_and_merge_group_and_include_perf_on_full(self):
        self.assertEqual(tc.resolve(context='pr')['selected'], ['functional', 'e2e', 'uix'])
        self.assertEqual(tc.resolve(context='release_pr')['selected'], ['functional', 'e2e', 'uix'])
        self.assertEqual(tc.resolve(context='merge_group')['selected'], ['functional', 'e2e', 'uix'])
        self.assertEqual(
            tc.resolve(['release:fast'], 'tagged_release_pr', self.sha, '1.2.3-rc.1')['selected'],
            ['functional', 'uix'],
        )
        self.assertEqual(
            tc.resolve(['release:fast'], 'tagged_release_pr', self.sha, '1.2.3')['selected'],
            ['functional', 'e2e', 'uix'],
        )
        self.assertEqual(
            tc.resolve([], 'tagged_release', self.sha, '1.2.3')['selected'],
            ['functional', 'e2e', 'uix', 'perf'],
        )
        self.assertEqual(
            tc.resolve([], 'release', self.sha, '1.2.3')['selected'],
            ['functional', 'e2e', 'uix', 'perf'],
        )
        full_plan = tc.resolve([], 'tagged_release', self.sha, '1.2.3')
        matrix = tc.default_shard_matrix(full_plan, ['Linux', 'macOS'])['include']
        by_key = {}
        for row in matrix:
            by_key.setdefault((row['platform'], row['class']), []).append(row['shard_id'])
        self.assertEqual(by_key[('Linux', 'functional')], [0, 1, 2])
        self.assertEqual(by_key[('Linux', 'e2e')], [0, 1, 2, 3, 4, 5])
        self.assertEqual(by_key[('Linux', 'uix')], [0])
        self.assertEqual(by_key[('Linux', 'perf')], [0, 1])
        self.assertEqual(by_key[('macOS', 'e2e')], [0, 1])
        self.assertEqual(by_key[('macOS', 'perf')], [0])

        rel_pr_plan = tc.resolve([], 'release_pr', self.sha, '1.2.3-rc.1')
        rel_matrix = tc.default_shard_matrix(rel_pr_plan, ['Linux', 'macOS'])['include']
        self.assertIn(('Linux', 'e2e'), {(r['platform'], r['class']) for r in rel_matrix})

    def test_lpt_duration_rebalancing_is_deterministic_and_balances_heavy_tests(self):
        identities = [
            ('af-contracts', 't40'),
            ('af-contracts', 't30'),
            ('af-contracts', 't20'),
            ('af-contracts', 't15'),
            ('af-contracts', 't10'),
            ('af-contracts', 't05'),
        ]
        durations = {
            'schema': tc.DURATIONS_SCHEMA,
            'default_seconds': 1.0,
            'durations': {
                'af-contracts t40': 40.0,
                'af-contracts t30': 30.0,
                'af-contracts t20': 20.0,
                'af-contracts t15': 15.0,
                'af-contracts t10': 10.0,
                'af-contracts t05': 5.0,
            },
        }
        shards = tc.lpt_assign(identities, 3, durations)
        self.assertEqual([load for _, load in shards], [40.0, 40.0, 40.0])
        # Exact same assignment regardless of input ordering.
        self.assertEqual(shards, tc.lpt_assign(list(reversed(identities)), 3, durations))
        flat = [item for bucket, _ in shards for item in bucket]
        self.assertEqual(sorted(flat), sorted(identities))
        self.assertEqual(len(flat), len(set(flat)))
        with self.assertRaisesRegex(ValueError, 'duplicate test identity'):
            tc.lpt_assign([identities[0], identities[0]], 2, durations)
        with self.assertRaisesRegex(ValueError, 'positive integer'):
            tc.lpt_assign(identities, 0, durations)

        # JUnit refresh_durations updates duration table cleanly.
        with tempfile.TemporaryDirectory() as tmp:
            junit = Path(tmp) / 'junit.xml'
            junit.write_text(
                '<testsuites><testsuite name="af-contracts">'
                '<testcase classname="af-contracts" name="alpha" time="3.25"/>'
                '<testcase classname="af-contracts" name="beta" time="1.5"/>'
                '<testcase classname="af-contracts" name="skip_me" time="99"><skipped/></testcase>'
                '</testsuite></testsuites>'
            )
            out = Path(tmp) / 'durations.json'
            updated = tc.refresh_durations([junit], output_path=out)
            self.assertEqual(updated['durations'], {'af-contracts alpha': 3.25, 'af-contracts beta': 1.5})
            self.assertEqual(tc.read(out), updated)

    def test_post_archive_shard_plan_assigns_python_scripts_and_feature_variants_once(self):
        plan = tc.resolve(['release:full'], 'release', self.sha, '1.2.3')
        entries = tc.partition(self.sample_inventory())
        fake_manifest = {'af_binary': {'path': 'bin/af', 'sha256': '1' * 64}}
        shard_plan = tc.build_shard_plan(
            plan, entries, 'Linux', fake_manifest, '2' * 64, '3' * 64,
            shard_overrides={'functional': 3, 'e2e': 2, 'uix': 1, 'perf': 2},
        )
        self.assertEqual(shard_plan['schema'], tc.SHARD_PLAN_SCHEMA)
        self.assertEqual(shard_plan['archive_manifest_sha256'], '2' * 64)
        self.assertEqual(shard_plan['inventory_sha256'], '3' * 64)
        self.assertEqual(shard_plan['af_binary_sha256'], '1' * 64)

        # Python scripts appear ONLY on shard 0, never duplicated on shards 1..N-1.
        func_shards = shard_plan['classes']['functional']['shards']
        self.assertEqual(len(func_shards), 3)
        self.assertTrue(func_shards[0]['python_scripts'])
        self.assertEqual(func_shards[1]['python_scripts'], [])
        self.assertEqual(func_shards[2]['python_scripts'], [])

        # Feature variants appear ONLY on perf shard 0.
        perf_shards = shard_plan['classes']['perf']['shards']
        self.assertEqual(len(perf_shards), 2)
        self.assertEqual(perf_shards[0]['feature_variants'], ['trace', 'calibration'])
        self.assertEqual(perf_shards[1]['feature_variants'], [])

        # Filtersets per shard are strictly disjoint.
        filters = [
            tc.filterset_for_identities(entries, {(b, t) for b, t in s['tests']})
            for s in func_shards
        ]
        for i in range(len(func_shards)):
            for j in range(i + 1, len(func_shards)):
                set_i = {(b, t) for b, t in func_shards[i]['tests']}
                set_j = {(b, t) for b, t in func_shards[j]['tests']}
                self.assertEqual(set_i & set_j, set())
                for _, name in set_i:
                    self.assertNotIn(name + '$', filters[j])

    def test_cross_root_relocation_with_absent_build_root_and_decoy_executes_verified_binary(self):
        plan = tc.resolve(['test:functional'], 'pr', self.sha)
        inventory = self.sample_inventory()
        entries = tc.partition(inventory)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            build_root = root / 'build-origin'
            run_root = root / 'relocated-runner'
            work_root = root / 'checkout'
            archive_dir = run_root / 'archive'
            evidence_root = run_root / 'evidence'
            (build_root / 'target/debug').mkdir(parents=True)
            archive_dir.mkdir(parents=True)
            (archive_dir / 'bin').mkdir()

            # Stage minimal fake checkout scripts so run_shard exercises real call path.
            scripts = work_root / 'scripts'
            scripts.mkdir(parents=True)
            shutil.copy2(ROOT / 'scripts/ci-step.py', scripts / 'ci-step.py')
            (scripts / 'test-class-python.py').write_text(
                'import os, pathlib, subprocess, sys\n'
                'out = subprocess.check_output([os.environ["AF_TEST_BIN"]], text=True).strip()\n'
                'assert out == "VERIFIED-RELOCATED", out\n'
                'pathlib.Path(sys.argv[2]).write_text("<testsuites/>")\n'
            )
            (scripts / 'nextest-gate.py').write_text(
                'import hashlib, os, pathlib, re, subprocess, sys, xml.etree.ElementTree as ET\n'
                'args = sys.argv[1:]\n'
                'assert "--archive-file" in args and "--workspace-remap" in args, args\n'
                'bin_path = pathlib.Path(os.environ["AF_TEST_BIN"])\n'
                'expected_sha = os.environ["AF_TEST_BIN_SHA256"]\n'
                'actual_sha = hashlib.sha256(bin_path.read_bytes()).hexdigest()\n'
                'assert actual_sha == expected_sha, (actual_sha, expected_sha)\n'
                'out = subprocess.check_output([str(bin_path)], text=True).strip()\n'
                'assert out == "VERIFIED-RELOCATED", out\n'
                'expr = pathlib.Path(args[args.index("--filterset-file") + 1]).read_text()\n'
                'cases = []\n'
                'for binary, names in re.findall(r"binary_id\\(=([^)]+)\\) & test\\(/\\^\\(([^)]+)\\)/\\)", expr):\n'
                '    for name in names.split("|"):\n'
                '        cases.append((binary, name.rstrip("$").replace("\\\\", "")))\n'
                'root_el = ET.Element("testsuites")\n'
                'suite_el = ET.SubElement(root_el, "testsuite", name="shard")\n'
                'for binary, name in cases:\n'
                '    ET.SubElement(suite_el, "testcase", classname=binary, name=name, time="0.01")\n'
                'dest = pathlib.Path("target/nextest/ci/junit.xml")\n'
                'dest.parent.mkdir(parents=True, exist_ok=True)\n'
                'ET.ElementTree(root_el).write(dest, encoding="unicode")\n'
            )
            (work_root / '.config').mkdir()
            shutil.copy2(ROOT / '.config/nextest.toml', work_root / '.config/nextest.toml')
            shutil.copy2(ROOT / 'scripts/test-time-report.py', scripts / 'test-time-report.py')

            # Build original binary in build_root, copy into relocated archive_dir.
            old_compile_path = build_root / 'target/debug/af'
            old_compile_path.write_text('#!/bin/sh\necho ORIGINAL-BUILD\n')
            old_compile_path.chmod(0o755)
            relocated_bin = archive_dir / 'bin/af'
            relocated_bin.write_text('#!/bin/sh\necho VERIFIED-RELOCATED\n')
            relocated_bin.chmod(0o755)
            relocated_sha = tc.sha256_file(relocated_bin)

            # Create relocated archive and list files + archive-manifest.json + shard-plan.json.
            fake_archive = archive_dir / 'af-tests.tar.zst'
            fake_archive.write_bytes(b'fake-zstd-archive-payload')
            list_file = archive_dir / 'nextest-list.json'
            tc.write(list_file, inventory)
            manifest = {
                'schema': tc.ARCHIVE_MANIFEST_SCHEMA,
                'platform': 'Linux',
                'plan_sha256': tc.canonical_sha256(plan),
                'rustc_version': 'rustc 1.88.0',
                'archive': {'path': 'af-tests.tar.zst', 'sha256': tc.sha256_file(fake_archive)},
                'af_binary': {'path': 'bin/af', 'sha256': relocated_sha},
                'inventory': {'path': 'nextest-list.json', 'sha256': tc.sha256_file(list_file)},
                'feature_archives': {},
            }
            manifest_path = archive_dir / 'archive-manifest.json'
            tc.write(manifest_path, manifest)
            shard_plan = tc.build_shard_plan(
                plan, entries, 'Linux', manifest, tc.sha256_file(manifest_path),
                manifest['inventory']['sha256'], shard_overrides={'functional': 3},
            )
            tc.write(archive_dir / 'shard-plan.json', shard_plan)
            # Copy archive metadata (matching validation-archive-meta) into evidence root.
            tc.write(evidence_root / 'archive-Linux/archive-manifest.json', manifest)
            tc.write(evidence_root / 'archive-Linux/shard-plan.json', shard_plan)
            tc.write(evidence_root / 'archive-Linux/nextest-list.json', inventory)

            # DELETE original build tree, then plant a DECOY executable at the old compile-time path!
            shutil.rmtree(build_root)
            self.assertFalse(old_compile_path.exists())
            decoy_sentinel = run_root / 'decoy-executed'
            old_compile_path.parent.mkdir(parents=True)
            old_compile_path.write_text(f'#!/bin/sh\n: > "{decoy_sentinel}"\necho DECOY\nexit 99\n')
            old_compile_path.chmod(0o755)

            with mock.patch.object(tc, 'ROOT', work_root), \
                    mock.patch.object(tc, 'audit_source'), \
                    mock.patch.dict(os.environ, {'AF_GATE_NEXTEST_RUN': ''}):
                for shard_id in range(3):
                    shard_out = evidence_root / f'shard-Linux-functional-{shard_id}'
                    rec = tc.run_shard(
                        plan, 'functional', shard_id, shard_out, 2,
                        archive_dir=archive_dir, workspace_remap=work_root,
                    )
                    self.assertEqual(rec['executable_sha256'], relocated_sha)
                    self.assertEqual(rec['status'], 'success')
            self.assertFalse(decoy_sentinel.exists(), 'decoy executable at old build path must never run')
            # Aggregator verifies exact per-shard membership, disjointness, and union completeness.
            tc.verify_shards(plan, evidence_root, ['Linux'])

            # Platform mismatch between shard-plan.json and archive-manifest.json fails closed.
            bad_plat_sp = copy.deepcopy(shard_plan)
            bad_plat_sp['platform'] = 'macOS'
            bad_plat_path = archive_dir / 'bad-platform-shard-plan.json'
            tc.write(bad_plat_path, bad_plat_sp)
            with mock.patch.object(tc, 'ROOT', work_root), mock.patch.object(tc, 'audit_source'):
                with self.assertRaisesRegex(ValueError, 'platform differs'):
                    tc.run_shard(
                        plan, 'functional', 0, evidence_root / 'bad-platform', 2,
                        archive_dir=archive_dir, shard_plan_path=bad_plat_path, workspace_remap=work_root,
                    )

            # Tampering with relocated binary fails closed BEFORE running tests.
            relocated_bin.write_text('#!/bin/sh\necho TAMPERED\n')
            with mock.patch.object(tc, 'ROOT', work_root), mock.patch.object(tc, 'audit_source'):
                with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                    tc.run_shard(
                        plan, 'functional', 0, evidence_root / 'tampered', 2,
                        archive_dir=archive_dir, workspace_remap=work_root,
                    )

            # verified_test_binary fails closed on partial, relative, and mismatched env vars.
            for bad_env in (
                {'AF_TEST_BIN': str(relocated_bin)},
                {'AF_TEST_BIN_SHA256': relocated_sha},
                {'AF_TEST_BIN': 'relative/af', 'AF_TEST_BIN_SHA256': relocated_sha},
                {'AF_TEST_BIN': str(relocated_bin), 'AF_TEST_BIN_SHA256': '0' * 64},
            ):
                with self.subTest(bad_env=bad_env), self.assertRaises(ValueError):
                    tc.verified_test_binary(env=bad_env)

    def test_verify_shards_enforces_exact_disjointness_multiplicity_and_union(self):
        plan = tc.resolve(['test:functional'], 'pr', self.sha)
        raw_inventory = self.sample_inventory()
        entries = tc.partition(raw_inventory)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            list_path = root / 'archive/nextest-list.json'
            tc.write(list_path, raw_inventory)
            inv_sha = tc.sha256_file(list_path)
            fake_manifest = {
                'schema': tc.ARCHIVE_MANIFEST_SCHEMA,
                'platform': 'Linux',
                'plan_sha256': tc.canonical_sha256(plan),
                'rustc_version': 'rustc 1.88.0',
                'archive': {'path': 'af-tests.tar.zst', 'sha256': '4' * 64},
                'af_binary': {'path': 'bin/af', 'sha256': '1' * 64},
                'inventory': {'path': 'nextest-list.json', 'sha256': inv_sha},
                'feature_archives': {},
            }
            manifest_path = root / 'archive/archive-manifest.json'
            tc.write(manifest_path, fake_manifest)
            shard_plan = tc.build_shard_plan(
                plan, entries, 'Linux', fake_manifest, tc.sha256_file(manifest_path), inv_sha,
                shard_overrides={'functional': 3},
            )
            sp_path = root / 'archive/shard-plan.json'
            tc.write(sp_path, shard_plan)
            sp_sha = tc.sha256_file(sp_path)

            def write_shards_for(sp_doc, doc_sha):
                for p in list(root.glob('shard-*')):
                    shutil.rmtree(p)
                for shard in sp_doc['classes']['functional']['shards']:
                    sid = shard['shard_id']
                    sdir = root / f'shard-{sid}'
                    tc.write(sdir / 'shard-receipt.json', {
                        'schema': tc.SHARD_RECEIPT_SCHEMA,
                        'plan': plan,
                        'platform': 'Linux',
                        'class': 'functional',
                        'shard_id': sid,
                        'shard_count': sp_doc['classes']['functional']['shard_count'],
                        'shard_plan_sha256': doc_sha,
                        'manifest_sha256': shard['manifest_sha256'],
                        'executable_sha256': '1' * 64,
                        'observed_tests': shard['tests'],
                        'feature_variants': {},
                        'status': 'success',
                    })
                    xml = '<testsuites><testsuite name="s">' + ''.join(
                        f'<testcase classname="{b}" name="{t}" time="0.1"/>' for b, t in shard['tests']
                    ) + '</testsuite></testsuites>'
                    (sdir / 'rust.xml').write_text(xml)

            def write_good_shards():
                tc.write(list_path, raw_inventory)
                tc.write(manifest_path, fake_manifest)
                tc.write(sp_path, shard_plan)
                write_shards_for(shard_plan, sp_sha)

            write_good_shards()
            tc.verify_shards(plan, root, ['Linux'])

            # 0a. Missing archive-manifest.json fails closed (never silently skipped).
            manifest_path.unlink()
            with self.assertRaisesRegex(ValueError, 'missing archive-manifest.json'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0b. Missing nextest-list.json fails closed (never silently skipped).
            list_path.unlink()
            with self.assertRaisesRegex(ValueError, 'missing hashed archive inventory'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0c. Tampered nextest-list.json fails closed on digest mismatch.
            tampered_inv = copy.deepcopy(raw_inventory)
            tampered_inv['rust-suites']['af-contracts']['testcases']['extra_tampered'] = {'ignored': False}
            tc.write(list_path, tampered_inv)
            with self.assertRaisesRegex(ValueError, 'archive inventory digest mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0c2. Malformed archive SHA-256 in archive-manifest.json fails closed.
            bad_arc_manifest = copy.deepcopy(fake_manifest)
            bad_arc_manifest['archive']['sha256'] = 'not-a-sha256'
            tc.write(manifest_path, bad_arc_manifest)
            bad_arc_sp = copy.deepcopy(shard_plan)
            bad_arc_sp['archive_manifest_sha256'] = tc.sha256_file(manifest_path)
            tc.write(sp_path, bad_arc_sp)
            write_shards_for(bad_arc_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'invalid lowercase 64-hex SHA-256'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0d. Tampered shard manifest_sha256 fails closed even when receipt copies tampered hash.
            bad_hash_sp = copy.deepcopy(shard_plan)
            bad_hash_sp['classes']['functional']['shards'][0]['manifest_sha256'] = 'f' * 64
            tc.write(sp_path, bad_hash_sp)
            write_shards_for(bad_hash_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'shard manifest_sha256 mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0e. Wrong shard_count vs expected default shard count fails closed.
            short_sp = tc.build_shard_plan(
                plan, entries, 'Linux', fake_manifest, tc.sha256_file(manifest_path), inv_sha,
                shard_overrides={'functional': 2},
            )
            tc.write(sp_path, short_sp)
            write_shards_for(short_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'shard_count mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 0f. Missing python_scripts coverage vs catalog fails closed.
            missing_scripts_sp = copy.deepcopy(shard_plan)
            missing_scripts_sp['classes']['functional']['shards'][0]['python_scripts'] = (
                missing_scripts_sp['classes']['functional']['shards'][0]['python_scripts'][1:]
            )
            for s in missing_scripts_sp['classes']['functional']['shards']:
                s['manifest_sha256'] = tc.canonical_sha256({
                    k: s[k] for k in ('class', 'shard_id', 'shard_count', 'tests',
                                      'python_scripts', 'feature_variants')
                })
            tc.write(sp_path, missing_scripts_sp)
            write_shards_for(missing_scripts_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'python_scripts coverage mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 1. Missing shard receipt fails closed.
            (root / 'shard-2/shard-receipt.json').unlink()
            with self.assertRaisesRegex(ValueError, 'missing shard receipt'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 2. Missing rust.xml for non-empty shard fails closed.
            (root / 'shard-0/rust.xml').unlink()
            with self.assertRaisesRegex(ValueError, 'missing JUnit rust.xml'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 3. Intra-shard duplicate in JUnit fails closed (multiplicity guard).
            dup_pair = shard_plan['classes']['functional']['shards'][0]['tests'][0]
            (root / 'shard-0/rust.xml').write_text(
                '<testsuites><testsuite name="s">'
                + f'<testcase classname="{dup_pair[0]}" name="{dup_pair[1]}" time="0.1"/>' * 2
                + ''.join(f'<testcase classname="{b}" name="{t}" time="0.1"/>'
                          for b, t in shard_plan['classes']['functional']['shards'][0]['tests'][1:])
                + '</testsuite></testsuites>'
            )
            with self.assertRaisesRegex(ValueError, 'duplicate test execution in JUnit'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 4. Missing test in shard receipt + JUnit fails closed.
            rec0 = tc.read(root / 'shard-0/shard-receipt.json')
            rec0['observed_tests'] = rec0['observed_tests'][1:]
            tc.write(root / 'shard-0/shard-receipt.json', rec0)
            (root / 'shard-0/rust.xml').write_text(
                '<testsuites><testsuite name="s">' + ''.join(
                    f'<testcase classname="{b}" name="{t}" time="0.1"/>' for b, t in rec0['observed_tests']
                ) + '</testsuite></testsuites>'
            )
            with self.assertRaisesRegex(ValueError, 'differ from assigned shard manifest'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 5. Wrong executable_sha256 fails closed.
            rec1 = tc.read(root / 'shard-1/shard-receipt.json')
            rec1['executable_sha256'] = '9' * 64
            tc.write(root / 'shard-1/shard-receipt.json', rec1)
            with self.assertRaisesRegex(ValueError, 'executable_sha256 mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_shards()

            # 6. Cross-shard duplicate (even if shard-plan were tampered to overlap) fails closed.
            bad_sp = copy.deepcopy(shard_plan)
            overlap_test = bad_sp['classes']['functional']['shards'][0]['tests'][0]
            bad_sp['classes']['functional']['shards'][1]['tests'].append(overlap_test)
            for s in bad_sp['classes']['functional']['shards']:
                s['manifest_sha256'] = tc.canonical_sha256({
                    k: s[k] for k in ('class', 'shard_id', 'shard_count', 'tests',
                                      'python_scripts', 'feature_variants')
                })
            tc.write(sp_path, bad_sp)
            write_shards_for(bad_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'duplicate execution across shards'):
                tc.verify_shards(plan, root, ['Linux'])

            # 7. Tampered shard-plan dropping a test from hashed nextest-list.json fails closed.
            dropped_sp = copy.deepcopy(shard_plan)
            dropped_sp['classes']['functional']['shards'][0]['tests'] = dropped_sp['classes']['functional']['shards'][0]['tests'][1:]
            dropped_sp['classes']['functional']['expected_test_count'] -= 1
            for s in dropped_sp['classes']['functional']['shards']:
                s['manifest_sha256'] = tc.canonical_sha256({
                    k: s[k] for k in ('class', 'shard_id', 'shard_count', 'tests',
                                      'python_scripts', 'feature_variants')
                })
            tc.write(sp_path, dropped_sp)
            write_shards_for(dropped_sp, tc.sha256_file(sp_path))
            with self.assertRaisesRegex(ValueError, 'disagrees with archive inventory'):
                tc.verify_shards(plan, root, ['Linux'])

    def test_verify_shards_checks_perf_feature_variants_and_python_fixtures_use_verified_override(self):
        plan = tc.resolve(['test:perf'], 'pr', self.sha)
        raw_inventory = self.sample_inventory()
        trace_inv = {
            'rust-suites': {
                'af-contracts': {
                    'testcases': {'perf_trace::trace_case': {'ignored': False}},
                },
            },
        }
        cal_inv = {
            'rust-suites': {
                'af-runtime::perf_probe': {
                    'testcases': {'calibration_build_one': {'ignored': False}},
                },
            },
        }
        with (tempfile.TemporaryDirectory() as tmp,
              mock.patch.object(tc, 'QUARANTINE', Path(tmp) / 'quarantine.json'),
              mock.patch.dict(os.environ, {'AF_TEST_QUARANTINE_TODAY': '2026-10-20'})):
            root = Path(tmp).resolve()
            quarantine_path = root / 'quarantine.json'
            tc.write(quarantine_path, {'schema': 'af.test-quarantine/1', 'tests': {
                'af-process e2e_one': {'state': 'quarantined', 'since': '2026-10-20',
                                       'expires': '2026-11-03', 'evidence': ['gate-flake-1']},
            }})
            entries = tc.partition(raw_inventory)
            list_path = root / 'archive/nextest-list.json'
            trace_list_path = root / 'archive/feature-trace-list.json'
            cal_list_path = root / 'archive/feature-calibration-list.json'
            tc.write(list_path, raw_inventory)
            tc.write(trace_list_path, trace_inv)
            tc.write(cal_list_path, cal_inv)
            inv_sha = tc.sha256_file(list_path)
            fake_manifest = {
                'schema': tc.ARCHIVE_MANIFEST_SCHEMA,
                'platform': 'Linux',
                'plan_sha256': tc.canonical_sha256(plan),
                'rustc_version': 'rustc 1.88.0',
                'archive': {'path': 'af-tests.tar.zst', 'sha256': '4' * 64},
                'af_binary': {'path': 'bin/af', 'sha256': '1' * 64},
                'inventory': {'path': 'nextest-list.json', 'sha256': inv_sha},
                'feature_archives': {
                    'trace': {
                        'features': tc.PERF_VARIANTS[0][1],
                        'archive': {'path': 'af-tests-feature-trace.tar.zst', 'sha256': '5' * 64},
                        'inventory': {'path': 'feature-trace-list.json', 'sha256': tc.sha256_file(trace_list_path)},
                    },
                    'calibration': {
                        'features': tc.PERF_VARIANTS[1][1],
                        'archive': {'path': 'af-tests-feature-calibration.tar.zst', 'sha256': '6' * 64},
                        'inventory': {'path': 'feature-calibration-list.json', 'sha256': tc.sha256_file(cal_list_path)},
                    },
                },
            }
            for key in ('archive', 'af_binary'):
                entry = fake_manifest[key]
                path = list_path.parent / entry['path']
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(key.encode())
                entry['sha256'] = tc.sha256_file(path)
            for label, metadata in fake_manifest['feature_archives'].items():
                path = list_path.parent / metadata['archive']['path']
                path.write_bytes(label.encode())
                metadata['archive']['sha256'] = tc.sha256_file(path)
            af_sha = fake_manifest['af_binary']['sha256']
            manifest_path = root / 'archive/archive-manifest.json'
            tc.write(manifest_path, fake_manifest)
            shard_plan = tc.build_shard_plan(
                plan, entries, 'Linux', fake_manifest, tc.sha256_file(manifest_path), inv_sha,
                shard_overrides={'perf': 1},
            )
            sp_path = root / 'archive/shard-plan.json'
            tc.write(sp_path, shard_plan)
            sp_sha = tc.sha256_file(sp_path)
            shard = shard_plan['classes']['perf']['shards'][0]
            sdir = root / 'shard-0'
            feat_map = {
                'trace': [['af-contracts', 'perf_trace::trace_case']],
                'calibration': [['af-runtime::perf_probe', 'calibration_build_one']],
            }

            def write_good_perf():
                tc.write(trace_list_path, trace_inv)
                tc.write(cal_list_path, cal_inv)
                tc.write(manifest_path, fake_manifest)
                tc.write(sp_path, shard_plan)
                tc.write(sdir / 'shard-receipt.json', {
                    'schema': tc.SHARD_RECEIPT_SCHEMA,
                    'plan': plan,
                    'platform': 'Linux',
                    'class': 'perf',
                    'shard_id': 0,
                    'shard_count': 1,
                    'shard_plan_sha256': sp_sha,
                    'manifest_sha256': shard['manifest_sha256'],
                    'executable_sha256': af_sha,
                    'observed_tests': shard['tests'],
                    'feature_variants': feat_map,
                    'status': 'success',
                })
                (sdir / 'rust.xml').write_text(
                    '<testsuites><testsuite name="s">' + ''.join(
                        f'<testcase classname="{b}" name="{t}" time="0.1"/>' for b, t in shard['tests']
                    ) + '</testsuite></testsuites>'
                )
                for label, pairs in feat_map.items():
                    (sdir / f'feature-{label}.xml').write_text(
                        '<testsuites><testsuite name="s">' + ''.join(
                            f'<testcase classname="{b}" name="{t}" time="0.1"/>' for b, t in pairs
                        ) + '</testsuite></testsuites>'
                    )

            write_good_perf()
            tc.verify_shards(plan, root, ['Linux'])

            junit = root / 'nextest/store/ci/junit.xml'
            junit.parent.mkdir(parents=True)
            fake_junit = {f'feature-{label}': (sdir / f'feature-{label}.xml').read_text() for label in feat_map}
            fake_junit['rust-perf-shard-0'] = (sdir / 'rust.xml').read_text()
            selectors = {f'feature-{label}': expression for label, _, expression in tc.PERF_VARIANTS}

            def run_with_junit(command, label, stage='tests', *, env):
                self.assertEqual(env['AF_TEST_BIN_SHA256'], af_sha)
                if label in selectors:
                    self.assertEqual(Path(command[-1]).read_text(), selectors[label])
                if label in fake_junit:
                    junit.write_text(fake_junit[label])

            with (mock.patch.object(tc, 'call', side_effect=run_with_junit),
                  mock.patch.dict(os.environ, {'AF_GATE_NEXTEST_RUN': str(root / 'nextest')})):
                receipt = tc.run_shard(plan, 'perf', 0, sdir, 1, archive_dir=list_path.parent)
                self.assertEqual(receipt['feature_variants'], feat_map)
                tc.verify_shards(plan, root, ['Linux'])

                trace_list_path.write_text('{}')
                with self.assertRaisesRegex(ValueError, 'digest mismatch for feature-trace-inventory'):
                    tc.run_shard(plan, 'perf', 0, sdir, 1, archive_dir=list_path.parent)
                with self.assertRaisesRegex(ValueError, 'feature-trace inventory digest mismatch'):
                    tc.verify_shards(plan, root, ['Linux'])
                write_good_perf()

                wrong_features = copy.deepcopy(fake_manifest)
                wrong_features['feature_archives']['trace']['features'] = 'af-contracts/perf-trace'
                tc.write(manifest_path, wrong_features)
                tc.write(sp_path, {**shard_plan, 'archive_manifest_sha256': tc.sha256_file(manifest_path)})
                with self.assertRaisesRegex(ValueError, 'invalid feature-trace metadata'):
                    tc.run_shard(plan, 'perf', 0, sdir, 1, archive_dir=list_path.parent)
                with self.assertRaisesRegex(ValueError, 'invalid feature-trace metadata'):
                    tc.verify_shards(plan, root, ['Linux'])
                write_good_perf()

                fake_junit['feature-trace'] = '<testsuites/>'
                with self.assertRaisesRegex(ValueError, 'feature-trace: execution inventory mismatch'):
                    tc.run_shard(plan, 'perf', 0, sdir, 1, archive_dir=list_path.parent)
                self.assertFalse((sdir / 'shard-receipt.json').exists())
                write_good_perf()

            (sdir / 'feature-trace.xml').write_text('<testsuites/>')
            with self.assertRaisesRegex(ValueError, 'feature-trace.xml disagrees with receipt'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_perf()

            # Missing feature JUnit XML fails closed.
            (sdir / 'feature-trace.xml').unlink()
            with self.assertRaisesRegex(ValueError, 'missing JUnit feature-trace.xml'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_perf()

            # Missing feature inventory file fails closed.
            trace_list_path.unlink()
            with self.assertRaisesRegex(ValueError, 'missing feature-trace inventory'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_perf()

            # Omitting a PERF_VARIANT from shard-plan fails closed even if receipt matches.
            dropped_var_sp = copy.deepcopy(shard_plan)
            dropped_var_sp['classes']['perf']['shards'][0]['feature_variants'] = ['trace']
            s0 = dropped_var_sp['classes']['perf']['shards'][0]
            s0['manifest_sha256'] = tc.canonical_sha256({
                k: s0[k] for k in ('class', 'shard_id', 'shard_count', 'tests',
                                   'python_scripts', 'feature_variants')
            })
            tc.write(sp_path, dropped_var_sp)
            tc.write(sdir / 'shard-receipt.json', {
                'schema': tc.SHARD_RECEIPT_SCHEMA,
                'plan': plan,
                'platform': 'Linux',
                'class': 'perf',
                'shard_id': 0,
                'shard_count': 1,
                'shard_plan_sha256': tc.sha256_file(sp_path),
                'manifest_sha256': s0['manifest_sha256'],
                'executable_sha256': af_sha,
                'observed_tests': s0['tests'],
                'feature_variants': {'trace': feat_map['trace']},
                'status': 'success',
            })
            with self.assertRaisesRegex(ValueError, 'feature_variants coverage mismatch'):
                tc.verify_shards(plan, root, ['Linux'])
            write_good_perf()

            # Backlog triage Python fixture honors AF_TEST_BIN/AF_TEST_BIN_SHA256 and fails closed.
            triage_spec = importlib.util.spec_from_file_location(
                'triage_fixture_test', ROOT / 'scripts/test-backlog-check-triage.py')
            triage_mod = importlib.util.module_from_spec(triage_spec)
            triage_spec.loader.exec_module(triage_mod)
            fake_bin = root / 'relocated-af'
            fake_bin.write_text('#!/bin/sh\necho ok\n')
            fake_bin.chmod(0o755)
            fake_sha = tc.sha256_file(fake_bin)
            with mock.patch.dict(os.environ, {'AF_TEST_BIN': str(fake_bin), 'AF_TEST_BIN_SHA256': fake_sha}):
                self.assertEqual(triage_mod.candidate_af(), fake_bin.resolve())
            with mock.patch.dict(os.environ, {'AF_TEST_BIN': str(fake_bin), 'AF_TEST_BIN_SHA256': '0' * 64}):
                with self.assertRaisesRegex(ValueError, 'digest mismatch'):
                    triage_mod.candidate_af()
            with mock.patch.dict(os.environ, {'AF_TEST_BIN': str(fake_bin)}, clear=False):
                os.environ.pop('AF_TEST_BIN_SHA256', None)
                with self.assertRaisesRegex(ValueError, 'must both be set'):
                    triage_mod.candidate_af()

    def test_validate_workflow_archive_mode_topology_and_aggregate_guards(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        self.assertIn("vars.AF_ENABLE_NEXTEST_ARCHIVE == 'true'", workflow)
        self.assertIn("vars.AF_ENABLE_NEXTEST_ARCHIVE != 'true'", workflow)
        # Archive payload is separated from aggregate validation-archive-meta so lint/check stay light,
        # and uploads ONLY single-directory target/test-archive/ so actions/upload-artifact does not
        # strip LCA target/ and double-nest files at target/test-archive/test-archive/ on download.
        payload_step = workflow.split('Upload verified test archive payload', 1)[1].split(
            'Upload archive verification metadata', 1)[0]
        self.assertIn('name: test-archive-payload-${{ runner.os }}-${{ github.run_attempt }}', payload_step)
        self.assertIn('          path: target/test-archive/\n', payload_step)
        self.assertNotIn('target/archive-build-metrics.jsonl', payload_step)
        self.assertNotIn('path: |', payload_step)
        self.assertIn('name: validation-archive-meta-${{ runner.os }}-${{ github.run_attempt }}', workflow)
        # validation-archive-meta uploads the hashed nextest-list.json & feature lists, not unhashed inventory.json.
        meta_step = workflow.split('Upload archive verification metadata for aggregate gates', 1)[1].split('\n  base-smoke:\n', 1)[0]
        self.assertIn('target/test-archive/archive-manifest.json', meta_step)
        self.assertIn('target/test-archive/shard-plan.json', meta_step)
        self.assertIn('target/test-archive/nextest-list.json', meta_step)
        self.assertIn('target/test-archive/feature-*-list.json', meta_step)
        self.assertIn('target/archive-build-metrics.jsonl', meta_step)
        self.assertNotIn('target/test-archive/inventory.json', meta_step)
        # base-smoke provisions Linux bwrap/AppArmor smoke dependencies before running release-smoke.sh
        # and verifies archive-manifest.json with explicit --platform binding.
        smoke_job = workflow.split('\n  base-smoke:\n', 1)[1].split('\n  classes-sharded:\n', 1)[0]
        self.assertIn('--platform "$RUNNER_OS"', smoke_job)
        self.assertIn('bash scripts/prepare-linux-release-smoke.sh', smoke_job)
        self.assertLess(
            smoke_job.index('bash scripts/prepare-linux-release-smoke.sh'),
            smoke_job.index('bash scripts/release-smoke.sh target/test-archive/bin/af'),
        )
        # classes-sharded guards against empty matrix expansion and binds --platform explicitly.
        sharded_job = workflow.split('\n  classes-sharded:\n', 1)[1].split('\n  build-release-bin:\n', 1)[0]
        self.assertIn("needs.resolve.outputs.has_shards == 'true'", sharded_job)
        self.assertIn("needs.resolve.outputs.shard_matrix != '{\"include\":[]}'", sharded_job)
        self.assertIn('--platform "$PLATFORM"', sharded_job)
        # base-lint-policy is strictly Linux-only.
        blp = workflow.split('\n  base-lint-policy:\n', 1)[1].split('\n  build-test-archive:\n', 1)[0]
        self.assertIn('runs-on: ubuntu-latest', blp)
        self.assertNotIn('macos-latest', blp)
        # check suppresses macos-latest ONLY when release_build == 'true' (keeping check (macos-latest)
        # on push/workflow_dispatch/exact_release/test_plan release runs and non-archive runs).
        chk = workflow.split('\n  check:\n', 1)[1].split('\n  telemetry-build-smoke:\n', 1)[0]
        self.assertIn("needs.resolve.outputs.release_build != 'true'", chk)
        self.assertNotIn("vars.AF_ENABLE_NEXTEST_ARCHIVE != 'true'", chk)
        self.assertIn('RELEASE_BUILD: ${{ needs.resolve.outputs.release_build }}', chk)
        # Parallel Track B build-release-bin is strictly release-PR-only (never release.yml, proof,
        # or nobuild PRs), clears RUSTC_WRAPPER, selects Python, and never uploads af-* artifacts.
        resolve_job = workflow.split('\n  resolve:\n', 1)[1].split('\n  base:\n', 1)[0]
        release_pr_guard = (
            "vars.AF_ENABLE_NEXTEST_ARCHIVE == 'true' && inputs.release "
            "&& inputs.test_plan == '' && !inputs.exact_release "
            "&& github.event_name == 'pull_request' "
            "&& !contains(github.event.pull_request.labels.*.name, 'nobuild')"
        )
        self.assertIn(f'release_build: ${{{{ {release_pr_guard} }}}}', resolve_job)
        self.assertIn('has_shards: ${{ steps.shard-matrix.outputs.has_shards }}', resolve_job)
        self.assertIn("&& env.NOBUILD != 'true'", resolve_job)
        brb = workflow.split('\n  build-release-bin:\n', 1)[1]
        self.assertIn('needs: resolve', brb)
        self.assertIn(
            "if: needs.resolve.outputs.release_build == 'true' "
            "&& needs.resolve.outputs.release_build_matrix != '' "
            "&& needs.resolve.outputs.release_build_matrix != '{\"include\":[]}'",
            brb,
        )
        self.assertIn('RUSTC_WRAPPER: ""', brb)
        self.assertIn('uses: actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0', brb)
        self.assertIn(
            'name: candidate-release-bin-${{ github.sha }}-${{ matrix.target }}-${{ github.run_attempt }}',
            brb,
        )
        self.assertNotIn('af-candidate-', brb)
        self.assertNotIn('name: af-', brb)
        self.assertNotIn('MINISIGN_SECRET_KEY', brb)
        self.assertNotIn('id-token: write', brb)
        # Every upload-artifact in validate.yml must include github.run_attempt to prevent 409 Conflict on re-runs.
        upload_names = [
            name.strip()
            for name in re.findall(
                r'uses: actions/upload-artifact@[0-9a-f]{40}[^\n]*\n\s+with:\n\s+name:\s*([^\n]+)',
                workflow,
            )
        ]
        self.assertGreaterEqual(len(upload_names), 10)
        for artifact_name in upload_names:
            with self.subTest(artifact_name=artifact_name):
                self.assertTrue(
                    artifact_name.endswith('-${{ github.run_attempt }}'),
                    f'artifact {artifact_name!r} omits -${{{{ github.run_attempt }}}} and will 409 on re-run',
                )

        # aggregate() archive-mode guards fail closed.
        plan = tc.resolve(['release:full'], 'release', self.sha, '1.2.3')
        good_archive_needs = {
            'resolve': {'result': 'success', 'outputs': {'plan': json.dumps(plan, separators=(',', ':'))}},
            'base': {'result': 'skipped'},
            'classes': {'result': 'skipped'},
            'base-lint-policy': {'result': 'success'},
            'build-test-archive': {'result': 'success'},
            'base-smoke': {'result': 'success'},
            'classes-sharded': {'result': 'success'},
            'build-release-bin': {'result': 'success'},
            'container-probes': {'result': 'success'},
            'telemetry-build-smoke': {'result': 'success'},
            'telemetry-runtime-smoke': {'result': 'success'},
        }
        tc.aggregate(plan, good_archive_needs, archive_mode=True, release_build=True)
        for req in ('base-lint-policy', 'build-test-archive', 'base-smoke', 'classes-sharded', 'build-release-bin'):
            bad = copy.deepcopy(good_archive_needs)
            bad[req]['result'] = 'skipped'
            with self.subTest(missing=req), self.assertRaises(ValueError):
                tc.aggregate(plan, bad, archive_mode=True, release_build=True)
        # When release_build=False (e.g., release.yml / proof / ordinary PR), build-release-bin must be skipped.
        no_rel_bin = copy.deepcopy(good_archive_needs)
        no_rel_bin['build-release-bin']['result'] = 'skipped'
        tc.aggregate(plan, no_rel_bin, archive_mode=True, release_build=False)
        with self.assertRaisesRegex(ValueError, 'build-release-bin must be skipped'):
            tc.aggregate(plan, good_archive_needs, archive_mode=True, release_build=False)
        # Legacy job running in archive mode fails closed.
        bad_legacy = copy.deepcopy(good_archive_needs)
        bad_legacy['base']['result'] = 'success'
        with self.assertRaisesRegex(ValueError, 'must be skipped in archive mode'):
            tc.aggregate(plan, bad_legacy, archive_mode=True, release_build=True)

    def test_v4_and_phase2_schemas_validate_real_artifacts_and_exclude_merge_group_from_release_bindings(self):
        sys.path.insert(0, str(ROOT / 'scripts/performance'))
        from perflab import json_subset

        # ADR-0145: v3 schemas are retired; v4 and Phase 2 v1 schemas exist and pass parity.
        tc.schema_parity()
        for retired in ('test-class-plan-v3.json', 'test-class-receipt-v3.json', 'release-test-binding-v3.json'):
            self.assertFalse((ROOT / 'schemas' / retired).exists(), retired)
        for current in (
            'test-class-plan-v4.json',
            'test-class-receipt-v4.json',
            'release-test-binding-v4.json',
            'test-durations-v1.json',
            'test-archive-manifest-v1.json',
            'test-shard-plan-v1.json',
            'test-shard-receipt-v1.json',
        ):
            self.assertTrue((ROOT / 'schemas' / current).is_file(), current)

        # release-test-binding-v4 excludes merge_group from plan.context both in schema and runtime.
        binding_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/release-test-binding-v4.json'), 'release-test-binding-v4.json'
        )
        self.assertEqual(
            binding_schema.doc['properties']['plan']['properties']['context']['enum'],
            ['release', 'release_pr'],
        )
        mg_binding = {
            'schema': tc.BINDING,
            'sha': self.sha,
            'version': '1.2.3',
            'source_pr': None,
            'plan': tc.resolve([], 'merge_group', self.sha, '1.2.3'),
        }
        self.assertIsNotNone(binding_schema.errors(mg_binding))
        with self.assertRaisesRegex(ValueError, 'release plan binding mismatch'):
            tc.release_plan(json.dumps(mg_binding), self.sha, '1.2.3')

        # Validate committed .config/test-durations.json and emitted Phase 2 artifacts against their schemas.
        dur_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/test-durations-v1.json'), 'test-durations-v1.json'
        )
        dur_schema.validate(tc.read(ROOT / '.config/test-durations.json'))
        self.assertIsNotNone(dur_schema.errors({'schema': tc.DURATIONS_SCHEMA, 'default_seconds': 0, 'durations': {}}))

        plan = tc.resolve([], 'merge_group', self.sha)
        plan_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/test-class-plan-v4.json'), 'test-class-plan-v4.json'
        )
        plan_schema.validate(plan)

        manifest = {
            'schema': tc.ARCHIVE_MANIFEST_SCHEMA,
            'platform': 'Linux',
            'plan_sha256': tc.canonical_sha256(plan),
            'rustc_version': 'rustc 1.88.0',
            'archive': {'path': 'af-tests.tar.zst', 'sha256': '1' * 64},
            'af_binary': {'path': 'bin/af', 'sha256': '2' * 64},
            'inventory': {'path': 'nextest-list.json', 'sha256': '3' * 64},
            'feature_archives': {},
        }
        manifest_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/test-archive-manifest-v1.json'), 'test-archive-manifest-v1.json'
        )
        manifest_schema.validate(manifest)

        entries = tc.partition(self.sample_inventory())
        shard_plan = tc.build_shard_plan(plan, entries, 'Linux', manifest, '4' * 64, '3' * 64)
        shard_plan_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/test-shard-plan-v1.json'), 'test-shard-plan-v1.json'
        )
        shard_plan_schema.validate(shard_plan)

        shard0 = shard_plan['classes']['functional']['shards'][0]
        shard_receipt = {
            'schema': tc.SHARD_RECEIPT_SCHEMA,
            'plan': plan,
            'platform': 'Linux',
            'class': 'functional',
            'shard_id': 0,
            'shard_count': shard0['shard_count'],
            'shard_plan_sha256': '5' * 64,
            'manifest_sha256': shard0['manifest_sha256'],
            'executable_sha256': '2' * 64,
            'observed_tests': shard0['tests'],
            'feature_variants': {},
            'status': 'success',
        }
        shard_receipt_schema = json_subset.Schema(
            tc.read(ROOT / 'schemas/test-shard-receipt-v1.json'), 'test-shard-receipt-v1.json'
        )
        shard_receipt_schema.validate(shard_receipt)

    def test_shard_matrix_emits_has_shards_and_verify_archive_enforces_platform(self):
        plan = tc.resolve(['test:functional'], 'merge_group', self.sha)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan_path = root / 'plan.json'
            gh_out = root / 'github-output'
            tc.write(plan_path, plan)
            gh_out.write_text('')
            subprocess.run(
                [sys.executable, str(ROOT / 'scripts/test-classes.py'), 'shard-matrix',
                 '--plan', str(plan_path), '--platforms', 'Linux', '--github-output', str(gh_out)],
                check=True, capture_output=True, text=True,
            )
            outputs = dict(line.split('=', 1) for line in gh_out.read_text().splitlines())
            self.assertEqual(outputs['has_shards'], 'true')
            self.assertTrue(json.loads(outputs['shard_matrix'])['include'])

            # verify_archive_manifest enforces expected_platform when provided.
            arc_dir = root / 'archive'
            (arc_dir / 'bin').mkdir(parents=True)
            (arc_dir / 'af-tests.tar.zst').write_bytes(b'arc')
            (arc_dir / 'bin/af').write_bytes(b'bin')
            tc.write(arc_dir / 'nextest-list.json', self.sample_inventory())
            manifest = {
                'schema': tc.ARCHIVE_MANIFEST_SCHEMA,
                'platform': 'Linux',
                'plan_sha256': tc.canonical_sha256(plan),
                'rustc_version': 'rustc 1.88.0',
                'archive': {'path': 'af-tests.tar.zst', 'sha256': tc.sha256_file(arc_dir / 'af-tests.tar.zst')},
                'af_binary': {'path': 'bin/af', 'sha256': tc.sha256_file(arc_dir / 'bin/af')},
                'inventory': {'path': 'nextest-list.json', 'sha256': tc.sha256_file(arc_dir / 'nextest-list.json')},
                'feature_archives': {},
            }
            manifest_path = arc_dir / 'archive-manifest.json'
            tc.write(manifest_path, manifest)
            tc.verify_archive_manifest(manifest_path, arc_dir, expected_plan=plan, expected_platform='Linux')
            with self.assertRaisesRegex(ValueError, 'platform mismatch'):
                tc.verify_archive_manifest(manifest_path, arc_dir, expected_plan=plan, expected_platform='macOS')


if __name__ == '__main__':
    unittest.main()
