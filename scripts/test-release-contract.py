#!/usr/bin/env python3
"""Offline release preflight regressions, with no binary, benchmark or GitHub access."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
sys.path.insert(0, str(ROOT / 'scripts/performance'))
from release_fixture import fixture_umask  # noqa: E402
from perflab import contracts, telemetry_lab  # noqa: E402
from tests import test_workflow as workflow_text  # noqa: E402

PREFLIGHT = telemetry_lab.script_module('scripts/release-contract.py')
RISCV = 'riscv64gc-unknown-linux-musl'
POWERPC = 'powerpc64le-unknown-linux-musl'
I686 = 'i686-unknown-linux-musl'


def reviewed_policy():
    import release_policy
    resolver = telemetry_lab.script_module(str(ROOT / 'scripts/test-classes.py'))
    return release_policy.declaration(ROOT, resolver.catalog_bytes)


def copy_inputs(source, destination):
    """Keep the source seal; only disposable fixtures receive write permission."""
    shutil.copytree(source / PREFLIGHT.devrec_records.STATE,
                    destination / PREFLIGHT.devrec_records.STATE)
    (destination / 'scripts').mkdir()
    shutil.copyfile(source / 'scripts/telemetry-overhead.py',
                    destination / 'scripts/telemetry-overhead.py')
    for helper in (
        Path('scripts/performance/perflab/account_isolation.py'),
        Path('scripts/performance/perflab/af_wire.py'),
        Path('scripts/performance/perflab/af_wire_versions.tsv'),
    ):
        (destination / helper).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source / helper, destination / helper)
    # copyfile does not preserve read-only file modes, unlike copy/copy2. copytree
    # still preserves the directory mode; schemas is a flat directory we also mutate.
    prior = json.loads((source / 'scripts/release-contract.json').read_text())
    declaration = {'schema': 'af.dev-release-contract/2', 'version': '0.15.1-rc.3',
                   'source': prior['source']}
    for fixture in (source / 'fixtures').glob('telemetry-bench'):
        copied = shutil.copytree(fixture, destination / 'fixtures' / fixture.name,
                                 copy_function=shutil.copyfile)
        copied.chmod(copied.stat().st_mode | stat.S_IWUSR)
    schemas = destination / 'schemas'
    shutil.copytree(source / 'schemas', schemas, copy_function=shutil.copyfile)
    schemas.chmod(schemas.stat().st_mode | stat.S_IRWXU)
    # The disposable contract describes the copied inputs, which may have changed
    # in development since the source checkout's retained release.
    declaration['capabilities'] = PREFLIGHT.capabilities(destination)
    (destination / 'scripts/release-contract.json').write_text(json.dumps(declaration))


class HostedReleaseDependencies(unittest.TestCase):
    def test_release_contract_fixtures_with_inherited_umasks(self):
        cases = (
            'HostedReleaseDependencies.test_nobuild_release_pr_runs_only_metadata_and_named_summaries',
            'HarnessRecords.test_preflight_evidence_driver_compares_all_required_features',
        )
        # Set the mask before exec and run only the named cases, so this test never recurses.
        child = """
import os
import runpy
import sys
import unittest

script, mask, *names = sys.argv[1:]
inherited = int(mask, 8)
actual = os.umask(inherited)
if actual != inherited:
    raise AssertionError(f'Expected child umask {mask}, got {actual:04o}')
module = runpy.run_path(script)
suite = unittest.TestSuite()
for name in names:
    case_class, method = name.split('.')
    case = module[case_class](method)

    def check_restored(case=case):
        actual = os.umask(inherited)
        case.assertEqual(actual, inherited, f'{case.id()} leaked umask {actual:04o}')

    case.addCleanup(check_restored)
    suite.addTest(case)
sys.exit(not unittest.TextTestRunner().run(suite).wasSuccessful())
"""
        for mask in ('0002', '0077'):
            with self.subTest(mask=mask):
                result = subprocess.run(
                    ['bash', '-c', 'umask "$1" && shift && exec "$@"', 'fixture-umask',
                     mask, sys.executable, '-I', '-c', child, __file__, mask, *cases],
                    cwd=ROOT, capture_output=True, text=True, timeout=600)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_disposable_checkout_umask_preserves_stricter_masks_and_restores_on_error(self):
        for inherited, expected in ((0o002, 0o644), (0o077, 0o600)):
            with self.subTest(inherited=oct(inherited)), tempfile.TemporaryDirectory() as directory:
                previous = os.umask(inherited)
                try:
                    with self.assertRaisesRegex(RuntimeError, 'fixture failure'), fixture_umask():
                        path = Path(directory) / 'child-file'
                        subprocess.run([sys.executable, '-I', '-c',
                                        'import sys; open(sys.argv[1], "w").close()', str(path)],
                                       check=True)
                        self.assertEqual(stat.S_IMODE(path.stat().st_mode), expected)
                        raise RuntimeError('fixture failure')
                    self.assertEqual(os.umask(inherited), inherited)
                finally:
                    os.umask(previous)

    def test_validate_runs_release_contract_tests_under_sandbox_conditions(self):
        validate = (ROOT / '.github/workflows/validate.yml').read_text()
        jobs = workflow_text.jobs(validate)
        sandbox_steps = [step for step in workflow_text.steps(jobs['base'])
                         if 'scripts/run-sandbox-release-contract.py' in '\n'.join(step)]
        self.assertEqual(len(sandbox_steps), 1, 'validate.yml base job must run sandboxed release-contract tests')
        runner = (ROOT / 'scripts/run-sandbox-release-contract.py').read_text()
        self.assertIn('os.umask(0o077)', runner)
        self.assertIn("'.git'", runner)

    def test_only_resolved_releases_request_exact_harness_validation(self):
        workflows = ROOT / '.github/workflows'
        validate = (workflows / 'validate.yml').read_text()
        self.assertIn('      exact_release:\n', validate)
        exact_input = validate.split('      exact_release:\n', 1)[1].split('\n      test_plan:', 1)[0]
        self.assertIn('        type: boolean', exact_input.splitlines())
        self.assertIn('        default: false', exact_input.splitlines())
        jobs = workflow_text.jobs(validate)
        base_check, = (step for step in workflow_text.steps(jobs['base'])
                       if 'make fmt lint base-check' in '\n'.join(step))
        self.assertEqual(workflow_text.env(base_check)['AF_HARNESS_EXACT_RELEASE'],
                         '${{ inputs.exact_release }}')
        for job in ('base', 'classes'):
            self.assertIn('os: ${{ fromJSON(inputs.release && \'["ubuntu-latest", "macos-latest"]\'',
                          '\n'.join(jobs[job]))

        callers = {}
        for path in workflows.glob('*.yml'):
            source = path.read_text()
            if 'uses: ./.github/workflows/validate.yml' not in source:
                continue
            for job, lines in workflow_text.jobs(source).items():
                if workflow_text.key(lines, 'uses') == './.github/workflows/validate.yml':
                    callers[path.name, job] = dict(re.findall(
                        r'^      (release|exact_release|test_plan): (.+)$', '\n'.join(lines), re.M))
        resolved = "${{ needs.resolve.outputs.tag != '' }}"
        self.assertEqual(callers, {
            ('ci.yml', 'validation'): {},
            ('release-validation-proof.yml', 'validate'): {
                'release': 'true', 'test_plan': '${{ needs.proof.outputs.test_plan }}'},
            ('release.yml', 'check'): {
                'release': resolved, 'exact_release': resolved,
                'test_plan': '${{ needs.resolve.outputs.test_plan }}'},
        })

    def test_current_checkout_release_contract_matrix_and_pin(self):
        for command in (['scripts/release-contract.py'],
                        ['scripts/release_policy.py', '--matrix'],
                        ['scripts/af-pin.py', '--check']):
            with self.subTest(command=command):
                env = {**os.environ, 'AF_PIN_TARGET_BASE': ''}
                result = subprocess.run([sys.executable, '-I', *command], cwd=ROOT,
                                        env=env, capture_output=True, text=True, timeout=300)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_nobuild_release_pr_runs_only_metadata_and_named_summaries(self):
        workflows = ROOT / '.github/workflows'
        source = (workflows / 'validate.yml').read_text()
        jobs = workflow_text.jobs(source)
        label = "contains(github.event.pull_request.labels.*.name, 'nobuild')"
        ordinary = "github.event_name != 'pull_request' || !" + label
        self.assertIn("NOBUILD: ${{ github.event_name == 'pull_request' && " + label + " }}", source)
        self.assertEqual(workflow_text.key(jobs['resolve'], 'if'), ordinary)
        workers = (
            'base', 'classes', 'container-probes', 'telemetry-build-smoke', 'telemetry-runtime-smoke',
            'base-lint-policy', 'build-test-archive', 'base-smoke', 'classes-sharded', 'build-release-bin',
        )
        self.assertEqual(set(jobs), {'resolve', 'lint', 'check', *workers})
        for worker in workers:
            needs = workflow_text.key(jobs[worker], 'needs')
            self.assertIn(needs, ('resolve', '[resolve, build-test-archive]'))
            self.assertNotIn('always()', workflow_text.key(jobs[worker], 'if') or '')
        self.assertIn("inputs.release && needs.resolve.outputs.release_build != 'true' && (" + ordinary + ')',
                      '\n'.join(jobs['check']))
        for gate, always_steps in (('lint', 1), ('check', 0)):
            with self.subTest(gate=gate), tempfile.TemporaryDirectory() as directory:
                active = [step for step in workflow_text.steps(jobs[gate])
                          if not any("env.NOBUILD != 'true'" in line for line in step)]
                self.assertEqual(len(active), always_steps + 1)
                if always_steps:
                    self.assertIn('actions/checkout@', active[0][0])
                exemption = active[-1]
                self.assertIn("        if: env.NOBUILD == 'true'", exemption)
                recipe = workflow_text.block(exemption, 'run')
                summary = Path(directory) / 'summary'
                if gate == 'lint':
                    self.assertIn('python3 -I "$checker/scripts/af-pin.py" --check --no-build', recipe)
                    self.check_nobuild_recipe(recipe, Path(directory), summary)
                else:
                    subprocess.run(['bash', '-e', '-c', recipe], cwd=ROOT, check=True,
                                   env={**os.environ, 'GITHUB_STEP_SUMMARY': str(summary)})
                self.assertIn('NOT RUN (nobuild PR exemption)', summary.read_text())
        self.assertIn('labeled, unlabeled', (workflows / 'ci.yml').read_text())
        self.assertNotIn('nobuild', (workflows / 'pr-report.yml').read_text())

    def test_nobuild_extracts_only_a_completed_reviewed_archive(self):
        jobs = workflow_text.jobs((ROOT / '.github/workflows/validate.yml').read_text())
        step, = (step for step in workflow_text.steps(jobs['lint'])
                 if 'Check pin metadata for the nobuild exemption' in step[0])
        recipe = workflow_text.block(step, 'run')
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            tools = scratch / 'bin'
            tools.mkdir()
            temporary = scratch / 'tmp'
            temporary.mkdir()
            summary = scratch / 'summary'
            trace = scratch / 'trace'
            archive = scratch / 'fixture.tar'
            checker = scratch / 'af-pin.py'
            checker.write_text('print("reviewed checker ran")\n')
            with tarfile.open(archive, 'w') as tar:
                tar.add(checker, arcname='scripts/af-pin.py')
            scripts = {
                'git': '''case "$1" in
  diff) exit 0 ;;
  archive)
    cat "$FIXTURE_ARCHIVE" || exit
    printf 'archive complete\n' >> "$TRACE"
    exit "$ARCHIVE_STATUS" ;;
  *) exit 98 ;;
esac
''',
                'tar': '''printf 'extract\n' >> "$TRACE"
test "$1" = -xf && test -f "$2" && test "$3" = -C &&
  test "${2%/*}" = "$4" && cmp -s "$FIXTURE_ARCHIVE" "$2" || exit 98
test "$TAR_STATUS" = 0 || exit "$TAR_STATUS"
exec "$REAL_TAR" "$@"
''',
            }
            for name, body in scripts.items():
                path = tools / name
                path.write_text('#!/bin/sh\n' + body)
                path.chmod(0o700)
            env = dict(os.environ, PATH=str(tools) + os.pathsep + os.environ['PATH'],
                       AF_PIN_TARGET_BASE='reviewed-base', TMPDIR=str(temporary),
                       FIXTURE_ARCHIVE=str(archive), REAL_TAR=shutil.which('tar'),
                       TRACE=str(trace), GITHUB_STEP_SUMMARY=str(summary))
            for archive_status, tar_status in ((0, 0), (141, 0), (0, 2)):
                with self.subTest(archive_status=archive_status, tar_status=tar_status):
                    trace.unlink(missing_ok=True)
                    summary.unlink(missing_ok=True)
                    result = subprocess.run(
                        ['bash', '-e', '-c', recipe], cwd=scratch, capture_output=True, text=True,
                        env=dict(env, ARCHIVE_STATUS=str(archive_status),
                                 TAR_STATUS=str(tar_status)))
                    self.assertEqual(result.returncode, archive_status or tar_status,
                                     result.stdout + result.stderr)
                    events = ['archive complete'] if archive_status else ['archive complete', 'extract']
                    self.assertEqual(trace.read_text().splitlines(), events)
                    self.assertEqual(list(temporary.iterdir()), [])
                    succeeded = archive_status == tar_status == 0
                    self.assertEqual('reviewed checker ran' in result.stdout, succeeded)
                    self.assertEqual(summary.is_file(), succeeded)

    def test_release_pr_workflow_prevents_opened_labeled_race_and_cancel_deadlock(self):
        workflows = ROOT / '.github/workflows'
        ci = (workflows / 'ci.yml').read_text()
        self.assertIn('ready_for_review', ci)
        guard = "!(startsWith(github.head_ref, 'release/') && github.event.pull_request.draft)"
        ci_jobs = workflow_text.jobs(ci)
        self.assertIn(
            "group: ci-${{ github.workflow }}-${{ github.ref }}"
            "${{ startsWith(github.head_ref, 'release/') && github.event.pull_request.draft && '-draft' || '' }}",
            ci)
        for job_name in ('validation', 'afl-native-reference'):
            self.assertIn(guard, workflow_text.key(ci_jobs[job_name], 'if') or '')
        validate = (workflows / 'validate.yml').read_text()
        val_jobs = workflow_text.jobs(validate)
        self.assertIn('plan_artifact: ${{ steps.retain.outputs.artifact-id }}', '\n'.join(val_jobs['resolve']))
        self.assertIn('scripts/attempt-ledger.py resolve-producer', '\n'.join(val_jobs['classes']))
        for gate in ('lint', 'check'):
            self.assertEqual(workflow_text.key(val_jobs[gate], 'if'), 'always() && !cancelled()')
            job = '\n'.join(val_jobs[gate])
            self.assertIn('pattern: validation-receipt-*-${{ github.run_id }}-*', job)
            self.assertIn('pattern: validation-base-*-${{ github.run_id }}-*', job)
            self.assertIn('pattern: validation-container-${{ github.run_id }}-*', job)
            self.assertIn('pattern: validation-telemetry-*-${{ github.run_id }}-*', job)
            self.assertIn('RUN_ATTEMPT: ${{ github.run_attempt }}', job)
            self.assertIn('--run-attempt "$RUN_ATTEMPT"', job)

    @fixture_umask()
    def check_nobuild_recipe(self, recipe, scratch, summary):
        records = PREFLIGHT.devrec_records
        root = scratch / 'checkout'
        for path in ('rust-toolchain.toml', 'scripts/af-pin.py',
                     'scripts/changelog-notes.py', 'scripts/prepare-release-pin.py', 'scripts/pin-release.sh',
                     'scripts/devrec_records.py', 'scripts/release_policy.py',
                     'scripts/performance/perflab/__init__.py'):
            destination = root / path
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, destination)
        for path in (Path('scripts/performance/perflab/_vendor'),
                     Path('scripts/vendor/devrec')):
            shutil.copytree(ROOT / path, root / path, ignore=shutil.ignore_patterns('__pycache__'),
                            copy_function=shutil.copyfile)
        fragments = root / records.RECORDS
        fragments.mkdir(parents=True)

        lock = root / '.af/af.lock'
        lock.parent.mkdir()
        # Use the exact published digests for the fixture's starting pin.
        import release_policy
        shipped_digests = release_policy.PUBLISHED_DIGESTS['0.15.3-rc.3']
        lock.write_text('version = 1\n\n[af]\nversion = "0.15.3-rc.3"\n\n[af.digests]\n'
                        + ''.join(f'{target} = "sha256:{digest}"\n'
                                  for target, digest in sorted(shipped_digests.items()))
                        + '\n[workers.bugs]\nversion = "1.0.0"\n')
        (root / 'CHANGELOG.md').write_text('# Changelog\n\n## [Unreleased]\n\n'
                                           '## [0.15.3-rc.4] - 2026-11-28\n\n'
                                           '- Fixture publication.\n\n'
                                           '## [0.15.3-rc.3] - 2026-11-27\n\n'
                                           '- Fixture publication.\n')
        original_bytes = lock.read_bytes()
        original = original_bytes.decode()
        original_changelog = (root / 'CHANGELOG.md').read_bytes()
        shipped = set(shipped_digests)
        bin_dir = scratch / 'bin'
        bin_dir.mkdir()
        for name in ('cargo', 'rustc', 'rustup', 'devrec', 'cc', 'curl', 'wget', 'gh',
                     'npm', 'npx', 'apt-get', 'brew', 'minisign'):
            stub = bin_dir / name
            stub.write_text('#!/bin/sh\nprintf "%s\\n" "$0 $*" >> "$BUILD_LOG"\nexit 99\n')
            stub.chmod(0o755)
        env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_ALLOW_PROTOCOL='',
                   CARGO_NET_OFFLINE='true', AF_DEVREC_TARGET_DIR=str(records.target_base()),
                   AF_PIN_TARGET_BASE='', AF_PIN_PUBLISHED_REPO='')
        build_log = scratch / 'build.log'
        cold = scratch / 'cold-target'
        cold_env = {**env, 'GITHUB_STEP_SUMMARY': str(summary), 'BUILD_LOG': str(build_log),
                    'PATH': str(bin_dir) + os.pathsep + env['PATH'],
                    'CARGO': str(bin_dir / 'cargo'), 'RUSTC': str(bin_dir / 'rustc'),
                    'AF_DEVREC_TARGET_DIR': str(cold), 'GIT_NO_REPLACE_OBJECTS': '1'}

        def git(*args):
            return subprocess.check_output(
                ['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', *args],
                cwd=root, env=env, text=True).strip()

        def run(command, status=0, diagnostic='', *, environment=env):
            result = subprocess.run(command, cwd=root, env=environment, capture_output=True, text=True)
            self.assertEqual(result.returncode, status, result.stdout + result.stderr)
            self.assertIn(diagnostic, result.stdout + result.stderr)
            return result.stdout, result.stderr

        def check(base, status=0, diagnostic='pins af'):
            result = run(['bash', '-e', '-c', recipe], status, diagnostic,
                         environment={**cold_env, 'AF_PIN_TARGET_BASE': base})
            self.assertFalse(build_log.exists())
            self.assertFalse(cold.exists())
            return result

        pin = ['python3', '-I', 'scripts/af-pin.py', '--check']
        matrix = ['python3', '-I', 'scripts/release_policy.py', '--matrix']
        devrec = [str(records.executable()), '--root', '.config/devrec']

        def expect_targets(expected):
            body, _ = run(matrix)
            self.assertEqual({row['target']: row for row in json.loads(body)['include']}, expected)
            return body

        def target_record(id_, target, order, runner='ubuntu-24.04', cross='zig-qemu', **fields):
            return {
                'schema_version': 1, 'id': id_, 'title': id_, 'kind': 'docs',
                'metadata': {'family': 'release-target', 'key': target},
                'body': json.dumps({'os': runner, 'cross': cross, 'order': order}), **fields,
            }

        def add_record(id_, target, order, **fields):
            path = records.RECORDS / (id_ + '.json')
            (root / path).write_bytes(records.json_bytes(target_record(id_, target, order, **fields)))
            return path.as_posix()

        def new_row(target):
            return {'target': target, 'os': 'ubuntu-24.04', 'cross': 'zig-qemu'}

        # Start the merge replay with a fixed inventory spanning compacted and
        # pending records. The live checkout has its own matrix and pin checks.
        starting_targets = (
            ('aarch64-apple-darwin', 'macos-latest', 'none'),
            ('x86_64-unknown-linux-musl', 'ubuntu-24.04', 'zig'),
            ('aarch64-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu'),
        )
        compacted = {}
        for index, (target, runner, cross) in enumerate(starting_targets, 1):
            id_ = f'release-target-{target}'
            if index == 1:
                compacted[id_] = target_record(id_, target, index * 10, runner, cross)
            else:
                add_record(id_, target, index * 10, runner=runner, cross=cross)
        (root / records.BASELINE).write_bytes(records.json_bytes({'schema_version': 1, 'records': compacted}))
        initial_matrix = {target: {'target': target, 'os': runner, 'cross': cross}
                          for target, runner, cross in starting_targets}

        git('init', '-q', '-b', 'main')
        git('add', '.')
        git('commit', '-qm', 'reviewed policy')
        base = git('rev-parse', 'HEAD')
        left, right, extra = RISCV, POWERPC, I686
        expect_targets(initial_matrix)
        run(pin)
        check(base)
        run([*pin, '--no-build'], 1, 'requires the reviewed PR base commit SHA',
            environment={**cold_env, 'AF_PIN_TARGET_BASE': ''})
        shadow = root / 'scripts/json.py'
        shadow.write_text('raise SystemExit("unreviewed checker import")\n')
        check(base)
        shadow.unlink()
        baseline_path = root / records.BASELINE
        reviewed_baseline = baseline_path.read_bytes()
        baseline_path.write_bytes(reviewed_baseline + b'\n')
        check(base, 1, 'DevRec record inputs differ from the reviewed PR base')
        baseline_path.write_bytes(reviewed_baseline)
        git('switch', '-q', '-c', 'checker-change', base)
        with (root / 'scripts/af-pin.py').open('a') as stream:
            stream.write('\n# A change to pin-check code.\n')
        git('add', 'scripts/af-pin.py')
        git('commit', '-qm', 'change the pin-check code')
        check(base, 1, 'Pin validation code differs from the reviewed PR base')
        git('switch', '-q', '--detach', base)
        for target in sorted(shipped):
            digest_line = next(line for line in original.splitlines() if line.startswith(target + ' = '))
            for replacement in ('', f'{target} = "sha256:invalid"'):
                with self.subTest(target=target, replacement=replacement):
                    lock.write_text(original.replace(digest_line, replacement))
                    check(base, 1, f'no digest for {target}')
        lock.write_text(original)

        features = [('left', left, 40), ('right', right, 50)]
        for branch, target, order in features:
            git('switch', '-q', '-c', branch, base)
            record = add_record(branch, target, order)
            git('add', record)
            git('commit', '-qm', branch)
            self.assertEqual(git('diff', '--name-only', base, 'HEAD'), record)
            check(base, 1, 'DevRec record inputs differ from the reviewed PR base')
            expect_targets({**initial_matrix, target: new_row(target)})
            run(pin, environment={**env, 'AF_PIN_TARGET_BASE': base})
            self.assertEqual(lock.read_bytes(), original_bytes)
            self.assertEqual((root / 'CHANGELOG.md').read_bytes(), original_changelog)
            self.assertEqual(git('status', '--porcelain'), '')

        rendered = []
        selected = {**initial_matrix, left: new_row(left), right: new_row(right)}
        for order in (features, list(reversed(features))):
            git('switch', '-q', '--detach', base)
            for branch, _, _ in order:
                previous = git('rev-parse', 'HEAD')
                git('merge', '-q', '--no-ff', '--no-edit', branch)
                check(previous, 1, 'DevRec record inputs differ from the reviewed PR base')
            combined = git('rev-parse', 'HEAD')
            self.assertEqual(set(git('diff', '--name-only', base, combined).splitlines()),
                             {(records.RECORDS / f'{side}.json').as_posix() for side in ('left', 'right')})
            # Future PRs against the merged base can use the cold path.
            (root / 'README.md').write_text('Documentation-only change.\n')
            git('add', 'README.md')
            git('commit', '-qm', 'ordinary non-policy PR')
            self.assertEqual(check(combined), run(pin))
            self.assertEqual(lock.read_bytes(), original_bytes)
            rendered.append((expect_targets(selected), run([*devrec, 'render', '--nightly'])[0]))
            digest_line = next(line for line in original.splitlines() if line.startswith(sorted(shipped)[0] + ' = '))
            lock.write_text(original.replace(digest_line, ''))
            diagnostic = f'no digest for {sorted(shipped)[0]}'
            check(combined, 1, diagnostic)
            run(pin, 1, diagnostic)
            lock.write_text(original)
        self.assertEqual(*rendered)
        self.check_release_pin_transition(root, scratch, env, selected, right, extra, pin, git, run, check)
        git('reset', '--hard', combined)

        # Untracked records also change the capture. Malformed input cannot claim the exemption.
        bad = fragments / 'malformed.json'
        bad.write_text('{')
        check(combined, 1, 'DevRec record inputs differ from the reviewed PR base')
        run(pin, 1, 'DevRec refused records')
        bad.unlink()

        duplicate = add_record('duplicate-left', left, 41)
        run(matrix, 1, 'competing AF records require an explicit successor')
        (root / duplicate).unlink()

        add_record('left-a', left, 41, revises='left', revision=2)
        add_record('left-b', left, 42, revises='left', revision=2)
        run(matrix, 1, 'competing revisions')
        add_record('left-resolved', left, 42, revises='left-a', revision=3,
                   supersedes=['left-a', 'left-b'])
        add_record('right-retired', right, 50, revises='right', revision=2, retired=True)
        git('add', records.RECORDS)
        git('commit', '-qm', 'resolve competing revisions and retire the other target')
        expect_targets({**initial_matrix, left: new_row(left)})
        check(combined, 1, 'DevRec record inputs differ from the reviewed PR base')
        revised = git('rev-parse', 'HEAD')
        self.assertEqual(check(revised), run(pin))

    def check_release_pin_transition(self, root, scratch, env, selected, omitted, extra, pin, git,
                                     run, check):
        assets = scratch / 'assets'
        assets.mkdir()
        bin_dir = scratch / 'release-bin'
        bin_dir.mkdir()
        gh = bin_dir / 'gh'
        gh.write_text('#!' + sys.executable + '\n' + """import json, os, sys
from pathlib import Path
endpoint = sys.argv[2]
root = Path(os.environ['FIXTURE_ASSETS'])
release = json.loads((root / 'release.json').read_text())
if endpoint == 'repos/fixture/repo/releases/tags/' + release['tag_name']:
    print(json.dumps(release))
else:
    prefix = 'repos/fixture/repo/releases/assets/'
    assert endpoint.startswith(prefix)
    asset = next(asset for asset in release['assets'] if asset['id'] == int(endpoint[len(prefix):]))
    sys.stdout.buffer.write((root / asset['name']).read_bytes())
""")
        gh.chmod(0o755)
        key = root / 'crates/af/keys/release.pub'
        key.parent.mkdir(parents=True)
        secret = scratch / 'release.key'
        minisign_ver = subprocess.run(['minisign', '-v'], capture_output=True, text=True, timeout=10)
        ver_match = re.search(r'minisign\s+(\d+)\.', minisign_ver.stdout + minisign_ver.stderr)
        ed25519_flags = ['-E'] if ver_match and int(ver_match.group(1)) >= 2 else []
        run(['minisign', '-G', '-W', *ed25519_flags, '-p', str(key), '-s', str(secret)])
        git('remote', 'add', 'origin', 'https://github.com/fixture/repo.git')
        git('add', 'crates/af/keys/release.pub')
        git('commit', '-qm', 'fixture release verification key')
        signed_env = {**env, 'FIXTURE_ASSETS': str(assets), 'GH_REPO': 'fixture/repo',
                      'PATH': str(bin_dir) + os.pathsep + env['PATH']}
        lock = root / '.af/af.lock'

        def sign_release(version, digests, *, missing=None):
            tag = f'v{version}'
            rows = {target: f'af-{tag}-{target}.tar.gz' for target in digests}
            (assets / 'SHA256SUMS').write_text(''.join(
                f'{digest}  {rows[target]}\n' for target, digest in sorted(digests.items())
                if target != missing))
            (assets / 'SHA256SUMS.minisig').unlink(missing_ok=True)
            run(['minisign', '-S', '-q', '-m', str(assets / 'SHA256SUMS'),
                 '-x', str(assets / 'SHA256SUMS.minisig'), '-s', str(secret),
                 '-t', 'af ' + tag])
            names = [*rows.values(), 'SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh']
            (assets / 'release.json').write_text(json.dumps({
                'tag_name': tag, 'draft': False, 'html_url': f'https://github.com/fixture/repo/releases/tag/{tag}',
                'assets': [{'id': number, 'name': name} for number, name in enumerate(names, 1)],
            }))

        # The source still pins RC3. First finish the outstanding RC4 pin with its
        # released archive hashes, as the next-release check requires in production.
        import release_policy

        rc4 = '0.15.3-rc.4'
        sign_release(rc4, release_policy.PUBLISHED_DIGESTS[rc4])
        refresh = ['bash', 'scripts/pin-release.sh']
        version = '0.15.3-rc.5'
        run([*pin[:-1], '--check-next', version], 1, 'it must pin the newest release')
        before = lock.read_bytes()
        git_dir = root / '.git'
        mode = stat.S_IMODE(git_dir.stat().st_mode)
        self.assertEqual(mode & 0o022, 0)
        git_dir.chmod(mode | 0o020)
        try:
            run([*refresh, rc4], 1, 'cannot acquire the private checkout lease', environment=signed_env)
        finally:
            git_dir.chmod(mode)
        directory = os.open(git_dir, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(directory, fcntl.LOCK_EX | fcntl.LOCK_NB)
            run([*refresh, rc4], 1, 'cannot acquire the private checkout lease', environment=signed_env)
        finally:
            os.close(directory)
        moved = root / 'git-metadata'
        git_dir.rename(moved)
        git_dir.symlink_to(moved, target_is_directory=True)
        try:
            run([*refresh, rc4], 1, 'cannot acquire the private checkout lease', environment=signed_env)
        finally:
            git_dir.unlink()
            moved.rename(git_dir)
        self.assertEqual(lock.read_bytes(), before)
        self.assertFalse((root / '.af/release-checksums' / f'v{rc4}').exists())
        run([*refresh, rc4], environment=signed_env)
        git('add', '.af/af.lock')
        git('commit', '-qm', 'verified outstanding release pin')
        run(pin)
        run([*refresh, rc4], diagnostic=f'already pins af {rc4}', environment=signed_env)
        self.assertEqual(git('status', '--porcelain'), '')
        run([*pin[:-1], '--check-next', version])
        before = git('rev-parse', 'HEAD')
        recording_base = before
        (root / 'changelog.d').mkdir()
        prepare = ['python3', 'scripts/changelog-notes.py', '--write-release', f'## [{version}] - today\n']
        run(prepare)
        verify = ['python3', '-I', 'scripts/release_policy.py', '--verify-release-targets', version]
        run(verify)
        changelog = root / 'CHANGELOG.md'
        generated = changelog.read_text()
        expected = f"<!-- af-release-targets:v1 {' '.join(sorted(selected))} -->"
        self.assertIn(expected, generated)
        incomplete = f"<!-- af-release-targets:v1 {' '.join(sorted(selected.keys() - {omitted}))} -->"
        changelog.write_text(generated.replace(expected, incomplete))
        run(verify, 1, 'snapshot differs from the reviewed matrix')
        git('restore', 'CHANGELOG.md')
        run(prepare)
        self.assertEqual(changelog.read_text(), generated)
        run(pin, environment={**env, 'AF_PIN_TARGET_BASE': before})
        git('add', 'CHANGELOG.md')
        git('commit', '-qm', 'prepare next release with both new targets')
        changelog.write_text(generated.replace(expected, incomplete))
        run(pin, 1, 'release target history changed', environment={**env, 'AF_PIN_TARGET_BASE': git('rev-parse', 'HEAD')})
        changelog.write_text(generated)

        # Even newer reviewed policy must not alter the expected inventory of the
        # release being pinned. Archive bytes and signatures are real fixture data.
        path = root / PREFLIGHT.devrec_records.RECORDS / 'post-release-target.json'
        path.write_text(json.dumps({
            'schema_version': 1, 'id': 'post-release-target', 'title': 'Later target', 'kind': 'docs',
            'metadata': {'family': 'release-target', 'key': extra},
            'body': json.dumps({'os': 'ubuntu-24.04', 'cross': 'zig-qemu', 'order': 90}),
        }))
        prepared = git('rev-parse', 'HEAD')
        git('add', str(path.relative_to(root)))
        git('commit', '-qm', 'new target for a later release')
        self.assertEqual(git('diff', '--name-only', prepared, 'HEAD'), path.relative_to(root).as_posix())
        archive_dir = scratch / 'archives'
        archive_dir.mkdir()
        digests = {}
        for target in sorted(selected):
            archive = archive_dir / f'af-v{version}-{target}.tar.gz'
            payload = archive_dir / 'target'
            payload.write_text(target + '\n')
            run(['tar', '-czf', str(archive), '-C', str(archive_dir), 'target'])
            digests[target] = hashlib.sha256(archive.read_bytes()).hexdigest()
        before = lock.read_bytes()
        base = git('rev-parse', 'HEAD')
        based = {**signed_env, 'AF_PIN_TARGET_BASE': base}
        evidence = root / '.af/release-checksums' / f'v{version}'
        sign_release(version, digests, missing=omitted)
        run([*refresh, version], 1, 'signed release pin preparation refused', environment=signed_env)
        self.assertEqual(lock.read_bytes(), before)
        self.assertFalse(evidence.exists())
        sign_release(version, digests)
        run([*refresh, version], environment=signed_env)
        pinned = lock.read_text()
        self.assertEqual(pinned.split('[workers.bugs]')[1], before.decode().split('[workers.bugs]')[1])
        self.assertEqual(
            dict(re.findall(r'^([a-z0-9_-]+) = "sha256:([0-9a-f]{64})"$',
                            pinned.split('[workers.bugs]')[0], re.M)), digests)
        run(pin)
        run(pin, environment=based)
        check(base, 1, 'a changed release pin requires ordinary signed validation')
        run(pin, 1, 'release already recorded at the reviewed PR base',
            environment={**env, 'AF_PIN_TARGET_BASE': recording_base})
        target = sorted(digests)[0]
        wrong = pinned.replace(digests[target], '0' * 64)
        lock.write_text(wrong)
        run(pin, 1, 'differs from the published digests')
        run(pin, 1, 'differs from the published digests', environment=based)
        check(base, 1, 'a changed release pin requires ordinary signed validation')
        lock.write_text(pinned)
        files = [evidence / name for name in ('SHA256SUMS', 'SHA256SUMS.minisig')]
        original_evidence = {path: path.read_bytes() for path in files}
        for path, body in original_evidence.items():
            self.assertEqual(body, (assets / path.name).read_bytes())
        files[1].unlink()
        run(pin, 1, 'missing or unexpected signed release checksum evidence')
        files[1].write_bytes(original_evidence[files[1]])
        files[0].write_bytes(original_evidence[files[0]] + b'tamper')
        run(pin, 1, 'signature does not verify')
        run(pin, 1, 'signature does not verify', environment=based)
        release_metadata = (assets / 'release.json').read_bytes()
        sign_release('0.15.3-rc.6', digests)
        for path in files:
            shutil.copyfile(assets / path.name, path)
        run(pin, 1, 'signed release version comment differs')
        for path, body in original_evidence.items():
            path.write_bytes(body)
            (assets / path.name).write_bytes(body)
        (assets / 'release.json').write_bytes(release_metadata)
        reviewed_key = key.read_bytes()
        key.write_bytes(reviewed_key + b'\n')
        run(pin, 1, 'release verification key differs from the reviewed PR base', environment=based)
        key.write_bytes(reviewed_key)
        git('add', '.af/af.lock', str(evidence.relative_to(root)))
        git('commit', '-qm', 'pin the exact signed fixture')
        run(pin, environment=based)
        run([*refresh, version], diagnostic=f'already pins af {version}', environment=signed_env)
        self.assertEqual(git('status', '--porcelain'), '')
        self.assertEqual(lock.read_text(), pinned)
        merged = git('rev-parse', 'HEAD')
        check(merged)
        lock.write_text(wrong)
        check(merged, 1, 'changed published digests without moving the release version')
        lock.write_text(pinned)
        files[0].write_bytes(original_evidence[files[0]] + b'tamper')
        check(merged, 1, 'signed release checksum evidence differs')
        files[0].write_bytes(original_evidence[files[0]])
        key.write_bytes(reviewed_key + b'\n')
        check(merged, 1, 'release verification key differs from the reviewed PR base')
        key.write_bytes(reviewed_key)
        for target in digests:
            lock.write_text(pinned.replace(f'{target} = "sha256:{digests[target]}"\n', ''))
            run(pin, 1, f'no digest for {target}')
        lock.write_text(pinned)
        stray = evidence.parent / 'unrelated'
        stray.write_bytes(b'not release evidence')
        run(pin, 1, 'release evidence may only be added', environment={**env, 'AF_PIN_TARGET_BASE': merged})
        check(merged, 1, 'release evidence may only be added')
        stray.unlink()

        # A later prepared release and a fresh feature PR can both carry the same
        # reviewed pin. The extra target applies only to that later release.
        later = '0.15.3-rc.6'
        run(['python3', 'scripts/changelog-notes.py', '--write-release', f'## [{later}] - today\n'])
        run(['python3', '-I', 'scripts/release_policy.py', '--verify-release-targets', later])
        run(pin, environment={**env, 'AF_PIN_TARGET_BASE': merged})
        git('add', 'CHANGELOG.md')
        git('commit', '-qm', 'prepare a later release without moving the published pin')
        feature_base = git('rev-parse', 'HEAD')
        (root / 'README.md').write_text('Fresh feature after later release preparation.\n')
        git('add', 'README.md')
        git('commit', '-qm', 'feature after the pin merge')
        run(pin, environment={**env, 'AF_PIN_TARGET_BASE': feature_base})
        check(feature_base)
        run([*refresh, version], diagnostic=f'already pins af {version}', environment=signed_env)
        self.assertEqual(git('status', '--porcelain'), '')
        self.assertEqual({path: path.read_bytes() for path in files}, original_evidence)

    def test_base_installs_real_signature_dependency_before_release_checks(self):
        workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        base = workflow.split('\n  base:\n', 1)[1].split('\n  classes:\n', 1)[0]
        self.assertIn('"ubuntu-latest", "macos-latest"', base)
        install, checks = base.split('      - name: Always-on format, lint, policy and binary smoke', 1)
        self.assertIn('make fmt lint base-check', checks)
        step = install.split('      - name: Install release-check signature verifier\n', 1)[1]
        self.assertIn('        shell: bash\n', step)
        script = '\n'.join(line[10:] for line in step.split('        run: |\n', 1)[1].splitlines())
        # Exercise the actual workflow shell without installing packages or contacting a service.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / 'commands'
            for name in ('sudo', 'brew'):
                stub = root / name
                stub.write_text('#!/bin/bash\nprintf "%s\\n" "${0##*/} $*" >> "$COMMAND_LOG"\n'
                                'exit "$INSTALL_EXIT"\n')
                stub.chmod(0o755)
            for runner, commands in (
                ('Linux', ['sudo apt-get update',
                           'sudo apt-get install -y --no-install-recommends minisign']),
                ('macOS', ['brew install minisign']),
            ):
                for exit_code in (0, 23):
                    with self.subTest(runner=runner, exit_code=exit_code):
                        log.write_text('')
                        result = subprocess.run([shutil.which('bash'), '-c', script],
                            env={'PATH': str(root), 'RUNNER_OS': runner,
                                 'COMMAND_LOG': str(log), 'INSTALL_EXIT': str(exit_code)},
                            capture_output=True, text=True)
                        self.assertEqual(result.returncode, exit_code, result.stderr)
                        self.assertEqual(log.read_text().splitlines(),
                                         commands if exit_code == 0 else commands[:1])
        policy = reviewed_policy()
        self.assertEqual(policy['pr_validation']['source_files']['.github/workflows/validate.yml'],
                         hashlib.sha256(workflow.strip().encode()).hexdigest())

    def test_release_publish_deduplicates_minisign_install_and_checks_presence(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text()
        jobs = workflow_text.jobs(workflow)
        for job_id in ('sign-bundle', 'qualify-aggregate', 'publish', 'pin'):
            job_text = '\n'.join(jobs[job_id])
            self.assertEqual(
                job_text.count('sudo apt-get install -y --no-install-recommends minisign'),
                1,
                f'{job_id} job must not install minisign twice',
            )
        sign_steps = workflow_text.steps(jobs['sign-bundle'])
        install_step = next(s for s in sign_steps if 'Ensure signature verifier is available' in s[0])
        sign_step = next(s for s in sign_steps if 'Checksum and sign' in s[0])
        self.assertNotIn('apt-get install', '\n'.join(sign_step))
        self.assertIn('minisign -v', '\n'.join(sign_step))

        script = workflow_text.block(install_step, 'run')
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            log = root / 'commands'
            sudo = root / 'sudo'
            chmod_bin = shutil.which('chmod')
            sudo.write_text(
                '#!/bin/bash\n'
                'printf "%s\\n" "sudo $*" >> "$COMMAND_LOG"\n'
                'if [[ "$*" == *"apt-get install"*"minisign"* ]]; then\n'
                '  printf "#!/bin/bash\\nprintf \\"minisign 0.11\\\\n\\"\\n" > "$BIN_DIR/minisign"\n'
                f'  "{chmod_bin}" +x "$BIN_DIR/minisign"\n'
                'fi\n'
            )
            sudo.chmod(0o755)
            # When minisign is absent, fallback apt-get install runs and verifies minisign -v.
            log.write_text('')
            res_absent = subprocess.run(
                [shutil.which('bash'), '-c', script],
                env={'PATH': str(root), 'BIN_DIR': str(root), 'COMMAND_LOG': str(log)},
                capture_output=True, text=True,
            )
            self.assertEqual(res_absent.returncode, 0, res_absent.stderr)
            self.assertEqual(
                log.read_text().splitlines(),
                ['sudo apt-get update', 'sudo apt-get install -y --no-install-recommends minisign'],
            )
            # When minisign -v succeeds (e.g., pre-baked image), apt-get is skipped.
            minisign_stub = root / 'minisign'
            minisign_stub.write_text('#!/bin/bash\nprintf "minisign 0.11\\n"\n')
            minisign_stub.chmod(0o755)
            log.write_text('')
            res_present = subprocess.run(
                [shutil.which('bash'), '-c', script],
                env={'PATH': str(root), 'BIN_DIR': str(root), 'COMMAND_LOG': str(log)},
                capture_output=True, text=True,
            )
            self.assertEqual(res_present.returncode, 0, res_present.stderr)
            self.assertEqual(log.read_text().splitlines(), [])

        # Confirm release.yml cargo-cache kind input is declared and used by cargo-cache/action.yml,
        # release.yml build uses sccache-cache, and repository rollback switches are wired from vars.*
        # in both release.yml and validate.yml.
        validate_workflow = (ROOT / '.github/workflows/validate.yml').read_text()
        for wf in (workflow, validate_workflow):
            self.assertIn("AF_ENABLE_SCCACHE: ${{ vars.AF_ENABLE_SCCACHE || 'true' }}", wf)
            self.assertIn("AF_ENABLE_OFFLINE_MIRROR: ${{ vars.AF_ENABLE_OFFLINE_MIRROR || 'true' }}", wf)
        build_text = '\n'.join(jobs['build'])
        self.assertIn('./.github/actions/sccache-cache', build_text)
        self.assertIn("kind: release-${{ matrix.target }}-${{ hashFiles('scripts/release-toolchain.txt') }}", build_text)
        cargo_cache = (ROOT / '.github/actions/cargo-cache/action.yml').read_text()
        self.assertIn('  kind:\n', cargo_cache)
        self.assertIn('${{ inputs.kind }}', cargo_cache)

    def test_reviewed_release_validation_binds_the_current_source_files(self):
        policy = reviewed_policy()
        for path, checksum in policy['pr_validation']['source_files'].items():
            with self.subTest(path=path):
                if path == 'devrec:test-catalog':
                    resolver = telemetry_lab.script_module(str(ROOT / 'scripts/test-classes.py'))
                    source = resolver.catalog_bytes().decode()
                else:
                    source = (ROOT / path).read_text()
                self.assertEqual(hashlib.sha256(source.strip().encode()).hexdigest(),
                                 checksum)

    def test_release_workflow_packages_with_the_admitted_runner(self):
        import release_policy

        workflow = (ROOT / '.github/workflows/release.yml').read_text()
        steps = workflow_text.steps(workflow_text.jobs(workflow)['build'])
        package = next(step for step in steps if step[0].endswith('Prove, plan, and package'))
        build = next(step for step in steps if step[0].endswith('name: Build'))
        self.assertEqual(workflow_text.env(package), {
            'AF_SELF_OFFLINE': '"1"', 'RELEASE_TAG': '${{ needs.resolve.outputs.tag }}',
            'TARGET': '${{ matrix.target }}', 'RUNNER_LABEL': '${{ matrix.os }}',
            'CROSS': '${{ matrix.cross }}',
        })
        self.assertEqual(workflow_text.env(build)['TARGET'], '${{ matrix.target }}')
        self.assertEqual(workflow_text.env(build)['CROSS'], '${{ matrix.cross }}')
        recipe = workflow_text.block(package, 'run')
        smoke_args = ['onboard', 'with space', '', '"quoted"', '$literal; *']
        supported = (
            ('aarch64-apple-darwin', 'macos-latest', 'none', None),
            ('x86_64-unknown-linux-musl', 'ubuntu-24.04', 'zig', None),
            ('aarch64-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu', 'qemu-aarch64-static'),
            (RISCV, 'ubuntu-24.04', 'zig-qemu', 'qemu-riscv64-static'),
            (POWERPC, 'ubuntu-24.04', 'zig-qemu', 'qemu-ppc64le-static'),
            (I686, 'ubuntu-24.04', 'zig-qemu', 'qemu-i386-static'),
        )

        with tempfile.TemporaryDirectory(prefix="release's $checkout ") as directory:
            root = Path(directory).resolve()
            scripts = root / 'scripts'
            scripts.mkdir()
            for name in ('release_policy.py', 'devrec_records.py'):
                shutil.copyfile(ROOT / 'scripts' / name, scripts / name)
            bin_dir = root / 'bin'
            bin_dir.mkdir()
            runner_temp = root / 'runner temp'
            runner_temp.mkdir()
            log = root / 'commands.jsonl'
            env = {**os.environ, 'PATH': str(bin_dir) + os.pathsep + os.environ['PATH'],
                   'RUNNER_TEMP': str(runner_temp), 'RELEASE_TAG': 'v1.2.3',
                   'COMMAND_LOG': str(log), 'BINARY_EXIT': '0'}

            def executable(path, body):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('#!' + sys.executable + '\n'
                                'import json, os, sys\n'
                                'from pathlib import Path\n'
                                'with open(os.environ["COMMAND_LOG"], "a") as stream:\n'
                                '    print(json.dumps(sys.argv), file=stream)\n' + body)
                path.chmod(0o755)

            executable(scripts / 'release-smoke.sh',
                       'os.execv(sys.argv[1], [sys.argv[1], *' + repr(smoke_args) + '])\n')
            executable(scripts / 'worker-admission.py',
                       'idx = sys.argv.index("--")\n'
                       'os.execvp(sys.argv[idx + 1], sys.argv[idx + 1:])\n')
            executable(scripts / 'ci-step.py', '')

            def run(body, target, runner, cross, **overrides):
                log.write_text('')
                result = subprocess.run(['bash', '-c', body], cwd=root, capture_output=True,
                                        text=True, timeout=30, env={
                                            **env, 'TARGET': target, 'RUNNER_LABEL': runner,
                                            'CROSS': cross, **overrides,
                                        })
                return result, [json.loads(line) for line in log.read_text().splitlines()]

            for target, runner, cross, emulator in supported:
                with self.subTest(target=target, cross=cross):
                    binary = root / 'target' / target / 'release/af'
                    executable(binary, '''args = sys.argv[1:]
if args == ['--version']:
    print('af 1.2.3')
elif args == ['--version', '--json']:
    print(json.dumps({'release_key': 'embedded'}))
sys.exit(int(os.environ['BINARY_EXIT']))
''')
                    if emulator:
                        executable(bin_dir / emulator, 'os.execv(sys.argv[1], sys.argv[1:])\n')
                    result, calls = run(workflow_text.block(build, 'run'), target, runner, cross)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    if cross == 'none':
                        expected_step = [
                            'scripts/ci-step.py', 'release-build', 'cargo', 'build',
                            '--release', '--locked', '--bin', 'af', '--target', target,
                        ]
                        expected_build_calls = [
                            ['scripts/worker-admission.py', 'supervise', '--', 'python3', *expected_step],
                            expected_step,
                        ]
                    else:
                        expected_step = [
                            'scripts/ci-step.py', 'release-build',
                            'python3', '-I', 'scripts/ci-linker-wrapper.py', '--exec', '--',
                            'cargo', 'zigbuild', '--release', '--locked', '--bin', 'af', '--target', target,
                        ]
                        expected_build_calls = [
                            ['scripts/worker-admission.py', 'supervise', '--no-configure-linker',
                             '--', 'python3', *expected_step],
                            expected_step,
                        ]
                    self.assertEqual(calls, expected_build_calls)
                    result, calls = run(recipe, target, runner, cross)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    wrapper = runner_temp / 'run-af'
                    expected = []
                    for args in (['--version'], ['--version', '--json'], smoke_args,
                                 *(['completions', shell] for shell in
                                   ('bash', 'zsh', 'fish', 'elvish', 'powershell')),
                                 ['self', 'man', 'dist/man']):
                        if args == smoke_args:
                            expected.append(['scripts/release-smoke.sh', str(wrapper),
                                             str(runner_temp / 'smoke')])
                        if emulator:
                            expected.append([str(bin_dir / emulator), str(binary), *args])
                        expected.append([str(binary), *args])
                    self.assertEqual(calls, expected)
                    archive = root / f'af-v1.2.3-{target}.tar.gz'
                    with tarfile.open(archive) as bundled:
                        self.assertEqual(bundled.extractfile('af').read(), binary.read_bytes())
                    archive.unlink()
                    result, calls = run(recipe, target, runner, cross, BINARY_EXIT='29')
                    self.assertEqual(result.returncode, 29, result.stderr)
                    self.assertEqual(calls, expected[:2 if emulator else 1])
                    self.assertFalse(archive.exists())

            for target, runner, cross in (
                (RISCV, 'ubuntu-24.04', 'zig'), (POWERPC, 'ubuntu-24.04', 'none'),
                ('aarch64-unknown-linux-musl', 'ubuntu-24.04', 'zig'),
                ('x86_64-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu'),
                (RISCV, 'ubuntu-24.04-arm', 'zig-qemu'),
                ('aarch64-apple-darwin', 'ubuntu-24.04', 'none'),
                ('aarch64-apple-darwin', 'macos-latest', 'zig-qemu'),
                ('x86_64-apple-darwin', 'macos-latest', 'none'),
                ('riscv64-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu'),
                ('s390x-unknown-linux-musl', 'ubuntu-24.04', 'zig-qemu'),
                ('$invalid; target', 'ubuntu-24.04', 'zig-qemu'),
            ):
                with self.subTest(target=target, runner=runner, cross=cross):
                    wrapper.unlink(missing_ok=True)
                    projected = {'release-target': {target: {'body': json.dumps({
                        'os': runner, 'cross': cross, 'order': 0,
                    })}}}
                    with self.assertRaisesRegex(ValueError, 'invalid release build target'):
                        release_policy.build_matrix(root, projected=projected)
                    result, calls = run(recipe, target, runner, cross)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn('invalid release build target', result.stderr)
                    self.assertEqual(calls, [])
                    self.assertFalse(wrapper.exists())

    def test_release_build_installs_private_account_dependencies_for_each_linux_target(self):
        from release_policy import build_matrix
        workflow = (ROOT / '.github/workflows/release.yml').read_text()
        build = '\n'.join(workflow_text.jobs(workflow)['build'])
        self.assertIn('scripts/release-smoke.sh "$run" "$RUNNER_TEMP/smoke"', build)
        before_build = build.split('      - name: Build\n', 1)[0]
        marker = '      - name: Install Linux smoke dependencies\n'
        self.assertIn(marker, before_build,
                      'Linux release smoke requires its bwrap namespace before binary execution')
        step = before_build.split(marker, 1)[1].split('      - name:', 1)[0]
        self.assertIn("        if: runner.os == 'Linux'\n", step)
        self.assertIn('        shell: bash\n', step)
        self.assertIn('run: bash scripts/prepare-linux-release-smoke.sh', step)
        script = (ROOT / 'scripts/prepare-linux-release-smoke.sh').read_text()
        proof = (ROOT / '.github/workflows/release-namespace-proof.yml').read_text()
        self.assertIn('runs-on: ubuntu-24.04', proof)
        self.assertIn('run: bash scripts/prepare-linux-release-smoke.sh', proof)
        self.assertIn('persist-credentials: false', proof)
        self.assertIn('matrix: ${{ fromJSON(needs.resolve.outputs.build_matrix) }}', build)
        linux = [row for row in build_matrix(ROOT)['include'] if row['os'].startswith('ubuntu-')]
        self.assertLessEqual({
            ('x86_64-unknown-linux-musl', 'zig'),
            ('aarch64-unknown-linux-musl', 'zig-qemu'),
        }, {(row['target'], row['cross']) for row in linux})
        self.assertIn('in_private_account_namespace()', script)
        self.assertIn('assert os.geteuid() != 0', script)
        self.assertIn("python3 -I -B - <<'PY'", script)
        self.assertIn("[sys.executable, '-I', '-B', '-c'", script)
        self.assertNotIn('sysctl', script)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'scripts').mkdir()
            helper = root / 'scripts/prepare-linux-release-smoke.sh'
            helper.write_text(script)
            log = root / 'commands'
            sudo = root / 'sudo'
            sudo.write_text("""#!/bin/bash
printf '%s\\n' "sudo $*" >> "$COMMAND_LOG"
if [[ "$1" == test ]]; then exit "$PROFILE_EXISTS"; fi
if [[ "$1" == "$FAIL_AT" || "$*" == "$FAIL_AT" ]]; then exit 23; fi
""")
            sudo.chmod(0o755)
            python = root / 'python3'
            python.write_text("""#!/bin/bash
printf '%s\\n' "python3 $*" >> "$COMMAND_LOG"
if [[ "$FAIL_AT" == probe ]]; then exit 23; fi
""")
            python.chmod(0o755)
            # dirname is the only filesystem utility used outside the sudo boundary.
            (root / 'dirname').symlink_to(shutil.which('dirname'))
            packaged = '/usr/share/apparmor/extra-profiles/bwrap-userns-restrict'
            active = '/etc/apparmor.d/bwrap-userns-restrict'
            for row in linux:
                target = row['target']
                for exists in (0, 1):
                    commands = ['sudo apt-get update',
                        'sudo apt-get install -y --no-install-recommends bubblewrap apparmor-profiles',
                        'sudo test -e ' + active,
                        ('sudo cmp -- ' if exists == 0 else 'sudo install -m 0644 -- ') +
                        packaged + ' ' + active,
                        'sudo apparmor_parser -r -- ' + active, 'python3 -I -B -']
                    for fail_at in ('', 'apt-get update', 'apt-get install -y --no-install-recommends bubblewrap apparmor-profiles',
                                    'cmp' if exists == 0 else 'install', 'apparmor_parser', 'probe'):
                        with self.subTest(target=target, exists=exists, fail_at=fail_at):
                            log.write_text('')
                            result = subprocess.run([shutil.which('bash'), str(helper)],
                                env={'PATH': str(root), 'COMMAND_LOG': str(log),
                                     'PROFILE_EXISTS': str(exists), 'FAIL_AT': fail_at},
                                capture_output=True, text=True)
                            self.assertEqual(result.returncode, 23 if fail_at else 0, result.stderr)
                            expected = commands
                            if fail_at:
                                index = next(i for i, command in enumerate(commands)
                                    if (command.startswith('sudo ' + fail_at) if fail_at != 'probe'
                                        else command.startswith('python3 ')))
                                expected = commands[:index + 1]
                            self.assertEqual(log.read_text().splitlines(), expected)



class ReleaseContract(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        copy_inputs(ROOT, self.root)
        self.version('0.15.1-rc.3')

    def test_read_only_source_copies_allow_all_contract_mutations(self):
        # Model the AF gate's sealed source even in a writable developer checkout.
        source = self.root / 'sealed'
        source.mkdir()
        copy_inputs(ROOT, source)
        files = [source / 'scripts/telemetry-overhead.py', *sorted((source / 'schemas').iterdir())]
        original = {path: path.read_bytes() for path in files}
        for path in files:
            path.chmod(0o444)
        (source / 'schemas').chmod(0o555)
        self.addCleanup((source / 'schemas').chmod, 0o755)
        destination = self.root / 'mutable'
        destination.mkdir()
        copy_inputs(source, destination)
        script = destination / 'scripts/telemetry-overhead.py'
        declaration = destination / 'scripts/release-contract.json'
        document = json.loads(declaration.read_text())
        document['version'] = '9.0.0'
        declaration.write_text(json.dumps(document))
        (destination / 'Cargo.toml').write_text('[workspace.package]\nversion = "9.0.0"\n')
        self.assertEqual(PREFLIGHT.check(destination), '9.0.0')
        schema = destination / 'schemas' / next(iter(contracts.schema_documents()))
        schema.write_text('{}')
        with self.assertRaisesRegex(ValueError, 'stale'):
            PREFLIGHT.check(destination)
        schema.unlink()
        with self.assertRaisesRegex(ValueError, 'missing'):
            PREFLIGHT.check(destination)
        schema.write_bytes(original[source / 'schemas' / schema.name])
        (schema.parent / 'performance-retired-v0.json').write_text('{}')
        with self.assertRaisesRegex(ValueError, 'retired or unowned'):
            PREFLIGHT.check(destination)
        for path, data in original.items():
            self.assertEqual(path.read_bytes(), data)
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o444)
        self.assertEqual(stat.S_IMODE((source / 'schemas').stat().st_mode), 0o555)

    def version(self, version):
        (self.root / 'Cargo.toml').write_text(
            '[workspace]\nexclude = ["scripts/vendor/devrec"]\n[workspace.package]\nversion = "%s"\n' % version)

    def test_explicit_compatible_version_passes(self):
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')
        for version in ('0.15.1-rc.4', '9.0.0'):
            self.version(version)
            with patch.object(PREFLIGHT, 'source_identity', return_value='a' * 40), \
                    patch.object(PREFLIGHT, 'verify_clean_inputs'):
                PREFLIGHT.prepare(self.root, 'a' * 40)
            self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), version)
            declaration = json.loads((self.root / 'scripts/release-contract.json').read_text())
            self.assertEqual(declaration['source'], 'a' * 40)

    def test_published_adoption_contract_can_only_be_retained_or_advanced(self):
        guard = PREFLIGHT.kernel_guard
        published = (ROOT / guard.RELEASE_CONTRACT).read_bytes()
        if json.loads(published)['version'] != guard.DEVREC_ADOPTION_VERSION:
            self.skipTest('checkout has prepared a subsequent release')
        self.assertEqual(guard._sha(published), guard.DEVREC_ADOPTION_CONTRACT)
        path = self.root / guard.RELEASE_CONTRACT
        path.write_bytes(published)
        self.version(guard.DEVREC_ADOPTION_VERSION)
        self.assertEqual(PREFLIGHT.check(self.root), guard.DEVREC_ADOPTION_VERSION)
        with self.assertRaisesRegex(ValueError, 'requires a prepared release'):
            PREFLIGHT.check(self.root, verify_bound=True)
        path.write_bytes(published + b'\n')
        with self.assertRaisesRegex(ValueError, 'exact DevRec migration base and contract'):
            PREFLIGHT.check(self.root)
        path.write_bytes(published)
        with patch.object(PREFLIGHT, 'source_identity', return_value='a' * 40), \
                patch.object(PREFLIGHT, 'verify_clean_inputs'):
            with self.assertRaisesRegex(ValueError, 'must advance'):
                PREFLIGHT.prepare(self.root, 'a' * 40)
            self.assertEqual(path.read_bytes(), published)
            self.version('0.15.3-rc.10')
            self.assertEqual(PREFLIGHT.prepare(self.root, 'a' * 40), guard.DEVREC_ADOPTION_VERSION)
        prepared = json.loads(path.read_bytes())
        self.assertEqual(prepared['schema'], 'af.dev-release-contract/2')
        self.assertEqual(prepared['source'], 'a' * 40)
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.3-rc.10')

    def test_current_graph_artifact_version_is_checked_independently_of_payload_schema(self):
        path = self.root / 'schemas' / PREFLIGHT.af_wire.current_schema_filename('compiled-task')
        document = json.loads(path.read_bytes())
        payload_schema = PREFLIGHT.af_wire.current_const('compiled-task')
        document['title'] = f'CompiledTask@4 ({payload_schema})'
        path.write_text(json.dumps(document))
        with self.assertRaisesRegex(ValueError, 'differs from the Python wire identity'):
            PREFLIGHT.check(self.root, verify_bound=True)

    def test_current_graph_filename_follows_the_payload_inventory(self):
        family = 'compiled-task'
        old = self.root / 'schemas' / PREFLIGHT.af_wire.current_schema_filename(family)
        document = json.loads(old.read_bytes())
        next_version = int(old.stem.rsplit('-v', 1)[1]) + 1
        next_schema = f'af.{family}/{next_version}'
        document['$id'] = f'urn:af:schema:{family}:{next_version}'
        document['properties']['schema']['const'] = next_schema
        new = old.with_name(f'{family}-v{next_version}.json')
        new.write_text(json.dumps(document))

        with self.assertRaisesRegex(ValueError, 'differs from the latest published schema'):
            PREFLIGHT.check(self.root, verify_bound=True)
        declaration = self.root / 'scripts/release-contract.json'
        bound = json.loads(declaration.read_bytes())
        old.write_text('{}')
        bound['capabilities'] = PREFLIGHT.capabilities(self.root)
        declaration.write_text(json.dumps(bound))
        with patch.dict(PREFLIGHT.af_wire.CONSTANTS, {(family, 'schema'): next_schema}):
            self.assertEqual(PREFLIGHT.af_wire.current_schema_filename(family), new.name)
            self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')
            new.unlink()
            with self.assertRaisesRegex(ValueError, 'differs from the latest published schema'):
                PREFLIGHT.check(self.root, verify_bound=True)

    def test_current_scenario_contracts_are_declared_and_drift_is_refused(self):
        policy = reviewed_policy()
        # Independent expectations: do not infer the current generation from either the
        # declaration or the schemas being checked. Both can drift together.
        expected = {'scenario-store': 18, 'scenario-driver': 2,
                    'scenario-adapter-response': 3, 'github-adapter-state': 9,
                    'git-candidate-source-request': 2, 'git-candidate-source': 2, 'scenario': 12, 'scenario-bundle': 12,
                    'scenario-pin': 12, 'scenario-run': 12, 'scenario-list': 12,
                    'ant': 12, 'ant-pin': 13, 'ant-tick': 13, 'ant-state': 14,
                    'ant-inspection': 9, 'ant-list': 14,
                    'scenario-policy': 8, 'implementation-startup-scope': 2, 'implementation-startup-failure': 1,
                    'scenario-task-template': 2, 'scenario-template-pin': 2,
                    'scenario-artifact': 1}
        for name, version in expected.items():
            relative = 'schemas/%s-v%s.json' % (name, version)
            with self.subTest(schema=relative):
                self.assertIn('af/%s@%s' % (name, version), policy['required_features'][relative])
                path = self.root / relative
                original = path.read_bytes()
                document = json.loads(original)
                self.assertEqual(document['properties']['schema']['const'], 'af/%s@%s' % (name, version))
                for invalid in ('af/foreign@1', 'af/%s@%s' % (name, version - 1)):
                    document['properties']['schema']['const'] = invalid
                    path.write_text(json.dumps(document))
                    with self.assertRaisesRegex(ValueError, 'capabilities differ'):
                        PREFLIGHT.check(self.root, verify_bound=True)
                    path.write_bytes(original)
                retired = self.root / ('schemas/%s-v%s.json' % (name, version - 1))
                self.assertFalse(retired.exists(), 'retired schema must not remain published')
                self.assertNotIn(retired.relative_to(self.root).as_posix(), policy['required_features'])
                retired.write_bytes(original)
                with self.assertRaisesRegex(ValueError, 'capabilities differ'):
                    PREFLIGHT.check(self.root, verify_bound=True)
                retired.unlink()
        template = json.loads((self.root / 'schemas/scenario-task-template-v2.json').read_text())
        self.assertIn('authority_id', template['required'])
        self.assertIn('bindings', template['required'])
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')

    def test_combined_contracts_are_bound_by_one_declaration(self):
        # Neither merge parent's capability pin covers the combined schema closure.
        policy = reviewed_policy()
        expected = {
            'task-wake-route-v1.json': 'af/task-wake-route@1',
            'task-wake-status-v2.json': 'af/task-wake-status@2',
            'scenario-v12.json': 'af/scenario@12',
            'scenario-artifact-v1.json': 'af/scenario-artifact@1',
            'cluster-ant-occurrence-v1.json': 'af/cluster-ant-occurrence@1',
            'cluster-ant-registration-v2.json': 'af/cluster-ant-registration@2',
            'cluster-artifacts-v5.json': 'af/cluster-artifacts@5',
            'cluster-identity-v2.json': 'af/cluster-identity@2',
            'cluster-mac-assignment-v1.json': 'af/cluster-mac-assignment@1',
            'cluster-profile-v2.json': 'af/cluster-profile@2',
            'cluster-mac-registration-v2.json': 'af/cluster-mac-registration@2',
            'cluster-metadata-v4.json': 'af/cluster-metadata@4',
            'cluster-task-inputs-v1.json': 'af/cluster-task-inputs@1',
            'backlog-scenario-artifact-v1.json': 'af/backlog-scenario-artifact@1',
            'ci-health-snapshot-v1.json': 'af.ci-health-snapshot/1',
            'ci-health-notification-v5.json': 'af.ci-health-notification/5',
            'scenario-ci-diagnosis-v2.json': 'af/scenario-ci-diagnosis@2',
            'scenario-ci-notification-evidence-v2.json': 'af/scenario-ci-notification-evidence@2',
            'scenario-store-v18.json': 'af/scenario-store@18',
            'scenario-driver-v2.json': 'af/scenario-driver@2',
            'implementation-startup-scope-v2.json': 'af/implementation-startup-scope@2',
            'performance-executor-v5.json': 'af.perf-executor/5',
            'performance-history-v2.json': 'af.perf-history/2',
            'performance-equivalence-v2.json': 'af.perf-equivalence/2',
            'performance-schedule-v3.json': 'af.perf-schedule/3',
            'performance-run-v8.json': 'af.perf-run/8',
            'performance-supervisor-request-v5.json': 'af.perf-supervisor-request/5',
            'performance-supervisor-result-v6.json': 'af.perf-supervisor-result/6',
        }
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')
        for name, identity in expected.items():
            path = self.root / 'schemas' / name
            original = path.read_bytes()
            document = json.loads(original)
            with self.subTest(schema=name):
                self.assertEqual(document['properties']['schema']['const'], identity)
                self.assertFalse(document['additionalProperties'])
                if name in ('cluster-ant-registration-v2.json', 'cluster-ant-occurrence-v1.json',
                            'cluster-artifacts-v5.json', 'cluster-identity-v2.json',
                            'cluster-mac-assignment-v1.json', 'cluster-profile-v2.json',
                            'cluster-mac-registration-v2.json', 'cluster-metadata-v4.json',
                            'cluster-task-inputs-v1.json',
                            'scenario-artifact-v1.json', 'backlog-scenario-artifact-v1.json',
                            'scenario-ci-diagnosis-v2.json', 'scenario-ci-notification-evidence-v2.json',
                            'performance-executor-v5.json', 'performance-history-v2.json',
                            'performance-equivalence-v2.json', 'performance-schedule-v3.json'):
                    self.assertIn(identity, policy['required_features']['schemas/' + name])
                # Even a semantically harmless byte change must invalidate the pin.
                path.write_bytes(original + b'\n')
                with self.assertRaisesRegex(ValueError, 'stale|capabilities differ'):
                    PREFLIGHT.check(self.root, verify_bound=True)
            path.write_bytes(original)
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')

    def test_project_backlog_schema_bytes_are_bound_by_the_release_contract(self):
        for name in ('backlog-v2.json', 'backlog-record-v2.json',
                     'backlog-schedule-v3.json', 'backlog-batch-record-v6.json', 'run-event-v6.json'):
            with self.subTest(schema=name):
                path = self.root / 'schemas' / name
                original = path.read_bytes()
                path.write_bytes(original + b'\n')
                try:
                    with self.assertRaisesRegex(ValueError, 'capabilities differ'):
                        PREFLIGHT.check(self.root, verify_bound=True)
                finally:
                    path.write_bytes(original)
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '0.15.1-rc.3')

    def test_binding_matches_schema_and_refuses_unknown_fields(self):
        schema = json.loads((ROOT / 'scripts/release-contract-binding-v2.schema.json').read_bytes())
        path = self.root / 'scripts/release-contract.json'
        value = json.loads(path.read_bytes())
        self.assertEqual(set(value), set(schema['required']))
        self.assertEqual(set(value), set(schema['properties']))
        for key, contract in schema['properties'].items():
            if 'const' in contract:
                self.assertEqual(value[key], contract['const'])
            else:
                self.assertRegex(value[key], contract['pattern'])
        value['receipt'] = 'af/TaskCheckReceipt@2'
        path.write_text(json.dumps(value))
        with self.assertRaisesRegex(ValueError, 'invalid release contract identity'):
            PREFLIGHT.check(self.root)

    def test_preparation_binds_combined_capabilities_and_retries_identically(self):
        sealed = self.root / 'sealed'
        sealed.mkdir()
        copy_inputs(ROOT, sealed)
        fixtures = sealed / 'fixtures/telemetry-bench'
        fixtures.chmod(0o555)
        self.addCleanup(fixtures.chmod, 0o755)
        self.root = self.root / 'checkout'
        self.root.mkdir()
        copy_inputs(sealed, self.root)
        self.version('0.15.1-rc.3')
        # Use a disposable source checkout. A review can merge fixture additions, but a
        # working-tree edit to those same files must not enter the release binding.
        def git(*argv):
            return subprocess.check_output(
                ['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                 '-c', 'core.hooksPath=/dev/null', *argv], cwd=self.root, text=True).strip()

        git('init', '-q')
        first = self.root / 'fixtures/telemetry-bench/combined-a'
        second = self.root / 'fixtures/telemetry-bench/combined-b'
        first.write_text('independent A')
        second.write_text('independent B')
        git('add', '.')
        git('commit', '-qm', 'combined source')
        source = git('rev-parse', 'HEAD')
        self.version('9.0.0')
        path = self.root / 'scripts/release-contract.json'
        before = path.read_bytes()
        with self.assertRaisesRegex(ValueError, 'checked-out source'):
            PREFLIGHT.prepare(self.root, 'a' * 40)
        first.write_text('dirty')
        with self.assertRaisesRegex(ValueError, 'inputs differ'):
            PREFLIGHT.prepare(self.root, source)
        self.assertEqual(path.read_bytes(), before)
        first.write_text('independent A')
        (self.root / '.git/info/exclude').write_text('**/unreviewed.key\n')
        ignored = first.with_name('unreviewed.key')
        ignored.write_text('not captured')
        with self.assertRaisesRegex(ValueError, 'inputs differ'):
            PREFLIGHT.prepare(self.root, source)
        ignored.unlink()
        self.assertEqual(PREFLIGHT.prepare(self.root, source), '0.15.1-rc.3')
        prepared = path.read_bytes()
        self.assertEqual(json.loads(prepared)['source'], source)
        self.assertEqual(PREFLIGHT.prepare(self.root, source), '9.0.0')
        self.assertEqual(path.read_bytes(), prepared)
        self.assertEqual(PREFLIGHT.check(self.root, verify_bound=True), '9.0.0')
        second.write_text('changed')
        with self.assertRaisesRegex(ValueError, 'capabilities differ'):
            PREFLIGHT.check(self.root, verify_bound=True)
        self.assertFalse((fixtures / 'combined-a').exists())
        self.assertEqual(stat.S_IMODE(fixtures.stat().st_mode), 0o555)

    def test_undeclared_and_incompatible_versions_fail(self):
        for version in ('9.0.0', '0.13.0', '0.11.9', '0.0.0', '0.14.0',
                        '0.14.0-rc.8', '0.15.1', '0.15.1-rc.4',
                        '0.15.1-rc.1+unknown', '0.15.1-rc.2+unknown', '0.15.1-rc.20',
                        '0.15.1-rc.3+unknown', '0.15.1-rc.30',
                        '0.14.0-nightly.20261102', '0.14.0-rc.5+unknown', '0.14.0-rc.7+unknown'):
            self.version(version)
            with self.assertRaises(ValueError):
                PREFLIGHT.check(self.root, verify_bound=True)

    def test_declared_release_cannot_select_a_retired_workload_or_receipt(self):
        path = self.root / 'scripts/telemetry-overhead.py'
        current = path.read_text()
        for old, retired in (("CURRENT_CONTRACT = 'native-task-review@1'",
                              "CURRENT_CONTRACT = 'check-receipt@2'"),
                             ("CHECK_RECEIPT_CURRENT = 'af/TaskCheckReceipt@2'",
                              "CHECK_RECEIPT_CURRENT = 'af/TaskCheckReceipt@1'")):
            with self.subTest(retired=retired):
                path.write_text(current.replace(old, retired))
                with self.assertRaisesRegex(ValueError, 'current committed fixtures'):
                    PREFLIGHT.check(self.root, verify_bound=True)

    def test_stale_missing_and_retired_lab_schemas_fail(self):
        name = next(iter(contracts.schema_documents()))
        path = self.root / 'schemas' / name
        original = path.read_bytes()
        path.write_text('{}')
        with self.assertRaisesRegex(ValueError, 'stale'):
            PREFLIGHT.check(self.root, verify_bound=True)
        path.unlink()
        with self.assertRaisesRegex(ValueError, 'missing'):
            PREFLIGHT.check(self.root, verify_bound=True)
        path.write_bytes(original)
        (path.parent / 'performance-retired-v0.json').write_text('{}')
        with self.assertRaisesRegex(ValueError, 'retired or unowned'):
            PREFLIGHT.check(self.root, verify_bound=True)

    def test_only_the_four_rust_owned_schemas_are_excluded(self):
        self.assertEqual(len(contracts.RUST_OWNED_SCHEMAS), 4)
        for name in contracts.RUST_OWNED_SCHEMAS:
            self.assertTrue((self.root / 'schemas' / name).is_file())
            self.assertNotIn(name, contracts.lab_schema_names(self.root / 'schemas'))
        PREFLIGHT.check(self.root, verify_bound=True)

    def test_missing_smoke_artifact_names_captured_stderr(self):
        smoke = telemetry_lab.script_module('scripts/performance/tests/telemetry_runtime_smoke.py')
        with self.assertRaisesRegex(AssertionError, 'named by no fixture contract'):
            from perflab.telemetry_exec import Outcome
            smoke.failed_task_document(self.root,
                Outcome(1, b'', 0, b'0.99.0 is named by no fixture contract', 52, 0))

    def test_disk_refusal_smoke_requires_incomplete_and_preserves_guards(self):
        smoke = telemetry_lab.script_module('scripts/performance/tests/telemetry_runtime_smoke.py')
        registry, _ = telemetry_lab.load_registry()
        config = telemetry_lab.configuration(registry, 'pr', rounds=1, pairs=1,
                                             scale='smoke', corpus_runs=10)
        document = {
            'phase': {'kind': 'finished'},
            'result': {'execution': 'incomplete', 'acceptance': 'inconclusive'},
            'attempts': 1,
            'run_reports': [{'report': {'nodes': [
                {'node': 'root.nodes.check', 'outcome': {'kind': 'completed'}}]}}],
            'runtime_observations': [],
        }
        diagnostic = b'insufficient_disk: finished/gate_failed/preflight_failed'
        for case in ('valid', 'exhausted', 'completed', 'accepted', 'attempts', 'phase',
                     'check', 'evidence', 'runtime', 'disk', 'cause', 'cleanup'):
            with self.subTest(case=case), tempfile.TemporaryDirectory() as directory:
                receipt = json.loads(json.dumps(document))
                stderr = diagnostic
                if case in ('exhausted', 'completed'):
                    receipt['result']['execution'] = case
                elif case == 'accepted':
                    receipt['result']['acceptance'] = 'satisfied'
                elif case == 'attempts':
                    receipt['attempts'] = 2
                elif case == 'phase':
                    receipt['phase']['kind'] = 'running'
                elif case == 'check':
                    receipt['run_reports'][0]['report']['nodes'][0]['outcome']['kind'] = 'failed'
                elif case == 'evidence':
                    receipt['run_reports'][0]['report']['error'] = 'Task runtime evidence cannot be empty'
                elif case == 'runtime':
                    receipt['runtime_observations'] = [{}]
                elif case == 'disk':
                    stderr = b'finished/gate_failed/preflight_failed'
                elif case == 'cause':
                    stderr = b'insufficient_disk:'

                calls = []
                def run(execution):
                    calls.append(execution)
                    path = Path(execution.cwd) / 'bench/telemetry-bench-concurrent/00-off'
                    path.mkdir(parents=True)
                    (path / 'stdout').write_text(json.dumps(receipt))
                    (path / 'stderr').write_bytes(stderr)
                    return smoke.telemetry_exec.Outcome(
                        code=1, cleanup='uncertain' if case == 'cleanup' else 'confirmed')

                own = Path(directory) / 'execution'
                executor = SimpleNamespace(directory=str(own), python=sys.executable, run=run)
                if case == 'valid':
                    smoke.exercise(executor, registry, config, '/unused/af', refuse=True)
                    self.assertFalse(own.exists())
                else:
                    with self.assertRaises(AssertionError):
                        smoke.exercise(executor, registry, config, '/unused/af', refuse=True)
                    self.assertTrue(own.exists(), 'failed evidence must be retained')
                self.assertEqual(len(calls), 1)
                self.assertIn('--keep', calls[0].argv)

    def test_real_preflight_cli_and_schema_writer_refuse_drift(self):
        shutil.copy(ROOT / 'scripts/release-contract.py', self.root / 'scripts')
        shutil.copy(ROOT / 'scripts/devrec_records.py', self.root / 'scripts')
        shutil.copytree(ROOT / 'scripts/vendor/devrec', self.root / 'scripts/vendor/devrec')
        shutil.copyfile(ROOT / 'rust-toolchain.toml', self.root / 'rust-toolchain.toml')
        env = dict(os.environ, AF_DEVREC_TARGET_DIR=str(PREFLIGHT.devrec_records.target_base()))
        lab = self.root / 'scripts/performance'
        lab.mkdir(exist_ok=True)
        shutil.copytree(ROOT / 'scripts/performance/perflab', lab / 'perflab', dirs_exist_ok=True)
        shutil.copy(ROOT / 'scripts/performance/schemas.py', lab)
        def run(script, *args):
            return subprocess.run([sys.executable, '-I', str(self.root / script), *args],
                                  capture_output=True, text=True, cwd=self.root, env=env)
        result = run('scripts/release-contract.py')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.version('0.15.1-rc.3')
        result = run('scripts/release-contract.py')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('0.15.1-rc.3 explicitly selects current telemetry fixtures', result.stdout)
        self.version('0.15.1-rc.4')
        result = run('scripts/release-contract.py')
        self.assertEqual(result.returncode, 1)
        self.assertIn('named by no fixture contract', result.stderr)
        self.version('9.0.0')
        result = run('scripts/release-contract.py')
        self.assertEqual(result.returncode, 1)
        self.assertIn('named by no fixture contract', result.stderr)
        retired = self.root / 'schemas/performance-retired-v0.json'
        retired.write_text('{}')
        result = run('scripts/performance/schemas.py', '--write')
        self.assertEqual(result.returncode, 1)
        self.assertIn('retired or unowned', result.stderr)
        self.assertTrue(retired.exists(), 'retired schemas require explicit removal')
        for name in contracts.RUST_OWNED_SCHEMAS:
            self.assertEqual((self.root / 'schemas' / name).read_bytes(),
                             (ROOT / 'schemas' / name).read_bytes())

    def test_always_run_and_release_preparation_wiring(self):
        make = (ROOT / 'Makefile').read_text()
        recipe = make.split('release-check:\n', 1)[1].split('\n\n', 1)[0]
        self.assertIn('scripts/release-contract.py', recipe)
        self.assertIn('base-check: release-check', make)
        self.assertIn('override _HARNESS_CHECK := --preflight', make)
        self.assertIn('task-gate-check: override _HARNESS_CHECK := --development-preflight', make)
        validate = (ROOT / '.github/workflows/validate.yml').read_text()
        self.assertIn('make fmt lint base-check', validate)
        release = (ROOT / 'scripts/release.sh').read_text()
        self.assertIn('exec "$root/dev" release rc', release)
        controller = (ROOT / 'scripts/dev-release.py').read_text()
        self.assertIn("'scripts/release-contract.py', '--prepare'", controller)
        self.assertIn('harness-digest', controller)


class HarnessRecords(unittest.TestCase):
    def test_reviewed_feature_tokens_are_present_in_current_source(self):
        for path, tokens in reviewed_policy()['required_features'].items():
            with self.subTest(path=path):
                source = (ROOT / path).read_text()
                self.assertEqual([token for token in tokens if token not in source], [])

    def test_preflight_evidence_driver_compares_all_required_features(self):
        driver = ROOT / 'docs/performance-evidence/release-preflight-batch.py'
        # The driver owns a separate process. Check its mask after each real fixture,
        # before the next sample can inherit a leaked mask.
        child = """
import os
import runpy
import sys
from unittest.mock import patch

sys.argv = sys.argv[1:]
main = runpy.run_path(sys.argv[0])['main']
run_case = main.__globals__['run_case']
inherited = os.umask(0o777)
os.umask(inherited)

def check_restored(*args, **kwargs):
    try:
        return run_case(*args, **kwargs)
    finally:
        actual = os.umask(inherited)
        if actual != inherited:
            raise AssertionError(f'Evidence driver leaked umask {actual:04o}, expected {inherited:04o}')

with patch.dict(main.__globals__, run_case=check_restored):
    main()
"""
        result = subprocess.run([sys.executable, '-I', '-c', child, str(driver), str(ROOT), str(ROOT)],
                                capture_output=True, text=True, timeout=180)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        _, *rows = map(json.loads, result.stdout.splitlines())
        runs, medians = rows[:6], rows[6:]
        self.assertEqual([(row['pair'], row['side']) for row in runs],
                         [(1, 'parent'), (1, 'candidate'), (2, 'candidate'),
                          (2, 'parent'), (3, 'parent'), (3, 'candidate')])
        self.assertEqual([row['side'] for row in medians], ['parent', 'candidate'])
        phase = f"isolated_{len(reviewed_policy()['required_features'])}"
        for row in runs:
            self.assertEqual(row[phase]['exit'], 0)
        for row in runs[:2]:
            self.assertEqual([(case['case'], case['exit']) for case in row['refusals']],
                             [('malformed', 1), ('missing', 1)])
        for row in medians:
            self.assertEqual(set(row['median_seconds']), {'plan', phase})

    def run_step(self, argv, cwd, env, status, timeout):
        result = subprocess.run(argv, cwd=cwd, capture_output=True, text=True, timeout=timeout,
                                env=env)
        evidence = [line for line in (result.stdout + result.stderr).splitlines()
                    if line.startswith(('sha256:', 'invalid harness:', 'stale:'))]
        print(f'$ {shlex.join(argv)} -> {result.returncode}\n'
              + '\n'.join(evidence), flush=True)
        self.assertEqual(result.returncode, status, result.stdout + result.stderr)
        return result

    def check_feature(self, run, harness, **kwargs):
        commands = self.gate_harnesses(kwargs['cwd'], 'check')
        self.assertEqual(set(commands), {'performance-kernel-harness', 'release-harness'})
        for command in commands.values():
            run(command, **kwargs)

    def after_merge(self, checkout, run, harness):
        pass

    def check_shallow_perf_preflight(self, checkout, run, git, source, prepared, version, digest):
        workflow = (checkout / '.github/workflows/validate.yml').read_text()
        checkout_step = workflow_text.steps(workflow_text.jobs(workflow)['classes'])[0]
        self.assertIn('actions/checkout@', checkout_step[0])
        self.assertIn('          persist-credentials: false', checkout_step)
        depth = next((line.split()[1] for line in checkout_step
                      if line.strip().startswith('fetch-depth:')), '1')
        # Use the real class CLI, catalog, and harness subprocess. Supply a small inventory
        # and end at the preflight so the fixture needs neither a second AF build nor benchmarks.
        driver = checkout.parent / 'class-preflight.py'
        driver.write_text('''
import os
import runpy
import subprocess
import sys
from pathlib import Path
from unittest.mock import patch

for destination in ('AF_CHECK_REPORT', 'AF_CI_METRICS', 'GITHUB_STEP_SUMMARY'):
    os.environ.pop(destination, None)

runner = runpy.run_path('scripts/test-classes.py')
main = runner['main']
call = runner['call']

def preflight(command, label, stage='tests'):
    if label == 'class-build':
        output = Path(command[command.index('--output') + 1])
        runner['write'](output / 'nextest-list.json', {'rust-suites': {
            'af-runtime::perf_probe': {'testcases': {'calibration_build_case': {'ignored': False}}},
        }})
    elif label == 'performance-kernel-harness':
        try:
            call(command, label, stage)
        except subprocess.CalledProcessError as error:
            sys.exit(error.returncode)
        sys.exit(0)
    elif command[1] != 'scripts/test-class-python.py' and label != 'performance-schemas':
        raise AssertionError(f'Missing class harness preflight before {label}')

sys.argv[0] = 'scripts/test-classes.py'
with patch.dict(main.__globals__, call=preflight, quarantine=lambda *args: {}):
    main()
raise AssertionError('Class completed without its harness preflight')
''')
        annotation = checkout.parent / 'tag-annotation.txt'
        annotation.write_text('prepared release fixture\n')
        git('tag', '-a', f'v{version}', '-F', str(annotation), prepared)
        git('branch', 'fixture-prepared', prepared)
        git('switch', '-qc', 'fixture-integrated', source)
        git('merge', '-q', '--no-ff', '--no-edit', prepared)
        integrated = git('rev-parse', 'HEAD')
        git('switch', '--detach', '-q', prepared)

        def check(ref, expected_head, *, depth, context, status=0, pr_base='', exact=False):
            with self.subTest(ref=ref, depth=depth, context=context):
                with tempfile.TemporaryDirectory(dir=checkout.parent) as temporary:
                    shallow = Path(temporary) / 'shallow'
                    run(['git', 'clone', '--quiet', '--depth', depth, '--branch', ref,
                         checkout.as_uri(), str(shallow)], cwd=checkout)
                    self.assertEqual(run(['git', 'rev-parse', 'HEAD'], cwd=shallow).stdout.strip(),
                                     expected_head)
                    self.assertEqual(run(['git', 'rev-parse', '--is-shallow-repository'],
                                         cwd=shallow).stdout.strip(), 'true')
                    plan = shallow / 'target/plan.json'
                    selection = (['plan', '--context', 'release_pr', '--label', 'release:full']
                                 if pr_base else ['release-plan', '--annotation', str(annotation)])
                    run(['python3', '-I', 'scripts/test-classes.py', *selection, '--sha', expected_head,
                         '--version', version, '--output', str(plan)], cwd=shallow)
                    self.assertIn('perf', json.loads(plan.read_text())['selected'])
                    result = run([sys.executable, '-I', str(driver), 'run', '--plan', str(plan),
                                  '--class', 'perf', '--output', 'target/class-evidence'],
                                 cwd=shallow, status=status)
                    if status:
                        self.assertIn('release harness Git check failed', result.stderr)
                        self.assertIn(source, result.stderr)
                    else:
                        self.assertIn(digest, result.stdout.splitlines())
                        # The analogous base job adds a trusted PR base or exact release mode.
                        base_preflight = self.gate_harnesses(shallow, 'base-check')['release-harness']
                        self.assertEqual(run(base_preflight, cwd=shallow, pr_base=pr_base,
                                             exact=exact).stdout.strip(), digest)

        check(f'v{version}', prepared, depth='1', context='release', status=2)
        check(f'v{version}', prepared, depth=depth, context='release', exact=True)
        check('fixture-prepared', prepared, depth=depth, context='release', exact=True)
        check('fixture-integrated', integrated, depth=depth, context='release_pr', pr_base=source)
        check('fixture-integrated', integrated, depth=depth, context='release', exact=True)

    def gate_harnesses(self, cwd, goal):
        # Exercise the harness invocations selected by Make without running the whole gate.
        dry_run = subprocess.check_output(['make', '-n', goal], cwd=cwd, text=True)
        commands = {}
        for line in dry_run.splitlines():
            if ' scripts/performance/cli.py harness-digest ' not in line:
                continue
            argv = shlex.split(line)
            position = argv.index('harness-digest')
            label = argv[position - 3]
            self.assertNotIn(label, commands)
            commands[label] = argv[position - 2:]
        return commands

    def check_sealed_tampering(self, sealed, run, harness, integration, **authority):
        from perflab import kernel_guard as guard

        pin = sealed / guard.RELEASE_BINDING
        pair = {path: (sealed / path).read_bytes() for path in guard.STAGED_FILES}
        tampered = {guard.STAGED_POLICY: pair[guard.STAGED_POLICY] + b'# replaced\n',
                    guard.STAGED_INVENTORY: pair[guard.STAGED_INVENTORY] + b'\n'}
        contract = (sealed / guard.RELEASE_CONTRACT).read_bytes()
        pristine = pin.read_bytes()
        for action in ('--check', '--preflight'):
            def check(*, status=0):
                return run([*harness, action], cwd=sealed, status=status, **authority)

            check()
            for field, value in (('schema', 'af.perf-kernel-release-binding/1'), ('extra', True)):
                document = json.loads(pristine)
                document[field] = value
                pin.write_bytes(PREFLIGHT.devrec_records.json_bytes(document))
                check(status=2)
            for path, data in tampered.items():
                (sealed / path).write_bytes(data)
            pin.write_bytes(guard._binding_bytes(contract, tampered, integration))
            error = ('differ from the trusted prepared release commit' if integration is None
                     else 'is not what the protected harness')
            self.assertIn(error, check(status=2 if integration is None else 1).stderr)
            pin.write_bytes(pristine)
            for path, data in {**pair, guard.RELEASE_BINDING: pristine}.items():
                artifact = sealed / path
                artifact.unlink()
                self.assertIn(path, check(status=2).stderr)
                artifact.write_bytes(data)

    def test_independent_harness_records_and_release_preflight(self):
        from tests.test_kernel_guard import measured_copy
        from perflab import kernel_guard as guard

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            checkout = Path(measured_copy(root / 'source'))
            for path in checkout.rglob('*'):
                if path.is_file() and (ROOT / path.relative_to(checkout)).stat().st_mode & stat.S_IXUSR:
                    path.chmod(path.stat().st_mode | stat.S_IXUSR)

            def run(argv, *, status=0, pr_base='', exact=False, cwd=checkout, timeout=180,
                    git_dir='', release_commit=''):
                env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
                env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1',
                           AF_HARNESS_PR_BASE=pr_base, AF_HARNESS_EXACT_RELEASE=str(exact).lower(),
                           AF_HARNESS_RELEASE_GIT_DIR=git_dir,
                           AF_HARNESS_RELEASE_COMMIT=release_commit,
                           AF_DEVREC_TARGET_DIR=str(PREFLIGHT.devrec_records.target_base()))
                return self.run_step(argv, cwd, env, status, timeout)

            def git(*args):
                return run(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
                            '-c', 'core.hooksPath=/dev/null', *args]).stdout.strip()

            git('init', '-q', '-b', 'main')
            pin = checkout / guard.RELEASE_BINDING
            integration = json.loads(pin.read_bytes())['integration']
            pin.unlink()
            git('add', '-A')
            git('commit', '-qm', 'protected inputs')
            integration_base = git('rev-parse', 'HEAD')
            harness = ['python3', '-I', 'scripts/performance/cli.py', 'harness-digest']
            original = run([*harness, '--write']).stdout.strip()
            contract = (checkout / guard.RELEASE_CONTRACT).read_bytes()
            staged = {path: (checkout / path).read_bytes() for path in guard.STAGED_FILES}
            if integration is not None:
                integration['protected_digest'] = original
            pin.write_bytes(guard._binding_bytes(contract, staged, integration))
            git('add', '--', *guard.RELEASE_FILES)
            git('commit', '-qm', 'reviewed integration projection')
            base = git('rev-parse', 'HEAD')
            self.assertEqual(run([*harness, '--check']).stdout.strip(), original)
            preflight = self.gate_harnesses(checkout, 'base-check')['release-harness']
            self.assertEqual(preflight[-1], '--preflight')
            tracked = {path: (checkout / path).read_bytes() for path in guard.RELEASE_FILES}
            binding = json.loads(tracked[guard.RELEASE_BINDING])
            schema = json.loads((checkout / guard.STAGED_DIR / 'release-binding.schema.json').read_bytes())
            self.assertEqual(set(binding), set(schema['required']))
            self.assertEqual(binding['schema'], schema['properties']['schema']['const'])
            self.assertEqual(set(binding['artifacts']), set(schema['properties']['artifacts']['required']))

            git('switch', '--detach', '-q', integration_base)
            git('merge', '-q', '--no-ff', '--no-edit', base)
            self.assertIn('requires the exact DevRec migration base and contract',
                          run(preflight, pr_base=integration_base, status=2).stderr)

            store = checkout / '.config/devrec'
            records = PREFLIGHT.devrec_records
            suffix = base[:12]

            def add_record(name, family, key, body):
                pending = store / 'pending.json'
                pending.write_bytes(records.json_bytes({
                    'schema_version': 1, 'id': name, 'title': name, 'kind': 'docs',
                    'metadata': {'family': family, 'key': key}, 'body': json.dumps(body),
                }))
                records.run(store, 'new', pending.name)
                pending.unlink()
                path = (records.RECORDS / (name + '.json')).as_posix()
                git('add', '--', path)
                return path

            def measure(branch):
                return {'instance': 'canonical_serialize_small__package_small_envelope',
                        'metric': 'wall_ms', 'provenance': f'independent {branch} review'}

            for branch, family, key, body in (
                ('left', 'performance-measure', f'perf_independent_left_{suffix}',
                 measure('left')),
                ('right', 'performance-measure', f'perf_independent_right_{suffix}',
                 measure('right')),
                ('unrelated', 'tests-exact', f'af::it fixture::independent_assignment_{suffix}', 'uix'),
            ):
                git('switch', '-q', '-c', branch, base)
                path = add_record(f'independent-{branch}-{suffix}', family, key, body)
                git('commit', '-qm', branch)
                self.assertEqual(git('diff', '--name-only', base, branch), path)
                self.assertEqual(git('status', '--porcelain'), '')
                print(f'{branch} changes only {path} {guard._sha((checkout / path).read_bytes())}',
                      flush=True)
                self.check_feature(run, harness, cwd=checkout)
                git('switch', '--detach', '-q', base)
                git('merge', '-q', '--no-ff', '--no-edit', branch)
                run(preflight, pr_base=base)

            projections = []
            for index, branches in enumerate((('left', 'right', 'unrelated'),
                                               ('unrelated', 'right', 'left'))):
                git('switch', '--detach', '-q', base)
                for branch in branches:
                    previous = git('rev-parse', 'HEAD')
                    git('merge', '-q', '--no-ff', '--no-edit', branch)
                    run(preflight, pr_base=previous)
                self.check_feature(run, harness, cwd=checkout, pr_base=previous)
                self.assertEqual(git('status', '--porcelain'), '')
                self.assertEqual({path: (checkout / path).read_bytes() for path in tracked}, tracked)
                self.assertIn('is not what the protected harness',
                              run([*harness, '--check'], status=1).stderr)
                output = str(root / f'projection-{index}')
                digest = run([*harness, '--write', '--output', output]).stdout.strip()
                projected = {path: (Path(output) / path).read_bytes() for path in guard.STAGED_FILES}
                for branch in ('left', 'right'):
                    self.assertIn(f'[measures.perf_independent_{branch}_{suffix}]'.encode(),
                                  projected[guard.STAGED_POLICY])
                print(f'Order {branches} at {git("rev-parse", "HEAD")} renders {digest} '
                      f'from tree {git("rev-parse", "HEAD^{tree}")}', flush=True)
                for path, body in projected.items():
                    print(f'{path} {guard._sha(body)}', flush=True)
                projections.append((digest, projected, git('rev-parse', 'HEAD^{tree}')))
            self.assertEqual(*projections)
            self.assertNotEqual(projections[0][0], original)

            self.after_merge(checkout, run, harness)

            for path, data in tracked.items():
                artifact = checkout / path
                artifact.unlink()
                self.assertIn(path, run(preflight, status=2).stderr)
                artifact.write_bytes(data + b'\n')
                self.assertIn('differ from the reviewed release binding', run(preflight, status=2).stderr)
                artifact.write_bytes(data)
            policy = checkout / guard.STAGED_POLICY
            pin = checkout / guard.RELEASE_BINDING
            policy.write_bytes(tracked[guard.STAGED_POLICY] + b'# replaced\n')
            contract = (checkout / guard.RELEASE_CONTRACT).read_bytes()
            pin.write_bytes(guard._binding_bytes(contract, {
                path: (checkout / path).read_bytes() for path in guard.STAGED_FILES}, integration))
            self.assertIn('differ from the reviewed checkout', run(preflight, status=2).stderr)
            self.assertIn('must carry the reviewed release harness unchanged',
                          run(preflight, status=2, pr_base=git('rev-parse', 'HEAD^1')).stderr)
            policy.write_bytes(tracked[guard.STAGED_POLICY])
            pin.write_bytes(tracked[guard.RELEASE_BINDING])
            manifest = checkout / 'Cargo.toml'
            approved_manifest = manifest.read_bytes()
            manifest.write_bytes(re.sub(rb'^version = "[^"]+"', b'version = "1.0.0"',
                                        approved_manifest, count=1, flags=re.M))
            self.assertIn('wrong workspace version', run(preflight, status=2).stderr)
            manifest.write_bytes(approved_manifest)
            installed = checkout / '.af/code-policy.toml'
            approved = installed.read_bytes()
            installed.write_bytes(f'[measures.perf_independent_left_{suffix}.command]\nprogram = "changed"\n'.encode())
            self.assertIn(f'measure perf_independent_left_{suffix} differs', run(preflight, status=1).stderr)
            self.assertIn(f'measure perf_independent_left_{suffix} differs',
                          run([*harness, '--check'], status=1).stderr)
            installed.write_bytes(approved)

            def export(name):
                sealed = root / name
                for path in git('ls-files', '-z').rstrip('\0').split('\0'):
                    destination = sealed / path
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy(checkout / path, destination)
                self.assertFalse((sealed / '.git').exists())
                return sealed

            def check_sealed_development(name, expected, reviewed, *, release_authority=None):
                sealed = export(name)
                command = self.gate_harnesses(sealed, 'task-gate-check')['release-harness']
                self.assertEqual(command[-1], '--development-preflight')
                self.assertNotEqual(expected, json.loads(reviewed[guard.STAGED_INVENTORY])['harness_digest'])
                is_adoption = json.loads(reviewed[guard.RELEASE_BINDING])['integration'] is not None

                def check(*argv, **kwargs):
                    paths = [*sealed.rglob('*'), sealed]
                    modes = {path: stat.S_IMODE(path.stat().st_mode) for path in paths}
                    try:
                        for path, mode in modes.items():
                            path.chmod(mode & ~0o222)
                        return run(list(argv) or command, cwd=sealed, **kwargs)
                    finally:
                        for path, mode in modes.items():
                            path.chmod(mode)

                self.assertEqual(check().stdout.strip(), expected)
                self.assertEqual({path: (sealed / path).read_bytes() for path in reviewed}, reviewed)
                self.assertIn('development preflight cannot perform exact release validation',
                              check(exact=True, status=2).stderr)
                if is_adoption:
                    self.assertIn('is not what the protected harness',
                                  check(*preflight, status=1).stderr)
                else:
                    for exact in (False, True):
                        self.assertIn('sealed release requires AF_HARNESS_RELEASE_GIT_DIR',
                                      check(*preflight, exact=exact, status=2).stderr)
                if release_authority is not None:
                    self.assertIn('is not what the protected harness',
                                  check(*preflight, exact=True, status=1, **release_authority).stderr)
                    self.assertIn('development preflight cannot perform exact release validation',
                                  check(status=2, **release_authority).stderr)
                for path, data in reviewed.items():
                    artifact = sealed / path
                    artifact.unlink()
                    self.assertIn(path, check(status=2).stderr)
                    artifact.write_bytes(data + b'\n')
                    error = ('requires the exact DevRec migration base and contract'
                             if path == guard.RELEASE_CONTRACT and is_adoption
                             else 'differ from the reviewed release binding')
                    self.assertIn(error, check(status=2).stderr)
                    artifact.write_bytes(data)

            check_sealed_development('sealed-source-feature', projections[0][0],
                                     {guard.RELEASE_CONTRACT: contract, **tracked})

            if integration is not None:
                sealed = export('sealed-adoption')
                self.assertIn('is not what the protected harness',
                              run(preflight, cwd=sealed, status=1).stderr)
                found = run([*harness, '--write'], cwd=sealed).stdout.strip()
                self.assertEqual(found, projections[0][0])
                pair = {path: (sealed / path).read_bytes() for path in guard.STAGED_FILES}
                sealed_integration = {**integration, 'protected_digest': found}
                (sealed / guard.RELEASE_BINDING).write_bytes(
                    guard._binding_bytes(contract, pair, sealed_integration))
                self.check_sealed_tampering(sealed, run, harness, sealed_integration)

            source = git('rev-parse', 'HEAD')
            major, minor, patch_number = json.loads(contract)['version'].split('-')[0].split('.')
            version = f'{major}.{minor}.{int(patch_number) + 1}-rc.1'
            manifest = checkout / 'Cargo.toml'
            manifest.write_text(re.sub(r'^version = "[^"]+"', f'version = "{version}"',
                                       manifest.read_text(), count=1, flags=re.M))
            run(['python3', '-I', 'scripts/release-contract.py', '--prepare', source])
            digest = run([*harness, '--prepare-release', source]).stdout.strip()
            git('add', '--', 'Cargo.toml', guard.RELEASE_CONTRACT, *guard.RELEASE_FILES)
            git('commit', '-qm', 'prepare a successor release for sealed verification')
            prepared = git('rev-parse', 'HEAD')
            self.check_shallow_perf_preflight(checkout, run, git, source, prepared, version, digest)
            for command in self.gate_harnesses(checkout, 'check').values():
                run(command, exact=True)
            authority = {'git_dir': str(checkout / '.git'), 'release_commit': prepared}
            sealed = export('sealed-release')
            for action in ('--check', '--preflight'):
                self.assertIn('sealed release requires AF_HARNESS_RELEASE_GIT_DIR',
                              run([*harness, action], cwd=sealed, status=2).stderr)
                self.assertIn('differ from the trusted prepared release commit',
                              run([*harness, action], cwd=sealed, status=2,
                                  git_dir=authority['git_dir'], release_commit=source).stderr)
            self.check_sealed_tampering(sealed, run, harness, integration=None, **authority)

            reviewed = {path: (checkout / path).read_bytes()
                        for path in (guard.RELEASE_CONTRACT, *guard.RELEASE_FILES)}
            feature_branches = []
            for side in ('left', 'right'):
                branch = f'post-release-{side}-{suffix}'
                git('switch', '-q', '-c', branch, prepared)
                add_record(branch, 'performance-measure', f'perf_post_release_{side}_{suffix}',
                           measure(side))
                git('commit', '-qm', branch)
                for command in self.gate_harnesses(checkout, 'check').values():
                    run(command)
                feature_branches.append(branch)
            git('switch', '-q', '--detach', prepared)
            for branch in feature_branches:
                previous = git('rev-parse', 'HEAD')
                git('merge', '-q', '--no-ff', '--no-edit', branch)
                run(preflight, pr_base=previous)
            digest = run([*harness, '--write', '--output', str(root / 'post-release')]).stdout.strip()
            check_sealed_development('sealed-release-feature', digest, reviewed,
                                     release_authority=authority)


def _folded_job_if(job_lines):
    """Extract a job-level `if:` value (both inline and `if: >-` folded block scalars)."""
    for idx, line in enumerate(job_lines):
        match = re.match(r'^    if:\s*(.*?)\s*$', line)
        if not match:
            continue
        value = match.group(1)
        if value in ('>-', '>', '|-', '|'):
            parts = []
            for item in job_lines[idx + 1:]:
                if item.strip() and not item.startswith('      '):
                    break
                if item.strip():
                    parts.append(item.strip())
            return ' '.join(parts)
        return value
    return None


def _job_needs(job_lines):
    raw = workflow_text.key(job_lines, 'needs')
    if not raw:
        return []
    if raw.startswith('[') and raw.endswith(']'):
        return [item.strip() for item in raw[1:-1].split(',') if item.strip()]
    return [raw.strip()]


def _eval_actions_if(expr, *, needs_results, needs_outputs, cancelled=False):
    """Evaluate a GitHub Actions job `if:` expression with exact implicit success() semantics."""
    # GitHub Actions inserts an implicit `success()` whenever a job `if:` calls none of the
    # four job status check functions (`success()`, `failure()`, `cancelled()`, `always()`).
    if expr is None:
        return (not cancelled) and all(r == 'success' for r in needs_results.values())

    text = expr.strip()
    if text.startswith('${{') and text.endswith('}}'):
        text = text[3:-2].strip()

    has_status_fn = any(fn in text for fn in ('always()', 'success()', 'failure()', 'cancelled()'))
    if not has_status_fn:
        if cancelled or any(r != 'success' for r in needs_results.values()):
            return False

    def lookup(match):
        job_id, kind, key = match.group(1), match.group(2), match.group(3)
        if kind == 'result':
            return repr(needs_results[job_id])
        return repr(needs_outputs.get(job_id, {}).get(key, ''))

    py_expr = re.sub(
        r"needs\.([A-Za-z0-9_-]+)\.(result|outputs)(?:\.([A-Za-z0-9_-]+))?",
        lookup,
        text,
    )
    py_expr = py_expr.replace('cancelled()', repr(bool(cancelled)))
    py_expr = py_expr.replace('always()', 'True')
    py_expr = py_expr.replace('success()', repr((not cancelled) and all(r == 'success' for r in needs_results.values())))
    py_expr = py_expr.replace('failure()', repr(any(r == 'failure' for r in needs_results.values())))
    py_expr = py_expr.replace('&&', ' and ').replace('||', ' or ')
    py_expr = re.sub(r'!(?!=)', ' not ', py_expr)
    return bool(eval(py_expr, {'__builtins__': {}}, {}))


class SeparatedPublishAndAflContract(unittest.TestCase):
    def _minisign_keygen(self, scratch):
        pub = scratch / 'release.pub'
        sec = scratch / 'release.key'
        ver = subprocess.run(['minisign', '-v'], capture_output=True, text=True, timeout=10)
        match = re.search(r'minisign\s+(\d+)\.', ver.stdout + ver.stderr)
        extra = ['-E'] if match and int(match.group(1)) >= 2 else []
        subprocess.run(['minisign', '-G', '-W', *extra, '-p', str(pub), '-s', str(sec)],
                       check=True, capture_output=True, text=True)
        return pub, sec

    def _build_signed_bundle(self, bundle_dir, tag, source, targets, *, run_id='101',
                             repo='fixture/repo', pub_sec=None):
        bundle_dir.mkdir(parents=True, exist_ok=True)
        dist = bundle_dir / 'dist'
        dist.mkdir(exist_ok=True)
        if pub_sec is None:
            pub, sec = self._minisign_keygen(bundle_dir.parent)
        else:
            pub, sec = pub_sec

        exe_digests = {}
        archive_digests = {}
        with tempfile.TemporaryDirectory() as stage:
            stage_root = Path(stage)
            for target in targets:
                payload_dir = stage_root / target
                (payload_dir / 'completions').mkdir(parents=True)
                (payload_dir / 'man').mkdir(parents=True)
                af_bin = payload_dir / 'af'
                af_bin.write_text(
                    '#!' + sys.executable + '\n'
                    'import json, sys\n'
                    f'TARGET = {target!r}\n'
                    f'VERSION = {tag[1:]!r}\n'
                    'args = sys.argv[1:]\n'
                    'if args == ["--version"]:\n'
                    '    print("af " + VERSION)\n'
                    'elif args == ["--version", "--json"]:\n'
                    '    print(json.dumps({"release_key": "embedded", "target": TARGET}))\n'
                    'else:\n'
                    '    print("ok " + TARGET)\n',
                    encoding='utf-8',
                )
                af_bin.chmod(0o755)
                exe_digests[target] = hashlib.sha256(af_bin.read_bytes()).hexdigest()
                for shell in ('bash', 'zsh', 'fish', 'elvish', 'powershell'):
                    (payload_dir / 'completions' / f'af.{shell}').write_text(f'# {shell} {target}\n')
                (payload_dir / 'man' / 'af.1').write_text(f'.TH AF 1 "{target}"\n')
                archive_path = dist / f'af-{tag}-{target}.tar.gz'
                with tarfile.open(archive_path, 'w:gz') as tar:
                    tar.add(payload_dir / 'af', arcname='af')
                    tar.add(payload_dir / 'completions', arcname='completions')
                    tar.add(payload_dir / 'man', arcname='man')
                archive_digests[target] = hashlib.sha256(archive_path.read_bytes()).hexdigest()

        provenance = {
            'schema': 'af.release-provenance/1',
            'version': tag[1:],
            'source': source,
            'repository': repo,
            'run_id': str(run_id),
        }
        (dist / 'release-provenance.json').write_text(
            json.dumps(provenance, sort_keys=True) + '\n', encoding='utf-8')
        lines = []
        for path in sorted(dist.iterdir(), key=lambda p: p.name):
            lines.append(f'{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}')
        (bundle_dir / 'SHA256SUMS').write_text('\n'.join(lines) + '\n', encoding='utf-8')
        subprocess.run(['minisign', '-S', '-q', '-m', str(bundle_dir / 'SHA256SUMS'),
                        '-x', str(bundle_dir / 'SHA256SUMS.minisig'),
                        '-s', str(sec), '-t', f'af {tag}'], check=True)
        (bundle_dir / 'install.sh').write_text('#!/bin/sh\necho fixture-install\n', encoding='utf-8')
        return pub, sec, archive_digests, exe_digests

    def test_release_workflow_privilege_separation_and_upload_once_contract(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text(encoding='utf-8')
        jobs = workflow_text.jobs(workflow)
        self.assertEqual(
            set(jobs),
            {'resolve', 'check', 'build', 'sign-bundle', 'qualify-exact-payload',
             'qualify-aggregate', 'publish', 'qualify', 'pin'},
        )
        # Consistent af-$tag-$target.tar.gz naming (never double-v af-v$tag), and build
        # upload artifact names match sign-bundle's tightened download pattern.
        self.assertNotIn('af-v$tag', workflow)
        self.assertNotIn('af-v${{', workflow)
        self.assertIn('tar -czf "af-$tag-$target.tar.gz" -C dist af completions man', workflow)
        build_text = '\n'.join(jobs['build'])
        self.assertIn('name: af-${{ needs.resolve.outputs.tag }}-${{ matrix.target }}', build_text)
        self.assertEqual(
            '\n'.join(jobs['sign-bundle']).count('pattern: af-${{ needs.resolve.outputs.tag }}-*'),
            1,
        )
        self.assertIn(
            'scripts/release-attestation.py download-verified-artifacts',
            '\n'.join(jobs['sign-bundle']),
        )

        # Explicit !cancelled() guard on every dependent job in the DAG.
        for job_id in ('check', 'build', 'sign-bundle', 'qualify-exact-payload',
                       'qualify-aggregate', 'publish', 'qualify', 'pin'):
            cond = _folded_job_if(jobs[job_id])
            self.assertIsNotNone(cond, f'{job_id} must declare an explicit if: guard')
            self.assertIn('!cancelled()', cond, f'{job_id} must guard with !cancelled()')

        def code_lines(lines):
            return '\n'.join(line for line in lines if not line.lstrip().startswith('#'))

        # sign-bundle: signing key only, read-only permissions, upload-once, single minisign check.
        sign_text = code_lines(jobs['sign-bundle'])
        self.assertIn('secrets.MINISIGN_SECRET_KEY', sign_text)
        self.assertIn('contents: read', sign_text)
        self.assertNotIn('contents: write', sign_text)
        self.assertNotIn('RELEASE_PIN_TOKEN', sign_text)
        self.assertEqual(sign_text.count('apt-get install -y --no-install-recommends minisign'), 1)
        self.assertIn('minisign -v', sign_text)
        self.assertIn('trap \'rm -f "$key"\' EXIT', sign_text)
        self.assertIn('--expected-run-id "$GITHUB_RUN_ID"', sign_text)
        self.assertIn('reuse_attested=true requires a numeric attested_artifact_run_id', sign_text)
        upload_steps = [s for s in workflow_text.steps(jobs['sign-bundle'])
                        if 'actions/upload-artifact@' in '\n'.join(s)]
        self.assertEqual(len(upload_steps), 1)
        self.assertIn("if: steps.bundle.outputs.reused != 'true'", '\n'.join(upload_steps[0]))

        # qualify-exact-payload, qualify-aggregate & qualify: unprivileged (zero write perms, zero secrets).
        for job_id in ('qualify-exact-payload', 'qualify-aggregate', 'qualify'):
            body = code_lines(jobs[job_id])
            self.assertIn('contents: read', body)
            self.assertNotIn('contents: write', body)
            self.assertNotIn('secrets.', body)
        qualify_text = code_lines(jobs['qualify-exact-payload'])
        self.assertIn('matrix: ${{ fromJSON(needs.resolve.outputs.qualify_matrix) }}', qualify_text)
        self.assertIn(
            'name: qualify-receipt-${{ matrix.target }}-${{ matrix.suite }}-${{ matrix.shard_id }}-${{ github.run_id }}-${{ github.run_attempt }}',
            qualify_text,
        )
        self.assertIn('scripts/release-bundle.py --download-by-id', qualify_text)
        self.assertIn('scripts/release-qualify.py qualify-cell', qualify_text)

        agg_text = code_lines(jobs['qualify-aggregate'])
        # Cross-attempt pattern so partial reruns retain untouched passing attempt-1 cells.
        self.assertIn('pattern: qualify-receipt-*-${{ github.run_id }}-*', agg_text)
        self.assertIn('aggregate_artifact_name: ${{ steps.aggregate.outputs.aggregate_artifact_name }}', agg_text)
        self.assertIn('scripts/release-qualify.py aggregate', agg_text)

        # publish: contents: write, ZERO signing key, stable display identity, enforces Stable aggregate.
        pub_text = code_lines(jobs['publish'])
        self.assertEqual(workflow_text.key(jobs['publish'], 'name'), 'sign and publish')
        self.assertIn('contents: write', pub_text)
        self.assertNotIn('MINISIGN_SECRET_KEY', pub_text)
        self.assertNotIn('RELEASE_PIN_TOKEN', pub_text)
        self.assertIn('scripts/release-bundle.py --download-by-id', pub_text)
        self.assertIn('name: ${{ needs.qualify-aggregate.outputs.aggregate_artifact_name }}', pub_text)
        self.assertIn('--qualify-aggregate', pub_text)
        self.assertIn('--expected-aggregate-digest', pub_text)
        self.assertIn('--expected-bundle-run-id', pub_text)
        self.assertIn('--expected-bundle-artifact-id', pub_text)
        self.assertIn('--expected-bundle-digest', pub_text)
        self.assertIn('--expected-run-id', pub_text)

    def test_release_workflow_actions_skip_propagation_matrix(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text(encoding='utf-8')
        jobs = workflow_text.jobs(workflow)
        order = ['check', 'build', 'sign-bundle', 'qualify-exact-payload',
                 'qualify-aggregate', 'publish', 'qualify', 'pin']

        def simulate(resolve_outputs, *, resolve_result='success', outcomes=None, cancelled=False):
            outcomes = outcomes or {}
            results = {'resolve': resolve_result}
            outputs = {'resolve': resolve_outputs}
            for job_id in order:
                deps = {dep: results[dep] for dep in _job_needs(jobs[job_id])}
                cond = _folded_job_if(jobs[job_id])
                should_run = _eval_actions_if(cond, needs_results=deps,
                                              needs_outputs=outputs, cancelled=cancelled)
                results[job_id] = outcomes.get(job_id, 'success') if should_run else 'skipped'
            return results

        # (a) RC attestation reuse: check & build skipped, sign-bundle runs, exact-payload skipped, publish + qualify + pin run.
        rc_reuse = simulate({'tag': 'v0.16.0-rc.11', 'prerelease': 'true',
                             'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'})
        self.assertEqual(rc_reuse, {
            'resolve': 'success', 'check': 'skipped', 'build': 'skipped',
            'sign-bundle': 'success', 'qualify-exact-payload': 'skipped',
            'qualify-aggregate': 'skipped', 'publish': 'success',
            'qualify': 'success', 'pin': 'success',
        })

        # (b) Stable attestation reuse: check & build skipped, sign-bundle + qualify-* + publish + qualify + pin MUST run.
        stable_reuse = simulate({'tag': 'v0.16.0', 'prerelease': 'false',
                                 'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'})
        self.assertEqual(stable_reuse, {
            'resolve': 'success', 'check': 'skipped', 'build': 'skipped',
            'sign-bundle': 'success', 'qualify-exact-payload': 'success',
            'qualify-aggregate': 'success', 'publish': 'success',
            'qualify': 'success', 'pin': 'success',
        })

        # (b2) Stable reuse blocked if qualify-exact-payload, qualify-aggregate, or manifest qualify fails.
        stable_qual_fail = simulate(
            {'tag': 'v0.16.0', 'prerelease': 'false', 'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'},
            outcomes={'qualify-exact-payload': 'failure'},
        )
        self.assertEqual(stable_qual_fail['qualify-aggregate'], 'skipped')
        self.assertEqual(stable_qual_fail['publish'], 'skipped')
        self.assertEqual(stable_qual_fail['qualify'], 'skipped')
        self.assertEqual(stable_qual_fail['pin'], 'skipped')

        stable_agg_fail = simulate(
            {'tag': 'v0.16.0', 'prerelease': 'false', 'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'},
            outcomes={'qualify-aggregate': 'failure'},
        )
        self.assertEqual(stable_agg_fail['publish'], 'skipped')
        self.assertEqual(stable_agg_fail['qualify'], 'skipped')
        self.assertEqual(stable_agg_fail['pin'], 'skipped')

        manifest_qual_fail = simulate(
            {'tag': 'v0.16.0', 'prerelease': 'false', 'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'},
            outcomes={'qualify': 'failure'},
        )
        self.assertEqual(manifest_qual_fail['publish'], 'success')
        self.assertEqual(manifest_qual_fail['pin'], 'skipped')

        # (c) Fallback full validation (RC & Stable).
        rc_full = simulate({'tag': 'v0.16.0-rc.11', 'prerelease': 'true',
                            'reuse_attested': 'false', 'duplicate_intent_trigger': 'false'})
        self.assertEqual(rc_full['check'], 'success')
        self.assertEqual(rc_full['build'], 'success')
        self.assertEqual(rc_full['sign-bundle'], 'success')
        self.assertEqual(rc_full['qualify-exact-payload'], 'skipped')
        self.assertEqual(rc_full['publish'], 'success')

        stable_full = simulate({'tag': 'v0.16.0', 'prerelease': 'false',
                                'reuse_attested': 'false', 'duplicate_intent_trigger': 'false'})
        self.assertTrue(all(v == 'success' for v in stable_full.values()), stable_full)

        # (d) Cancellation, failed prerequisites, duplicate intent, ordinary main push.
        cancelled_run = simulate(
            {'tag': 'v0.16.0', 'prerelease': 'false', 'reuse_attested': 'true', 'duplicate_intent_trigger': 'false'},
            cancelled=True,
        )
        self.assertTrue(all(cancelled_run[j] == 'skipped' for j in order), cancelled_run)

        for failed_dep in ('check', 'build', 'sign-bundle'):
            with self.subTest(failed_dep=failed_dep):
                res = simulate(
                    {'tag': 'v0.16.0', 'prerelease': 'false', 'reuse_attested': 'false', 'duplicate_intent_trigger': 'false'},
                    outcomes={failed_dep: 'failure'},
                )
                self.assertEqual(res['publish'], 'skipped')
                self.assertEqual(res['pin'], 'skipped')

        # Skipped check/build WITHOUT reuse_attested='true' must NOT reach sign-bundle or publish.
        unauthorized_skip = simulate(
            {'tag': 'v0.16.0-rc.11', 'prerelease': 'true', 'reuse_attested': 'false', 'duplicate_intent_trigger': 'false'},
            outcomes={'check': 'skipped', 'build': 'skipped'},
        )
        self.assertEqual(unauthorized_skip['sign-bundle'], 'skipped')
        self.assertEqual(unauthorized_skip['publish'], 'skipped')

        # Duplicate intent trigger skips everything downstream of resolve.
        dup = simulate({'tag': 'v0.16.0', 'prerelease': 'false',
                        'reuse_attested': 'false', 'duplicate_intent_trigger': 'true'})
        self.assertTrue(all(dup[j] == 'skipped' for j in order), dup)

        # Ordinary main push (empty tag): runs check only.
        ordinary = simulate({'tag': '', 'prerelease': 'false',
                             'reuse_attested': 'false', 'duplicate_intent_trigger': 'false'})
        self.assertEqual(ordinary['check'], 'success')
        self.assertTrue(all(ordinary[j] == 'skipped' for j in order if j != 'check'), ordinary)

    def test_bundle_upload_once_durable_recovery_and_portable_checksum_verifier(self):
        bundle_mod = telemetry_lab.script_module('scripts/release-bundle.py')
        import release_policy
        targets = [row['target'] for row in release_policy.build_matrix(ROOT)['include']]
        tag = 'v1.2.3'
        sha = 'a' * 40

        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            retained = tmp / 'retained'
            pub, _, archive_digests, _ = self._build_signed_bundle(
                retained, tag, sha, targets, run_id='101', repo='fixture/repo')

            # Portable dist/-relative checksum verification passes from any cwd.
            sums = bundle_mod.verify_sha256sums(
                retained / 'SHA256SUMS', retained / 'dist',
                {f'af-{tag}-{t}.tar.gz' for t in targets} | {'release-provenance.json'},
            )
            self.assertEqual(len(sums), len(targets) + 1)
            expected_bundle_digest = bundle_mod.compute_bundle_digest(retained)

            # Negative cases for verify_sha256sums.
            bad_sums = tmp / 'bad.sums'
            bad_sums.write_text('0' * 64 + '  ../escape.tar.gz\n', encoding='utf-8')
            with self.assertRaisesRegex(ValueError, 'malformed|invalid'):
                bundle_mod.verify_sha256sums(bad_sums, retained / 'dist')

            tampered_copy = tmp / 'tampered-dist'
            shutil.copytree(retained / 'dist', tampered_copy)
            first_archive = tampered_copy / f'af-{tag}-{targets[0]}.tar.gz'
            first_archive.write_bytes(first_archive.read_bytes() + b'corrupt')
            with self.assertRaisesRegex(ValueError, 'signed digest mismatch in dist/'):
                bundle_mod.verify_sha256sums(retained / 'SHA256SUMS', tampered_copy)

            # Zip the retained bundle to test download_by_id and multi-run cross-attempt restore.
            import zipfile as zf
            bundle_zip = tmp / 'bundle.zip'
            with zf.ZipFile(bundle_zip, 'w') as z:
                for p in sorted(retained.rglob('*')):
                    if p.is_file():
                        z.write(p, p.relative_to(retained).as_posix())

            fake_bin = tmp / 'bin'
            fake_bin.mkdir()
            state_file = tmp / 'gh-state.json'
            state_file.write_text(json.dumps({
                'artifact_id': 505,
                'run_id': 101,
                'bundle_dir': str(retained),
                'bundle_zip': str(bundle_zip),
                'name': f'release-signed-{tag}-{sha}',
                'sha': sha,
                'expired': False,
                'duplicate': False,
            }))
            gh = fake_bin / 'gh'
            gh.write_text('#!' + sys.executable + '\n' + '''
import json, os, shutil, sys
from pathlib import Path

state = json.loads(Path(os.environ['FAKE_GH_STATE']).read_text())
args = sys.argv[1:]
if args[0] == 'api':
    include = '--include' in args
    endpoint = args[1]
    if 'actions/artifacts?name=' in endpoint:
        art = {'id': state['artifact_id'], 'name': state['name'], 'expired': state['expired'],
               'workflow_run': {'id': state['run_id'], 'head_sha': state['sha']}}
        rows = [art, {**art, 'id': art['id'] + 1}] if state['duplicate'] else [art]
        print(json.dumps({'total_count': len(rows), 'artifacts': rows}))
    elif endpoint.endswith('/actions/artifacts/' + str(state['artifact_id'])):
        print(json.dumps({'id': state['artifact_id'], 'name': state['name'], 'expired': state['expired'],
                          'workflow_run': {'id': state['run_id'], 'head_sha': state['sha']}}))
    elif endpoint.endswith('/actions/artifacts/' + str(state['artifact_id']) + '/zip'):
        sys.stdout.buffer.write(Path(state['bundle_zip']).read_bytes())
    elif 'releases?' in endpoint:
        if include:
            print('HTTP/2 200\\r\\n\\r\\n[]', end='')
        else:
            print('[]')
    elif endpoint.endswith('/actions/runs/' + str(state['run_id'])):
        print(json.dumps({'id': state['run_id'], 'workflow_id': 77, 'head_sha': state['sha'],
                          'path': '.github/workflows/release.yml@main', 'event': 'push'}))
    elif endpoint.endswith('/actions/workflows/release.yml'):
        print(json.dumps({'id': 77, 'path': '.github/workflows/release.yml'}))
    else:
        sys.exit('unexpected api: ' + endpoint)
elif args[:2] == ['run', 'download']:
    dest = Path(args[args.index('--dir') + 1])
    src = Path(state['bundle_dir'])
    shutil.copytree(src / 'dist', dest / 'dist', symlinks=True)
    for f in ('SHA256SUMS', 'SHA256SUMS.minisig', 'install.sh'):
        shutil.copyfile(src / f, dest / f)
else:
    sys.exit('unexpected gh: ' + repr(args))
''')
            gh.chmod(0o755)

            # Simulate multiple cross-run resumes (run 2 and run 3) restoring the exact run-1 bundle.
            results = []
            for run_num in (2, 3):
                work = tmp / f'resume-run-{run_num}'
                work.mkdir()
                shutil.copytree(ROOT / PREFLIGHT.devrec_records.STATE,
                                work / PREFLIGHT.devrec_records.STATE)
                (work / 'crates/af/keys').mkdir(parents=True)
                shutil.copyfile(pub, work / 'crates/af/keys/release.pub')
                out_file = work / 'github-output'
                digests_file = work / 'expected-digests.json'
                digests_file.write_text(json.dumps(archive_digests))
                env = {
                    **os.environ,
                    'PATH': str(fake_bin) + os.pathsep + os.environ['PATH'],
                    'FAKE_GH_STATE': str(state_file),
                    'GH_REPO': 'fixture/repo',
                    'GITHUB_OUTPUT': str(out_file),
                    'AF_DEVREC_TARGET_DIR': str(PREFLIGHT.devrec_records.target_base()),
                }
                proc = subprocess.run(
                    [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                     tag, sha, '--expected-digests', str(digests_file)],
                    cwd=work, env=env, capture_output=True, text=True,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                parsed = dict(line.split('=', 1) for line in out_file.read_text().splitlines())
                self.assertEqual(parsed['reused'], 'true')
                self.assertEqual(parsed['restored'], 'true')
                self.assertEqual(parsed['bundle_run_id'], '101')
                self.assertEqual(parsed['bundle_artifact_id'], '505')
                self.assertEqual(parsed['bundle_digest'], expected_bundle_digest)
                results.append(parsed)

                # download-by-id reproduces the exact same bundle and verifies digest.
                dl_dest = work / 'downloaded'
                dl = subprocess.run(
                    [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                     '--download-by-id', tag, sha,
                     '--run-id', '101', '--artifact-id', '505',
                     '--expected-digest', expected_bundle_digest,
                     '--dest', str(dl_dest)],
                    cwd=work, env=env, capture_output=True, text=True,
                )
                self.assertEqual(dl.returncode, 0, dl.stderr)
                self.assertEqual(bundle_mod.compute_bundle_digest(dl_dest), expected_bundle_digest)

                # Wrong digest in download-by-id must fail closed.
                bad_dl = subprocess.run(
                    [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'),
                     '--download-by-id', tag, sha,
                     '--run-id', '101', '--artifact-id', '505',
                     '--expected-digest', 'sha256:' + '0' * 64,
                     '--dest', str(work / 'bad-dl')],
                    cwd=work, env=env, capture_output=True, text=True,
                )
                self.assertNotEqual(bad_dl.returncode, 0)
                self.assertIn('digest differs', bad_dl.stderr)

            self.assertEqual(results[0], results[1])

            # Duplicate artifacts and missing/null expired flag fail closed (never silently accept).
            state = json.loads(state_file.read_text())
            state['duplicate'] = True
            state_file.write_text(json.dumps(state))
            dup_proc = subprocess.run(
                [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'), tag, sha],
                cwd=tmp / 'resume-run-2', env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(dup_proc.returncode, 0)
            self.assertIn('ambiguous or expired', dup_proc.stderr)

            state['duplicate'] = False
            state['expired'] = None
            state_file.write_text(json.dumps(state))
            null_exp = subprocess.run(
                [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'), tag, sha],
                cwd=tmp / 'resume-run-2', env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(null_exp.returncode, 0)
            self.assertIn('ambiguous or expired', null_exp.stderr)

            # _safe_extract_zip rejects duplicate entries, non-regular POSIX modes (e.g. FIFO),
            # and raw dot/empty path segments (not normalized away by pathlib.Path.parts).
            dup_zip = tmp / 'dup.zip'
            with zf.ZipFile(dup_zip, 'w') as z:
                z.writestr('install.sh', b'first')
                z.writestr('./install.sh', b'second')
            with self.assertRaisesRegex(ValueError, 'duplicate entry'):
                bundle_mod._safe_extract_zip(dup_zip, tmp / 'dup-out')

            for bad_zip_label, member_name in (
                ('double-dot-slash', '././install.sh'),
                ('embedded-dot', 'dist/./af.tar.gz'),
                ('double-slash', 'dist//af.tar.gz'),
                ('dotdot', 'dist/../escape.sh'),
            ):
                with self.subTest(bad_zip=bad_zip_label):
                    bad_zip = tmp / f'bad-{bad_zip_label}.zip'
                    with zf.ZipFile(bad_zip, 'w') as z:
                        z.writestr(member_name, b'payload')
                    with self.assertRaisesRegex(ValueError, 'path traversal|invalid path'):
                        bundle_mod._safe_extract_zip(bad_zip, tmp / f'out-{bad_zip_label}')

            fifo_zip = tmp / 'fifo.zip'
            with zf.ZipFile(fifo_zip, 'w') as z:
                info = zf.ZipInfo('pipe')
                info.external_attr = (0o010644 << 16)
                z.writestr(info, b'')
            with self.assertRaisesRegex(ValueError, 'unsupported entry type'):
                bundle_mod._safe_extract_zip(fifo_zip, tmp / 'fifo-out')

            # verify_bundle_dir fails closed when GH_REPO/repo is missing, empty, or mismatched,
            # and rejects non-string provenance repository/run_id fields.
            env_without_repo = {k: v for k, v in os.environ.items() if k != 'GH_REPO'}
            with patch.dict(os.environ, env_without_repo, clear=True):
                with self.assertRaisesRegex(ValueError, 'expected repository'):
                    bundle_mod.verify_bundle_dir(
                        retained, tag, sha, pubkey=pub, expected_targets=targets,
                    )
            for bad_repo in ('', '   '):
                with patch.dict(os.environ, {'GH_REPO': bad_repo}):
                    with self.assertRaisesRegex(ValueError, 'expected repository'):
                        bundle_mod.verify_bundle_dir(
                            retained, tag, sha, pubkey=pub, expected_targets=targets,
                        )
                with self.assertRaisesRegex(ValueError, 'expected repository'):
                    bundle_mod.verify_bundle_dir(
                        retained, tag, sha, pubkey=pub, expected_targets=targets, repo=bad_repo,
                    )
            with self.assertRaisesRegex(ValueError, 'provenance differs'):
                bundle_mod.verify_bundle_dir(
                    retained, tag, sha, pubkey=pub, expected_targets=targets, repo='other/repo',
                )

            bad_prov_dir = tmp / 'bad-prov-bundle'
            shutil.copytree(retained, bad_prov_dir)
            prov_file = bad_prov_dir / 'dist/release-provenance.json'
            for bad_field, bad_val in (('run_id', 101), ('repository', ''), ('repository', None)):
                prov_obj = json.loads((retained / 'dist/release-provenance.json').read_text(encoding='utf-8'))
                prov_obj[bad_field] = bad_val
                prov_file.write_text(json.dumps(prov_obj, sort_keys=True) + '\n', encoding='utf-8')
                with self.assertRaisesRegex(ValueError, 'provenance differs'):
                    bundle_mod.verify_bundle_dir(
                        bad_prov_dir, tag, sha, pubkey=pub, expected_targets=targets, repo='fixture/repo',
                    )

            # Direct restore() API contract returns a structured dict (not bool) for both
            # first-run (reused=False) and restored (reused=True) paths, and rejects symlinks.
            with patch.object(bundle_mod.observation, 'pages', return_value=[]), \
                    patch.object(bundle_mod.observation, 'releases', return_value=[]):
                first_run = bundle_mod.restore(tag, sha, expected_targets=targets)
            self.assertIsInstance(first_run, dict)
            self.assertIs(first_run['reused'], False)
            self.assertIs(first_run['restored'], False)
            self.assertEqual(first_run['bundle_name'], f'release-signed-{tag}-{sha}')
            self.assertEqual(first_run['bundle_digest'], '')

            symlink_retained = tmp / 'symlink-retained'
            shutil.copytree(retained, symlink_retained)
            (symlink_retained / 'dist/sneaky-link').symlink_to('/etc/hosts')
            state = json.loads(state_file.read_text())
            state['expired'] = False
            state['bundle_dir'] = str(symlink_retained)
            state_file.write_text(json.dumps(state))
            symlink_proc = subprocess.run(
                [sys.executable, '-I', str(ROOT / 'scripts/release-bundle.py'), tag, sha],
                cwd=tmp / 'resume-run-2', env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(symlink_proc.returncode, 0)
            self.assertIn('symlink', symlink_proc.stderr)

    def test_qualify_exact_payload_three_targets_and_aggregate_fail_closed(self):
        bundle_mod = telemetry_lab.script_module('scripts/release-bundle.py')
        qualify_mod = telemetry_lab.script_module('scripts/release-qualify.py')

        matrix = qualify_mod.qualify_matrix(ROOT)['include']
        targets = [row['target'] for row in matrix]
        self.assertEqual(
            set(targets),
            {'aarch64-apple-darwin', 'x86_64-unknown-linux-musl', 'aarch64-unknown-linux-musl'},
        )
        arm_row = next(row for row in matrix if row['target'] == 'aarch64-unknown-linux-musl')
        self.assertEqual(arm_row['cross'], 'zig-qemu')

        tag = 'v1.2.3'
        sha = 'b' * 40
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            bundle_dir = tmp / 'signed-bundle'
            pub, _, _, exe_digests = self._build_signed_bundle(
                bundle_dir, tag, sha, targets, run_id='201', repo='fixture/repo')
            bundle_digest = bundle_mod.compute_bundle_digest(bundle_dir)

            # Stub qemu-aarch64-static + release-smoke.sh verifying AF_TEST_BIN & AF_TEST_BIN_SHA256.
            fake_bin = tmp / 'bin'
            fake_bin.mkdir()
            qemu = fake_bin / 'qemu-aarch64-static'
            qemu.write_text('#!/bin/sh\nexec "$@"\n', encoding='utf-8')
            qemu.chmod(0o755)
            smoke = tmp / 'smoke.sh'
            smoke.write_text(
                '#!/usr/bin/env bash\n'
                'set -euo pipefail\n'
                '[[ -n "${AF_TEST_BIN:-}" && -f "$AF_TEST_BIN" ]]\n'
                '[[ -n "${AF_TEST_BIN_SHA256:-}" ]]\n'
                'actual="$(python3 -c \'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())\' "$AF_TEST_BIN")"\n'
                '[[ "$actual" == "$AF_TEST_BIN_SHA256" ]]\n'
                '"$1" --version >/dev/null\n',
                encoding='utf-8',
            )
            smoke.chmod(0o755)

            receipts_dir = tmp / 'receipts'
            with patch.dict(os.environ, {'PATH': str(fake_bin) + os.pathsep + os.environ['PATH'],
                                         'GH_REPO': 'fixture/repo'}):
                for cell in matrix:
                    cell_out = receipts_dir / f"qualify-receipt-{cell['target']}-{cell['suite']}-{cell['shard_id']}-301-1" / 'receipt.json'
                    receipt = qualify_mod.qualify_cell(
                        tag=tag, sha=sha, target=cell['target'], runner=cell['os'], cross=cell['cross'],
                        suite=cell['suite'], shard_id=cell['shard_id'], shard_count=cell['shard_count'],
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, run_id='301', run_attempt=1,
                        output_path=cell_out, pubkey=pub, expected_targets=targets,
                        smoke_script=smoke, repo='fixture/repo',
                    )
                    self.assertEqual(receipt['executable_sha256'], exe_digests[cell['target']])
                    self.assertEqual(receipt['observed_suite_inventory'], list(qualify_mod.REQUIRED_SUITE_INVENTORY))

                agg_path = tmp / 'qualify-aggregate-receipt.json'
                agg = qualify_mod.aggregate_receipts(
                    tag=tag, sha=sha, run_id='301', run_attempt=1,
                    bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                    bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                    output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                )
                self.assertEqual(agg['schema'], 'af.release-qualify-aggregate/1')
                self.assertEqual(len(agg['cells']), 3)
                self.assertEqual(agg['aggregate_digest'], qualify_mod.canonical_aggregate_digest(agg))

                # Negative 1: Missing cell (delete arm64 receipt) fails closed.
                arm_receipt = next(receipts_dir.rglob('*aarch64-unknown-linux-musl*/receipt.json'))
                arm_bytes = arm_receipt.read_bytes()
                arm_receipt.unlink()
                with self.assertRaisesRegex(ValueError, 'missing qualification receipts'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=1,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )
                arm_receipt.write_bytes(arm_bytes)

                # Negative 2: Duplicate cell receipt fails closed.
                dup_file = receipts_dir / 'duplicate' / 'receipt.json'
                dup_file.parent.mkdir(parents=True)
                dup_file.write_bytes(arm_bytes)
                with self.assertRaisesRegex(ValueError, 'duplicate qualification receipt'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=1,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )
                shutil.rmtree(dup_file.parent)

                # Negative 3: Swapped executable_sha256 (x86_64 binary claimed for aarch64) fails closed.
                swapped = json.loads(arm_bytes.decode())
                swapped['executable_sha256'] = exe_digests['x86_64-unknown-linux-musl']
                arm_receipt.write_bytes(qualify_mod.canonical_json(swapped))
                with self.assertRaisesRegex(ValueError, 'executable_sha256 does not match signed tarball'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=1,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )

                # Negative 4: Foreign run_id, future run_attempt, and stale expected_cell_attempts fail closed.
                arm_receipt.write_bytes(arm_bytes)
                with self.assertRaisesRegex(ValueError, 'stale or mismatched run identity'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='999', run_attempt=1,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )
                future_rec = json.loads(arm_bytes.decode())
                future_rec['run_attempt'] = 3
                arm_receipt.write_bytes(qualify_mod.canonical_json(future_rec))
                with self.assertRaisesRegex(ValueError, 'stale or mismatched run identity'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=2,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )
                arm_receipt.write_bytes(arm_bytes)
                with self.assertRaisesRegex(ValueError, 'stale qualification attempt'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=2,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                        expected_cell_attempts={
                            'aarch64-apple-darwin--exact-payload--0': 1,
                            'x86_64-unknown-linux-musl--exact-payload--0': 1,
                            'aarch64-unknown-linux-musl--exact-payload--0': 2,
                        },
                    )

                # Positive partial-rerun: attempt 2 reruns only arm64 while other 2 cells remain from attempt 1.
                arm_v2 = receipts_dir / 'qualify-receipt-aarch64-unknown-linux-musl-exact-payload-0-301-2' / 'receipt.json'
                arm_v2_doc = json.loads(arm_bytes.decode())
                arm_v2_doc['run_attempt'] = 2
                arm_v2.parent.mkdir(parents=True)
                arm_v2.write_bytes(qualify_mod.canonical_json(arm_v2_doc))
                partial_agg = qualify_mod.aggregate_receipts(
                    tag=tag, sha=sha, run_id='301', run_attempt=2,
                    bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                    bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                    output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    expected_cell_attempts={
                        'aarch64-apple-darwin--exact-payload--0': 1,
                        'x86_64-unknown-linux-musl--exact-payload--0': 1,
                        'aarch64-unknown-linux-musl--exact-payload--0': 2,
                    },
                )
                arm_cell = next(c for c in partial_agg['cells'] if c['target'] == 'aarch64-unknown-linux-musl')
                self.assertEqual(arm_cell['cell_run_attempt'], 2)
                shutil.rmtree(arm_v2.parent)

                # Negative 5: Incomplete observed_suite_inventory fails closed.
                incomplete = json.loads(arm_bytes.decode())
                incomplete['observed_suite_inventory'] = ['version_check']
                arm_receipt.write_bytes(qualify_mod.canonical_json(incomplete))
                with self.assertRaisesRegex(ValueError, 'incomplete observed_suite_inventory'):
                    qualify_mod.aggregate_receipts(
                        tag=tag, sha=sha, run_id='301', run_attempt=1,
                        bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                        bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                        output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                    )
                arm_receipt.write_bytes(arm_bytes)

                # Negative 5b: Symlink inside receipts_dir fails closed (never silently skipped).
                rogue_link = receipts_dir / 'rogue-link.json'
                rogue_link.symlink_to(arm_receipt)
                try:
                    with self.assertRaisesRegex(ValueError, 'contains symlink'):
                        qualify_mod.aggregate_receipts(
                            tag=tag, sha=sha, run_id='301', run_attempt=1,
                            bundle_dir=bundle_dir, bundle_run_id='201', bundle_artifact_id='909',
                            bundle_digest=bundle_digest, receipts_dir=receipts_dir,
                            output_path=agg_path, pubkey=pub, root=ROOT, repo='fixture/repo',
                        )
                finally:
                    rogue_link.unlink()

                # Negative 6: safe_extract_tar_gz AND archive_executable_sha256 identically reject
                # ./../ traversal, raw '.' / empty segments (././af, a/./b, a//b), symlinks,
                # hardlinks, and duplicate entries (eliminating any tar parser differential).
                import io
                for label, entries, pattern in (
                    ('dot-slash-dotdot', [('./../escape.txt', tarfile.REGTYPE, b'x')], 'path traversal'),
                    ('dotdot', [('../escape.txt', tarfile.REGTYPE, b'x')], 'path traversal'),
                    ('double-dot-slash-af', [('././af', tarfile.REGTYPE, b'x')], 'path traversal'),
                    ('parser-diff-af', [('./af', tarfile.REGTYPE, b'good'), ('././af', tarfile.REGTYPE, b'evil')], 'path traversal'),
                    ('embedded-dot', [('af', tarfile.REGTYPE, b'good'), ('completions/./af.bash', tarfile.REGTYPE, b'x')], 'path traversal'),
                    ('double-slash', [('af', tarfile.REGTYPE, b'good'), ('completions//af.bash', tarfile.REGTYPE, b'x')], 'path traversal'),
                    ('symlink', [('af', tarfile.SYMTYPE, b'/bin/sh')], 'unsafe entry'),
                    ('nested-symlink', [('af', tarfile.REGTYPE, b'good'), ('completions/link', tarfile.SYMTYPE, b'/bin/sh')], 'unsafe entry'),
                    ('hardlink', [('af', tarfile.LNKTYPE, b'/bin/sh')], 'unsafe entry'),
                    ('duplicate', [('af', tarfile.REGTYPE, b'a'), ('./af', tarfile.REGTYPE, b'b')], 'duplicate entry'),
                ):
                    with self.subTest(malicious_tar=label):
                        bad_tar = tmp / f'bad-{label}.tar.gz'
                        with tarfile.open(bad_tar, 'w:gz') as tf:
                            for mname, mtype, mdata in entries:
                                info = tarfile.TarInfo(mname)
                                info.type = mtype
                                if mtype in (tarfile.SYMTYPE, tarfile.LNKTYPE):
                                    info.linkname = mdata.decode()
                                    tf.addfile(info)
                                else:
                                    info.size = len(mdata)
                                    tf.addfile(info, io.BytesIO(mdata))
                        with self.assertRaisesRegex(ValueError, pattern):
                            qualify_mod.safe_extract_tar_gz(bad_tar, tmp / f'out-{label}')
                        with self.assertRaisesRegex(ValueError, pattern):
                            qualify_mod.archive_executable_sha256(bad_tar)

    def test_stable_publish_requires_verified_aggregate_and_recovers_from_lost_effects(self):
        bundle_mod = telemetry_lab.script_module('scripts/release-bundle.py')
        qualify_mod = telemetry_lab.script_module('scripts/release-qualify.py')
        import release_policy
        targets = [row['target'] for row in release_policy.build_matrix(ROOT)['include']]
        tag = 'v1.2.3'
        sha = 'c' * 40

        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            work = tmp / 'publish-work'
            work.mkdir()
            shutil.copytree(ROOT / PREFLIGHT.devrec_records.STATE,
                            work / PREFLIGHT.devrec_records.STATE)
            pub, _, archive_digests, exe_digests = self._build_signed_bundle(
                work, tag, sha, targets, run_id='401', repo='fixture/repo')
            (work / 'crates/af/keys').mkdir(parents=True)
            shutil.copyfile(pub, work / 'crates/af/keys/release.pub')
            (work / 'notes.md').write_text('## [1.2.3]\nAuthority compatibility: preserved.\n')

            bundle_digest = bundle_mod.compute_bundle_digest(work, strict_inventory=False)
            sums_digest = 'sha256:' + bundle_mod.sha256_file(work / 'SHA256SUMS')
            matrix_cells = qualify_mod.qualify_matrix(ROOT)['include']
            agg = {
                'schema': 'af.release-qualify-aggregate/1',
                'tag': tag, 'sha': sha, 'run_id': '401', 'run_attempt': 1,
                'bundle_run_id': '401', 'bundle_artifact_id': '808',
                'bundle_digest': bundle_digest, 'sha256sums_digest': sums_digest,
                'cells': [{
                    'target': row['target'], 'runner': row['os'], 'cross': row['cross'],
                    'suite': row['suite'], 'shard_id': row['shard_id'], 'shard_count': row['shard_count'],
                    'cell_run_attempt': 1,
                    'archive_name': f"af-{tag}-{row['target']}.tar.gz",
                    'archive_sha256': archive_digests[row['target']],
                    'executable_sha256': exe_digests[row['target']],
                    'observed_suite_inventory': list(qualify_mod.REQUIRED_SUITE_INVENTORY),
                    'receipt_digest': 'sha256:' + '1' * 64,
                    'status': 'passed',
                } for row in sorted(matrix_cells, key=lambda r: (r['target'], r['suite'], r['shard_id']))],
            }
            agg['aggregate_digest'] = qualify_mod.canonical_aggregate_digest(agg)
            agg_path = tmp / 'agg.json'
            agg_path.write_bytes(qualify_mod.canonical_json(agg))

            fake_bin = tmp / 'bin'
            fake_bin.mkdir()
            remote_assets = tmp / 'remote-assets'
            remote_assets.mkdir()
            state_path = tmp / 'release-state.json'
            state_path.write_text(json.dumps({
                'release': None, 'crash_after': None, 'creates': 0, 'uploads': 0, 'edits': 0,
            }))
            gh = fake_bin / 'gh'
            gh.write_text('#!' + sys.executable + '\n' + '''
import json, os, shutil, sys
from pathlib import Path

state_path = Path(os.environ['FAKE_REL_STATE'])
assets_dir = Path(os.environ['FAKE_REL_ASSETS'])
state = json.loads(state_path.read_text())
args = sys.argv[1:]

def save():
    state_path.write_text(json.dumps(state))

if args[0] == 'api':
    include = '--include' in args
    endpoint = args[1]
    if 'releases?' in endpoint:
        rows = [state['release']] if state['release'] else []
        body = json.dumps(rows)
        print(('HTTP/2 200\\r\\n\\r\\n' + body) if include else body, end='')
    elif endpoint.endswith('/releases/99'):
        print(json.dumps(state['release']))
    else:
        sys.exit('unexpected api: ' + endpoint)
elif args[:2] == ['release', 'create']:
    state['creates'] += 1
    tag = args[2]
    target = args[args.index('--target') + 1]
    state['release'] = {'id': 99, 'tag_name': tag, 'target_commitish': target, 'draft': True, 'assets': []}
    crash = state['crash_after'] == 'create'
    if crash:
        state['crash_after'] = None
    save()
    if crash:
        sys.exit(1)
elif args[:2] == ['release', 'upload']:
    state['uploads'] += 1
    src = Path(args[3])
    shutil.copyfile(src, assets_dir / src.name)
    state['release']['assets'].append({'name': src.name})
    save()
elif args[:2] == ['release', 'download']:
    name = args[args.index('--pattern') + 1]
    dest = Path(args[args.index('--dir') + 1])
    shutil.copyfile(assets_dir / name, dest / name)
elif args[:2] == ['release', 'edit']:
    state['edits'] += 1
    state['release']['draft'] = False
    crash = state['crash_after'] == 'edit'
    if crash:
        state['crash_after'] = None
    save()
    if crash:
        sys.exit(1)
else:
    sys.exit('unexpected gh: ' + repr(args))
''')
            gh.chmod(0o755)
            env = {
                **os.environ,
                'PATH': str(fake_bin) + os.pathsep + os.environ['PATH'],
                'FAKE_REL_STATE': str(state_path),
                'FAKE_REL_ASSETS': str(remote_assets),
                'GH_REPO': 'fixture/repo',
                'AF_DEVREC_TARGET_DIR': str(PREFLIGHT.devrec_records.target_base()),
            }

            # 1. Stable publish without --qualify-aggregate is refused before any API effect.
            no_agg = subprocess.run(
                [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha],
                cwd=work, env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(no_agg.returncode, 0)
            self.assertIn('requires verified --qualify-aggregate', no_agg.stderr)
            self.assertEqual(json.loads(state_path.read_text())['creates'], 0)

            # 1b. Missing or empty GH_REPO fails closed before any API effect.
            for bad_env_label, bad_env in (
                ('unset', {k: v for k, v in env.items() if k != 'GH_REPO'}),
                ('empty', {**env, 'GH_REPO': ''}),
            ):
                with self.subTest(gh_repo=bad_env_label):
                    res = subprocess.run(
                        [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha,
                         '--qualify-aggregate', str(agg_path),
                         '--expected-aggregate-digest', agg['aggregate_digest']],
                        cwd=work, env=bad_env, capture_output=True, text=True,
                    )
                    self.assertNotEqual(res.returncode, 0)
                    self.assertIn('expected repository', res.stderr)
            self.assertEqual(json.loads(state_path.read_text())['creates'], 0)

            # 2. Wrong or empty --expected-aggregate-digest / bundle IDs / run_id / bundle_digest are refused before any API effect.
            for bad_args, err_text in (
                (['--expected-aggregate-digest', 'sha256:' + '0' * 64], 'aggregate digest differs'),
                (['--expected-aggregate-digest', ''], 'aggregate digest differs'),
                (['--expected-aggregate-digest', agg['aggregate_digest'],
                  '--expected-bundle-run-id', '999'], 'provenance run_id differs'),
                (['--expected-aggregate-digest', agg['aggregate_digest'],
                  '--expected-bundle-artifact-id', '999'], 'bundle_artifact_id differs'),
                (['--expected-aggregate-digest', agg['aggregate_digest'],
                  '--expected-bundle-digest', 'sha256:' + '0' * 64], 'bundle digest differs'),
                (['--expected-aggregate-digest', agg['aggregate_digest'],
                  '--expected-run-id', '999'], 'run_id differs'),
            ):
                bad_dig = subprocess.run(
                    [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha,
                     '--qualify-aggregate', str(agg_path), *bad_args],
                    cwd=work, env=env, capture_output=True, text=True,
                )
                self.assertNotEqual(bad_dig.returncode, 0)
                self.assertIn(err_text, bad_dig.stderr)
            self.assertEqual(json.loads(state_path.read_text())['creates'], 0)

            # 2b. Forged cell runner/cross/suite, missing cell_run_attempt, or extra cell fail closed even with valid digest.
            for label, mutate, err_text in (
                ('wrong-runner', lambda d: d['cells'][0].update({'runner': 'ubuntu-24.04', 'cross': 'zig'}), 'cell metadata mismatch'),
                ('wrong-suite', lambda d: d['cells'][0].update({'suite': 'forged'}), 'unexpected Stable qualification cell'),
                ('bad-attempt', lambda d: d['cells'][0].update({'cell_run_attempt': 2}), 'cell metadata mismatch'),
                ('extra-cell', lambda d: d['cells'].append({**d['cells'][0], 'shard_id': 1}), 'unexpected Stable qualification cell'),
                ('bad-bundle-run', lambda d: d.update({'bundle_run_id': '999'}), 'bundle_run_id differs'),
            ):
                with self.subTest(forged_aggregate=label):
                    forged = json.loads(json.dumps(agg))
                    mutate(forged)
                    forged['aggregate_digest'] = qualify_mod.canonical_aggregate_digest(forged)
                    forged_path = tmp / f'agg-{label}.json'
                    forged_path.write_bytes(qualify_mod.canonical_json(forged))
                    res = subprocess.run(
                        [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha,
                         '--qualify-aggregate', str(forged_path),
                         '--expected-aggregate-digest', forged['aggregate_digest']],
                        cwd=work, env=env, capture_output=True, text=True,
                    )
                    self.assertNotEqual(res.returncode, 0)
                    self.assertIn(err_text, res.stderr)
            self.assertEqual(json.loads(state_path.read_text())['creates'], 0)

            # 3. Conflicting existing draft asset blocks publication.
            conflict_state = json.loads(state_path.read_text())
            conflict_state['release'] = {
                'id': 99, 'tag_name': tag, 'target_commitish': sha, 'draft': True,
                'assets': [{'name': 'install.sh'}],
            }
            (remote_assets / 'install.sh').write_bytes(b'conflicting foreign bytes')
            state_path.write_text(json.dumps(conflict_state))
            conflict = subprocess.run(
                [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha,
                 '--qualify-aggregate', str(agg_path),
                 '--expected-aggregate-digest', agg['aggregate_digest']],
                cwd=work, env=env, capture_output=True, text=True,
            )
            self.assertNotEqual(conflict.returncode, 0)
            self.assertIn('conflicting published asset install.sh', conflict.stderr)

            # 4. Lost `gh release create` and lost `gh release edit` responses reconcile cleanly.
            (remote_assets / 'install.sh').unlink()
            state_path.write_text(json.dumps({
                'release': None, 'crash_after': 'create', 'creates': 0, 'uploads': 0, 'edits': 0,
            }))
            cmd = [sys.executable, '-I', str(ROOT / 'scripts/release-publish.py'), tag, sha,
                   '--qualify-aggregate', str(agg_path),
                   '--expected-aggregate-digest', agg['aggregate_digest']]
            first = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
            self.assertNotEqual(first.returncode, 0)
            # Now simulate lost reply on edit as well.
            st = json.loads(state_path.read_text())
            st['crash_after'] = 'edit'
            state_path.write_text(json.dumps(st))
            second = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
            self.assertNotEqual(second.returncode, 0)
            # Third attempt (e.g. downstream pin retry / reconciliation) succeeds idempotently.
            third = subprocess.run(cmd, cwd=work, env=env, capture_output=True, text=True)
            self.assertEqual(third.returncode, 0, third.stderr)
            final = json.loads(state_path.read_text())
            self.assertEqual(final['creates'], 1)
            self.assertEqual(final['uploads'], 7)
            self.assertEqual(final['edits'], 1)
            self.assertFalse(final['release']['draft'])

    def test_native_reference_qualification_refuses_missing_approval_or_failed_matrix(self):
        source = (ROOT / '.github/workflows/afl-native-reference.yml').read_text(encoding='utf-8')
        qualify = workflow_text.jobs(source)['qualify']
        step, = (step for step in workflow_text.steps(qualify)
                 if 'Check receipt and package matches' in step[0])
        recipe = workflow_text.block(step, 'run')
        for native_result, lock, message in [
            ('success', '', 'Missing AFL_REFERENCE_APPROVED_LOCK'),
            ('failure', 'fixture-private-value', 'Native reference matrix failed'),
        ]:
            with self.subTest(native_result=native_result), tempfile.TemporaryDirectory() as tmp:
                result = subprocess.run(
                    ['bash', '-c', recipe], cwd=tmp, capture_output=True, text=True,
                    env={'PATH': tmp, 'AF_REFERENCE_NATIVE_RESULT': native_result,
                         'AF_REFERENCE_APPROVED_LOCK': lock}, executable=shutil.which('bash'))
                self.assertEqual(result.returncode, 1, result)
                self.assertIn(message, result.stderr)
                self.assertNotIn('fixture-private-value', result.stdout + result.stderr)
                self.assertFalse((Path(tmp) / 'approved-afl.lock').exists())

    def test_reconciler_workflow_checks_dedicated_configuration_before_github(self):
        source = (ROOT / '.github/workflows/reconcile-checks.yml').read_text(encoding='utf-8')
        job = workflow_text.jobs(source)['reconcile']
        steps = [step for step in workflow_text.steps(job)
                 if 'scripts/attempt-ledger.py reconcile' in '\n'.join(step)]
        self.assertEqual(len(steps), 2)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            event = root / 'event.json'
            event.write_text('{}', encoding='utf-8')
            output = root / 'output'
            marker = root / 'api-called'
            gh = root / 'gh'
            gh.write_text('#!/bin/sh\n[ "$GH_TOKEN" = fixture-app ] || exit 9\n'
                          'printf called > "$API_MARKER"\nprintf "[]\\n"\n', encoding='utf-8')
            gh.chmod(0o700)
            env = {
                'PATH': os.pathsep.join((tmp, str(Path(sys.executable).parent), '/usr/bin', '/bin')),
                'GITHUB_REPOSITORY': 'fixture/repo', 'GITHUB_EVENT_PATH': str(event),
                'GITHUB_OUTPUT': str(output), 'EVENT_NAME': 'workflow_dispatch',
                'INPUT_HEAD_SHA': '', 'API_MARKER': str(marker),
                'GITHUB_TOKEN': 'fixture-default-token',
            }
            ready = {'GH_TOKEN': 'fixture-app', 'AF_RECONCILER_STATE_KEY': 'fixture-state-key',
                     'AF_RECONCILER_APP_SLUG': 'fixture-reconciler'}
            for index, step in enumerate(steps):
                recipe = workflow_text.block(step, 'run')
                for overrides, expected in [
                    ({'GH_TOKEN': ''}, 'secrets.AF_RECONCILER_TOKEN'),
                    ({'AF_RECONCILER_STATE_KEY': ''}, 'secrets.AF_RECONCILER_STATE_KEY'),
                    ({'AF_RECONCILER_APP_SLUG': ''}, 'vars.AF_RECONCILER_APP_SLUG'),
                    ({'AF_RECONCILER_APP_SLUG': 'github-actions'}, 'never github-actions'),
                    ({'AF_RECONCILER_APP_ID': '15368'}, 'never github-actions'),
                    ({'AF_RECONCILER_APP_ID': 'fixture-private-value'}, 'vars.AF_RECONCILER_APP_ID'),
                    ({}, None),
                    ({'AF_RECONCILER_APP_SLUG': '', 'AF_RECONCILER_APP_ID': '123'}, None),
                ]:
                    with self.subTest(step=index, overrides=overrides):
                        marker.unlink(missing_ok=True)
                        output.unlink(missing_ok=True)
                        result = subprocess.run(
                            ['bash', '-c', recipe], cwd=ROOT, capture_output=True, text=True,
                            env={**env, **ready, **overrides})
                        self.assertNotIn('fixture-private-value', result.stderr + result.stdout)
                        if expected:
                            self.assertNotEqual(result.returncode, 0, result)
                            self.assertIn(expected, result.stderr)
                            self.assertFalse(marker.exists() or output.exists())
                        else:
                            self.assertEqual(result.returncode, 0, result)
                            self.assertTrue(marker.exists())
                            if index == 0:
                                self.assertEqual(output.read_text(), 'needs_verification=false\n')

    def test_afl_native_reference_determinism_and_no_auto_lock_mutation(self):
        afl_text = (ROOT / '.github/workflows/afl-native-reference.yml').read_text(encoding='utf-8')
        jobs = workflow_text.jobs(afl_text)
        build_step = next(s for s in workflow_text.steps(jobs['native'])
                          if 'Build native worker and launcher' in s[0])
        step_env = {k: v.strip("'\"") for k, v in workflow_text.env(build_step).items()}
        self.assertEqual(step_env['CARGO_PROFILE_DEV_DEBUG'], '0')
        self.assertEqual(step_env['CARGO_PROFILE_DEV_CODEGEN_UNITS'], '1')
        self.assertEqual(step_env['CARGO_PROFILE_DEV_STRIP'], 'symbols')
        self.assertEqual(step_env['CARGO_INCREMENTAL'], '0')
        self.assertEqual(step_env['SOURCE_DATE_EPOCH'], '0')
        self.assertEqual(step_env['ZERO_AR_DATE'], '1')

        recipe = workflow_text.block(build_step, 'run')
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            fake_bin = tmp / 'bin'
            fake_bin.mkdir()
            capture = tmp / 'cargo-env.json'

            def stub(name, body):
                path = fake_bin / name
                path.write_text('#!' + sys.executable + '\n' + body, encoding='utf-8')
                path.chmod(0o755)

            stub('rustup', 'import sys; sys.exit(0)\n')
            stub('rustc', 'print("/fixture/sysroot")\n')
            stub('cygpath', 'import sys; print("C:\\\\win" + sys.argv[-1].replace("/", "\\\\"))\n')
            stub('python', 'import sys; sys.exit(0)\n')
            stub('cargo', '''
import json, os, sys
from pathlib import Path
Path(os.environ['CAPTURE_FILE']).write_text(json.dumps({
    'argv': sys.argv[1:],
    'RUSTFLAGS': os.environ.get('RUSTFLAGS', ''),
    'CFLAGS': os.environ.get('CFLAGS', ''),
    'SOURCE_DATE_EPOCH': os.environ.get('SOURCE_DATE_EPOCH', ''),
    'ZERO_AR_DATE': os.environ.get('ZERO_AR_DATE', ''),
    'CARGO_INCREMENTAL': os.environ.get('CARGO_INCREMENTAL', ''),
    'CARGO_PROFILE_DEV_DEBUG': os.environ.get('CARGO_PROFILE_DEV_DEBUG', ''),
    'CARGO_PROFILE_DEV_CODEGEN_UNITS': os.environ.get('CARGO_PROFILE_DEV_CODEGEN_UNITS', ''),
    'CARGO_PROFILE_DEV_STRIP': os.environ.get('CARGO_PROFILE_DEV_STRIP', ''),
}))
''')
            for target, required_flag, expects_cflags in (
                ('x86_64-unknown-linux-gnu', '-C link-arg=-Wl,--build-id=none', True),
                ('x86_64-unknown-linux-musl', '-C link-arg=-Wl,--build-id=none', True),
                ('aarch64-apple-darwin', '-C link-arg=-Wl,-no_uuid', True),
                ('x86_64-pc-windows-msvc', '-C link-arg=/Brepro', False),
            ):
                with self.subTest(target=target):
                    capture.unlink(missing_ok=True)
                    run_env = {
                        **step_env,
                        'PATH': str(fake_bin) + os.pathsep + '/usr/bin:/bin',
                        'HOME': str(tmp / 'home'),
                        'CARGO_HOME': str(tmp / 'cargo-home'),
                        'AF_REFERENCE_TARGET': target,
                        'CAPTURE_FILE': str(capture),
                    }
                    proc = subprocess.run(['bash', '-c', recipe], cwd=tmp, env=run_env,
                                          capture_output=True, text=True)
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    recorded = json.loads(capture.read_text())
                    rf = recorded['RUSTFLAGS']
                    self.assertIn('=/afactory', rf)
                    self.assertIn('=/cargo', rf)
                    self.assertIn('=/rustc', rf)
                    self.assertIn('-C debuginfo=0', rf)
                    self.assertIn('-C codegen-units=1', rf)
                    self.assertIn('-C strip=symbols', rf)
                    self.assertIn(required_flag, rf)
                    if expects_cflags:
                        self.assertIn('-ffile-prefix-map=', recorded['CFLAGS'])
                        self.assertIn('=/cargo', recorded['CFLAGS'])
                        self.assertIn('-g0', recorded['CFLAGS'])
                    if target == 'x86_64-pc-windows-msvc':
                        self.assertIn('/EMITTOOLVERSIONINFO:NO', rf)
                        self.assertIn('/DEBUG:NONE', rf)
                        self.assertIn('/NOCOFFGRPINFO', rf)

        # Never auto-mutate vars.AFL_REFERENCE_APPROVED_LOCK anywhere in workflows or release tooling.
        for rel in ('.github/workflows/afl-native-reference.yml',
                    '.github/workflows/ci.yml',
                    '.github/workflows/release.yml',
                    'scripts/dev-release.py'):
            body = (ROOT / rel).read_text(encoding='utf-8')
            self.assertNotIn('gh variable set AFL_REFERENCE_APPROVED_LOCK', body, rel)
            self.assertNotIn('/actions/variables/AFL_REFERENCE_APPROVED_LOCK', body, rel)
        self.assertIn('AF_REFERENCE_APPROVED_LOCK: ${{ vars.AFL_REFERENCE_APPROVED_LOCK }}', afl_text)
        self.assertNotIn('actions: write', afl_text)
        self.assertNotIn('contents: write', afl_text)

    def test_afl_connector_closure_decoupled_from_workspace_version_bumps(self):
        import tomllib

        workspace_doc = tomllib.loads((ROOT / 'Cargo.toml').read_text(encoding='utf-8'))
        workspace_version = workspace_doc['workspace']['package']['version']
        members = workspace_doc['workspace']['members']

        # Walk the transitive workspace path-dependency closure starting at crates/af-connector.
        manifests_by_name = {}
        for member in members:
            manifest_path = ROOT / member / 'Cargo.toml'
            doc = tomllib.loads(manifest_path.read_text(encoding='utf-8'))
            manifests_by_name[doc['package']['name']] = (manifest_path, doc)

        closure = {}
        stack = ['af-connector']
        while stack:
            pkg_name = stack.pop()
            if pkg_name in closure:
                continue
            manifest_path, doc = manifests_by_name[pkg_name]
            closure[pkg_name] = (manifest_path, doc)
            dep_tables = [doc.get('dependencies', {}), doc.get('build-dependencies', {})]
            for target_cfg in doc.get('target', {}).values():
                dep_tables.append(target_cfg.get('dependencies', {}))
                dep_tables.append(target_cfg.get('build-dependencies', {}))
            for table in dep_tables:
                for dep_key, dep_spec in table.items():
                    if isinstance(dep_spec, dict) and 'path' in dep_spec:
                        dep_pkg = dep_spec.get('package', dep_key)
                        if dep_pkg in manifests_by_name:
                            stack.append(dep_pkg)

        self.assertEqual(
            set(closure),
            {'af-connector', 'af-extension', 'af-process', 'af-redact'},
        )
        lock_doc = tomllib.loads((ROOT / 'Cargo.lock').read_text(encoding='utf-8'))
        locked_versions = {
            pkg['name']: pkg['version']
            for pkg in lock_doc['package']
            if 'source' not in pkg
        }
        pinned_versions = {}
        for pkg_name, (manifest_path, doc) in closure.items():
            pkg_version = doc['package'].get('version')
            self.assertIsInstance(
                pkg_version, str,
                f'{manifest_path} must pin an explicit version instead of version.workspace = true',
            )
            self.assertNotEqual(pkg_version, workspace_version)
            self.assertEqual(locked_versions[pkg_name], pkg_version)
            pinned_versions[pkg_name] = pkg_version

        # Simulate a workspace release-version bump and verify real `cargo metadata --locked --offline`
        # moves workspace-versioned crates (`af`) while keeping every crate in `af-connector`'s
        # closure pinned to its exact unchanged version.
        nightly_mod = telemetry_lab.script_module('scripts/nightly/build.py')
        bumped = '99.99.99-rc.1'
        with tempfile.TemporaryDirectory() as directory:
            copy = Path(directory) / 'workspace'
            copy.mkdir()
            for fname in ('Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml'):
                shutil.copyfile(ROOT / fname, copy / fname)
            for member in members:
                src_dir = copy / member / 'src'
                src_dir.mkdir(parents=True)
                shutil.copyfile(ROOT / member / 'Cargo.toml', copy / member / 'Cargo.toml')
                (src_dir / 'lib.rs').write_text('', encoding='utf-8')
                (src_dir / 'main.rs').write_text('fn main() {}\n', encoding='utf-8')

            nightly_mod.rewrite_source(str(copy), bumped)
            meta = subprocess.run(
                ['cargo', 'metadata', '--locked', '--offline', '--no-deps', '--format-version', '1'],
                cwd=copy, capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(meta.returncode, 0, meta.stderr)
            resolved = {pkg['name']: pkg['version'] for pkg in json.loads(meta.stdout)['packages']}
            self.assertEqual(resolved['af'], bumped)
            for pkg_name, expected_version in pinned_versions.items():
                self.assertEqual(
                    resolved[pkg_name], expected_version,
                    f'{pkg_name} version drifted after workspace release bump',
                )

    def test_sign_bundle_requires_attested_digests_and_verifies_before_signing(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text(encoding='utf-8')
        sign_steps = workflow_text.steps(workflow_text.jobs(workflow)['sign-bundle'])
        step_names = [s[0] for s in sign_steps]

        restore_idx = next(i for i, n in enumerate(step_names) if 'Restore original signed publication bytes' in n)
        verify_idx = next(i for i, n in enumerate(step_names) if 'Verify downloaded platform archives before signing' in n)
        sign_idx = next(i for i, n in enumerate(step_names) if 'Checksum and sign' in n)
        self.assertLess(restore_idx, verify_idx)
        self.assertLess(verify_idx, sign_idx)

        verify_step = sign_steps[verify_idx]
        verify_env = workflow_text.env(verify_step)
        self.assertNotIn('MINISIGN_SECRET_KEY', verify_env)
        self.assertIn('scripts/release-bundle.py --verify-dist', workflow_text.block(verify_step, 'run'))
        self.assertIn('--require-expected-digests', workflow_text.block(verify_step, 'run'))

        restore_step = sign_steps[restore_idx]
        self.assertIn('--require-expected-digests', workflow_text.block(restore_step, 'run'))

        sign_step = sign_steps[sign_idx]
        sign_recipe = workflow_text.block(sign_step, 'run')
        self.assertLess(
            sign_recipe.index('--verify-dist'),
            sign_recipe.index('minisign -S'),
            'Checksum and sign must verify downloaded archives before invoking minisign -S',
        )

        import release_policy
        targets = [row['target'] for row in release_policy.build_matrix(ROOT)['include']]
        tag = 'v1.2.3'
        sha = 'd' * 40

        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            pub, sec = self._minisign_keygen(tmp)
            secret_text = sec.read_text(encoding='utf-8')
            work = tmp / 'work'
            work.mkdir()
            shutil.copytree(ROOT / PREFLIGHT.devrec_records.STATE,
                            work / PREFLIGHT.devrec_records.STATE)
            (work / 'scripts').mkdir()
            for script_name in ('release-bundle.py', 'release-observation.py',
                                'release_policy.py', 'devrec_records.py'):
                shutil.copyfile(ROOT / 'scripts' / script_name, work / 'scripts' / script_name)
            shutil.copytree(ROOT / 'scripts/vendor/devrec', work / 'scripts/vendor/devrec')
            shutil.copyfile(ROOT / 'rust-toolchain.toml', work / 'rust-toolchain.toml')
            (work / 'crates/af/keys').mkdir(parents=True)
            shutil.copyfile(pub, work / 'crates/af/keys/release.pub')
            (work / 'install.sh').write_text('#!/bin/sh\necho ok\n', encoding='utf-8')

            def populate_dist(target_list):
                dist = work / 'dist'
                if dist.exists():
                    shutil.rmtree(dist)
                dist.mkdir()
                digests = {}
                for t in target_list:
                    archive = dist / f'af-{tag}-{t}.tar.gz'
                    archive.write_bytes(f'fixture-archive-{t}\n'.encode('utf-8'))
                    digests[t] = hashlib.sha256(archive.read_bytes()).hexdigest()
                return digests

            digests = populate_dist(targets)
            digests_json = json.dumps(digests, sort_keys=True)
            base_env = {
                **os.environ,
                'AF_DEVREC_TARGET_DIR': str(PREFLIGHT.devrec_records.target_base()),
            }

            # 1. release-bundle.py fails closed on empty/whitespace/null/empty-object digests when required.
            for mode_args in (
                [tag, sha],
                ['--verify-dist', tag, sha],
                ['--compute-digest', tag, sha],
            ):
                for bad_json in ('', '   ', 'null', '{}', '[]'):
                    with self.subTest(mode=mode_args[0], bad_json=bad_json):
                        proc = subprocess.run(
                            [sys.executable, '-I', str(work / 'scripts/release-bundle.py'),
                             *mode_args, '--expected-digests-json', bad_json,
                             '--require-expected-digests'],
                            cwd=work, env=base_env, capture_output=True, text=True,
                        )
                        self.assertNotEqual(proc.returncode, 0)

            # 2. --verify-dist rejects missing archive, extra file, symlink, and attested digest mismatch.
            ok_verify = subprocess.run(
                [sys.executable, '-I', str(work / 'scripts/release-bundle.py'),
                 '--verify-dist', tag, sha, '--expected-digests-json', digests_json,
                 '--require-expected-digests'],
                cwd=work, env=base_env, capture_output=True, text=True,
            )
            self.assertEqual(ok_verify.returncode, 0, ok_verify.stderr)

            (work / 'dist/unexpected.tar.gz').write_bytes(b'extra')
            extra_proc = subprocess.run(
                [sys.executable, '-I', str(work / 'scripts/release-bundle.py'),
                 '--verify-dist', tag, sha],
                cwd=work, env=base_env, capture_output=True, text=True,
            )
            self.assertNotEqual(extra_proc.returncode, 0)
            self.assertIn('inventory differs', extra_proc.stderr)
            (work / 'dist/unexpected.tar.gz').unlink()

            tampered_digests = {**digests, targets[0]: '0' * 64}
            mismatch_proc = subprocess.run(
                [sys.executable, '-I', str(work / 'scripts/release-bundle.py'),
                 '--verify-dist', tag, sha,
                 '--expected-digests-json', json.dumps(tampered_digests),
                 '--require-expected-digests'],
                cwd=work, env=base_env, capture_output=True, text=True,
            )
            self.assertNotEqual(mismatch_proc.returncode, 0)
            self.assertIn('digest differs from attested target', mismatch_proc.stderr)

            # 3. Run the actual `Checksum and sign` shell recipe with a logging minisign wrapper.
            fake_bin = tmp / 'fake-bin'
            fake_bin.mkdir()
            minisign_log = tmp / 'minisign.log'
            real_minisign = shutil.which('minisign')
            wrapper = fake_bin / 'minisign'
            wrapper.write_text(
                '#!/usr/bin/env bash\n'
                'printf "%s\\n" "$*" >> "$MINISIGN_LOG"\n'
                f'exec "{real_minisign}" "$@"\n',
                encoding='utf-8',
            )
            wrapper.chmod(0o755)
            runner_temp = tmp / 'runner-temp'
            runner_temp.mkdir()

            def run_sign_step(reuse_attested, attested_json):
                minisign_log.write_text('', encoding='utf-8')
                (work / 'SHA256SUMS').unlink(missing_ok=True)
                (work / 'SHA256SUMS.minisig').unlink(missing_ok=True)
                (runner_temp / 'minisign.key').unlink(missing_ok=True)
                out_file = tmp / 'sign-output'
                out_file.write_text('', encoding='utf-8')
                env = {
                    **base_env,
                    'PATH': str(fake_bin) + os.pathsep + os.environ['PATH'],
                    'MINISIGN_LOG': str(minisign_log),
                    'RUNNER_TEMP': str(runner_temp),
                    'GITHUB_OUTPUT': str(out_file),
                    'GITHUB_RUN_ID': '777',
                    'MINISIGN_SECRET_KEY': secret_text,
                    'GH_REPO': 'fixture/repo',
                    'RELEASE_TAG': tag,
                    'RELEASE_VERSION': tag[1:],
                    'RELEASE_SHA': sha,
                    'REUSE_ATTESTED': reuse_attested,
                    'ATTESTED_TARGET_DIGESTS': attested_json,
                }
                proc = subprocess.run(
                    ['bash', '-c', sign_recipe], cwd=work, env=env,
                    capture_output=True, text=True,
                )
                return proc, minisign_log.read_text(encoding='utf-8').splitlines(), out_file.read_text(encoding='utf-8')

            # Negative A: reuse_attested=true with empty ATTESTED_TARGET_DIGESTS -> never invokes minisign!
            populate_dist(targets)
            proc, calls, _ = run_sign_step('true', '')
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(calls, [], 'minisign must never be called when ATTESTED_TARGET_DIGESTS is empty')
            self.assertFalse((work / 'SHA256SUMS.minisig').exists())
            self.assertFalse((runner_temp / 'minisign.key').exists())

            # Negative B: reuse_attested=true with mismatched archive digest -> never invokes minisign!
            populate_dist(targets)
            proc, calls, _ = run_sign_step('true', json.dumps(tampered_digests))
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(calls, [], 'minisign must never be called on attested digest mismatch')
            self.assertFalse((work / 'SHA256SUMS.minisig').exists())

            # Negative C: fresh build with missing target archive -> never invokes minisign!
            populate_dist(targets[:-1])
            proc, calls, _ = run_sign_step('false', '')
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(calls, [], 'minisign must never be called on DevRec target inventory mismatch')
            self.assertFalse((work / 'SHA256SUMS.minisig').exists())

            # Positive: reuse_attested=true with valid DevRec archives + matching attested digests -> signs!
            valid_digests = populate_dist(targets)
            proc, calls, outputs = run_sign_step('true', json.dumps(valid_digests))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(any(c.startswith('-S ') for c in calls))
            self.assertTrue((work / 'SHA256SUMS.minisig').exists())
            self.assertIn('bundle_digest=sha256:', outputs)
            self.assertFalse((runner_temp / 'minisign.key').exists())

    def test_ci_afl_path_gating_skips_pin_only_and_unrelated_prs_and_fails_closed(self):
        ci_text = (ROOT / '.github/workflows/ci.yml').read_text(encoding='utf-8')
        ci_jobs = workflow_text.jobs(ci_text)
        self.assertIn('afl-scope', ci_jobs)
        self.assertIn('afl-native-reference-gate', ci_jobs)
        self.assertEqual(workflow_text.key(ci_jobs['afl-native-reference'], 'needs'), 'afl-scope')
        self.assertIn("needs.afl-scope.outputs.run == 'true'",
                      workflow_text.key(ci_jobs['afl-native-reference'], 'if') or '')
        self.assertIn('scripts/afl-reference-scope.py', '\n'.join(ci_jobs['afl-scope']))

        # Summary gate job prevents branch-protection deadlock when afl-native-reference is skipped.
        gate_job = ci_jobs['afl-native-reference-gate']
        self.assertEqual(workflow_text.key(gate_job, 'name'), 'AFL native reference gate')
        self.assertEqual(_job_needs(gate_job), ['afl-scope', 'afl-native-reference'])
        gate_if = _folded_job_if(gate_job) or ''
        self.assertIn('always()', gate_if)
        self.assertIn('!cancelled()', gate_if)
        self.assertIn("!(startsWith(github.head_ref, 'release/') && github.event.pull_request.draft)", gate_if)
        self.assertIn('contents: read', '\n'.join(gate_job))
        self.assertNotIn('contents: write', '\n'.join(gate_job))
        gate_steps = workflow_text.steps(gate_job)
        gate_recipe = workflow_text.block(gate_steps[0], 'run')
        for scope_res, scope_run, scope_reason, afl_res, expect_ok in (
            ('success', 'true', 'afl_paths_changed', 'success', True),
            ('success', 'false', 'pin_only_pr', 'skipped', True),
            ('success', 'false', 'no_afl_paths_changed', 'skipped', True),
            ('success', 'true', 'afl_paths_changed', 'failure', False),
            ('success', 'true', 'afl_paths_changed', 'skipped', False),
            ('success', 'true', 'afl_paths_changed', 'cancelled', False),
            ('failure', '', '', 'skipped', False),
            ('success', '', '', 'skipped', False),
            ('success', 'false', 'no_afl_paths_changed', 'failure', False),
        ):
            with self.subTest(gate_case=(scope_res, scope_run, afl_res)):
                proc = subprocess.run(
                    ['bash', '-c', gate_recipe],
                    env={
                        'PATH': os.environ['PATH'],
                        'SCOPE_RESULT': scope_res,
                        'SCOPE_RUN': scope_run,
                        'SCOPE_REASON': scope_reason,
                        'AFL_RESULT': afl_res,
                    },
                    capture_output=True, text=True,
                )
                if expect_ok:
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                else:
                    self.assertNotEqual(proc.returncode, 0, proc.stdout)

        scope_mod = telemetry_lab.script_module('scripts/afl-reference-scope.py')
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / 'repo'
            repo.mkdir()
            git_env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
            git_env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1')

            def git(*args):
                return subprocess.check_output(
                    ['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', *args],
                    cwd=repo, env=git_env, text=True,
                ).strip()

            git('init', '-q', '-b', 'main')
            (repo / 'README.md').write_text('base\n')
            (repo / '.af').mkdir()
            (repo / '.af/af.lock').write_text('version = 1\n')
            git('add', '.')
            git('commit', '-qm', 'base')
            base = git('rev-parse', 'HEAD')

            def commit_files(branch, files):
                git('switch', '-q', '-C', branch, base)
                for rel, content in files.items():
                    path = repo / rel
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(content)
                git('add', '.')
                git('commit', '-qm', branch)
                return git('rev-parse', 'HEAD')

            # Pin-only PR -> skipped.
            pin_head = commit_files('release/pin-v0.16.0-rc.10', {
                '.af/af.lock': 'version = 1\n# pin\n',
                '.af/release-checksums/v0.16.0-rc.10/SHA256SUMS': 'a' * 64 + '  x.tar.gz\n',
                '.af/release-checksums/v0.16.0-rc.10/SHA256SUMS.minisig': 'sig\n',
            })
            self.assertEqual(
                scope_mod.classify_scope(event_name='pull_request', head_ref='release/pin-v0.16.0-rc.10',
                                         base_sha=base, head_sha=pin_head, repo_root=repo)['run'],
                False,
            )

            # Mixed pin PR (touches non-pin file or unexpected file under .af/release-checksums/) -> runs!
            for mixed_files in (
                {'.af/af.lock': 'version = 1\n# mixed\n', 'README.md': 'mixed edit\n'},
                {'.af/af.lock': 'version = 1\n# bad\n', '.af/release-checksums/evil.sh': 'echo x\n'},
            ):
                mixed_head = commit_files('release/pin-v0.16.0-rc.11', mixed_files)
                mixed = scope_mod.classify_scope(event_name='pull_request', head_ref='release/pin-v0.16.0-rc.11',
                                                 base_sha=base, head_sha=mixed_head, repo_root=repo)
                self.assertTrue(mixed['run'])
                self.assertEqual(mixed['reason'], 'mixed_release_pin_pr')

            # Pin-only PR stays skipped even after main advances with an unrelated AFL change!
            git('switch', '-q', 'main')
            (repo / 'crates/af-connector/src').mkdir(parents=True, exist_ok=True)
            (repo / 'crates/af-connector/src/lib.rs').write_text('// later main change\n')
            git('add', '.')
            git('commit', '-qm', 'main-advanced-afl')
            advanced_main = git('rev-parse', 'HEAD')
            # Simulate GitHub pull_request synthetic merge commit (parents: advanced_main, pin_head).
            git('checkout', '-q', '--detach', advanced_main)
            git('merge', '-q', '--no-ff', '--no-edit', pin_head)
            moved_pin = scope_mod.classify_scope(
                event_name='pull_request', head_ref='release/pin-v0.16.0-rc.10',
                base_sha=advanced_main, head_sha=pin_head, repo_root=repo,
            )
            self.assertFalse(moved_pin['run'])
            self.assertEqual(moved_pin['reason'], 'pin_only_pr')
            git('switch', '-q', '-C', 'main', base)

            # Ordinary unrelated PR -> skipped.
            docs_head = commit_files('feat/docs-only', {'README.md': 'docs\n'})
            self.assertEqual(
                scope_mod.classify_scope(event_name='pull_request', head_ref='feat/docs-only',
                                         base_sha=base, head_sha=docs_head, repo_root=repo)['run'],
                False,
            )

            # Every AFL path (including root Cargo.toml, .cargo/, rust-toolchain, af lang CLI,
            # transitive af-process/af-redact, Cargo.lock, and case variants) triggers qualification.
            for afl_path in (
                'Cargo.toml',
                'Cargo.TOML',
                'Cargo.lock',
                '.cargo/config.toml',
                '.cargo/config',
                '.CARGO/config.toml',
                'rust-toolchain',
                'RUST-TOOLCHAIN',
                'rust-toolchain.toml',
                'crates/af-connector/src/lib.rs',
                'crates/af-extension/src/lib.rs',
                'crates/af-process/src/lib.rs',
                'crates/af-redact/src/lib.rs',
                'crates/afl-core/src/lib.rs',
                'crates/af/src/lang.rs',
                'crates/af/src/lang/simulation.rs',
                'docs/design/afl-v1/spec.md',
                'scripts/issue-sync-ref.py',
                'scripts/test-issue-sync-ref.py',
                'scripts/afl-reference-scope.py',
                '.github/workflows/afl-native-reference.yml',
                '.github/workflows/ci.yml',
            ):
                with self.subTest(afl_path=afl_path):
                    h = commit_files('feat/afl-change', {afl_path: 'changed\n'})
                    res = scope_mod.classify_scope(event_name='pull_request', head_ref='feat/afl-change',
                                                   base_sha=base, head_sha=h, repo_root=repo)
                    self.assertTrue(res['run'])
                    self.assertEqual(res['reason'], 'afl_paths_changed')

            # Release PR -> runs.
            rel_head = commit_files('release/v0.16.0', {'CHANGELOG.md': '## [0.16.0]\n'})
            rel = scope_mod.classify_scope(event_name='pull_request', head_ref='release/v0.16.0',
                                           base_sha=base, head_sha=rel_head, repo_root=repo)
            self.assertTrue(rel['run'])
            self.assertEqual(rel['reason'], 'release_pr')

            # merge_group -> runs unconditionally.
            mg = scope_mod.classify_scope(event_name='merge_group', head_ref='gh-readonly-queue/main/pr-1')
            self.assertTrue(mg['run'])
            self.assertEqual(mg['reason'], 'merge_group')

            # Unexpected event_name -> fail closed (run=True).
            unknown_ev = scope_mod.classify_scope(
                event_name='workflow_dispatch', head_ref='feat/docs-only',
                base_sha=base, head_sha=docs_head, repo_root=repo,
            )
            self.assertTrue(unknown_ev['run'])
            self.assertEqual(unknown_ev['reason'], 'unsupported_event_fail_closed')

            # Missing/invalid diff SHAs -> fail closed (run=True).
            fail_closed = scope_mod.classify_scope(
                event_name='pull_request', head_ref='feat/docs-only',
                base_sha='', head_sha='', repo_root=repo,
            )
            self.assertTrue(fail_closed['run'])
            self.assertEqual(fail_closed['reason'], 'diff_unavailable_fail_closed')

            # Executable file mode on a pin-only path fails closed as mixed_release_pin_pr.
            exec_pin = scope_mod.classify_scope(
                event_name='pull_request', head_ref='release/pin-v0.16.0-rc.10',
                entries=[('100644', '100755', 'M', '.af/af.lock')],
            )
            self.assertTrue(exec_pin['run'])
            self.assertEqual(exec_pin['reason'], 'mixed_release_pin_pr')


class ReleaseManifestContract(unittest.TestCase):
    def test_release_workflow_generates_and_qualifies_immutable_manifest_before_pin(self):
        workflow = (ROOT / '.github/workflows/release.yml').read_text(encoding='utf-8')
        jobs = workflow_text.jobs(workflow)
        self.assertIn('qualify', jobs)
        self.assertLess(workflow.index('\n  publish:\n'), workflow.index('\n  qualify:\n'))
        self.assertLess(workflow.index('\n  qualify:\n'), workflow.index('\n  pin:\n'))

        # Structurally verify job dependency chain: qualify depends on publish, and pin depends on qualify.
        self.assertEqual(workflow_text.key(jobs['qualify'], 'needs'), '[resolve, publish]')
        self.assertEqual(workflow_text.key(jobs['pin'], 'needs'), '[resolve, publish, qualify]')

        publish_text = '\n'.join(jobs['publish'])
        self.assertIn('fetch-depth: 2', publish_text)
        self.assertIn('scripts/release-bundle.py --download-by-id', publish_text)
        self.assertIn('manifest_artifact: ${{ steps.manifest.outputs.manifest_artifact }}', publish_text)
        self.assertIn('bundle_artifact: ${{ steps.manifest.outputs.bundle_artifact }}', publish_text)
        self.assertIn('python3 -I scripts/release-manifest.py build', publish_text)
        self.assertIn('manifest_artifact="release-manifest-${RELEASE_TAG}-${GITHUB_SHA}-${GITHUB_RUN_ATTEMPT}"', publish_text)
        self.assertIn('bundle_artifact="release-qualify-bundle-${RELEASE_TAG}-${GITHUB_SHA}-${GITHUB_RUN_ATTEMPT}"', publish_text)
        self.assertIn('name: ${{ steps.manifest.outputs.manifest_artifact }}', publish_text)
        self.assertIn('name: ${{ steps.manifest.outputs.bundle_artifact }}', publish_text)
        # Manifest generation must happen before Publish uploads any release asset.
        self.assertLess(
            publish_text.index('Generate and verify immutable release manifest'),
            publish_text.index('- name: Publish'),
        )

        qualify_text = '\n'.join(jobs['qualify'])
        self.assertIn('contents: read', qualify_text)
        self.assertNotIn(': write', qualify_text)
        self.assertNotIn('secrets.', qualify_text)
        self.assertNotIn('GH_TOKEN', qualify_text)
        self.assertIn('persist-credentials: false', qualify_text)
        self.assertIn('name: ${{ needs.publish.outputs.manifest_artifact }}', qualify_text)
        self.assertIn('name: ${{ needs.publish.outputs.bundle_artifact }}', qualify_text)
        self.assertIn('python3 -I scripts/release-manifest.py verify', qualify_text)
        self.assertIn('--repo-root .', qualify_text)
        self.assertIn('--assets-dir target/signed-bundle', qualify_text)
        self.assertIn('--dist-dir target/signed-bundle/dist', qualify_text)
        self.assertIn('--inputs-dir target/release-manifest/inputs', qualify_text)
        self.assertIn('--require-signed', qualify_text)

    def test_release_manifest_policy_targets_and_excluded_ga_invariants(self):
        import release_policy
        rm = telemetry_lab.script_module(str(ROOT / 'scripts/release-manifest.py'))
        matrix_targets = sorted(row['target'] for row in release_policy.build_matrix(ROOT)['include'])
        self.assertEqual(
            matrix_targets,
            ['aarch64-apple-darwin', 'aarch64-unknown-linux-musl', 'x86_64-unknown-linux-musl'],
        )
        self.assertEqual(rm.REQUIRED_UPSTREAM_RECEIPTS, ('01', '06', '11', '18', '20', '21'))
        self.assertIn('19', rm.EXCLUDED_GA_IDS)
        self.assertNotIn('19', rm.REQUIRED_UPSTREAM_RECEIPTS)
        self.assertEqual(rm.QUALIFICATION_GATES, ('25', '28', '32'))
        schema = rm.manifest_schema()
        self.assertEqual(schema['title'], 'af.release-manifest/1')
        self.assertNotIn('19', json.dumps(schema))

        docs = (ROOT / 'docs/dev-release.md').read_text(encoding='utf-8')
        self.assertIn('af.release-manifest/1', docs)
        self.assertIn('AFL_REFERENCE_APPROVED_LOCK', docs)


if __name__ == '__main__':
    unittest.main()
