#!/usr/bin/env python3
"""Replay real development gates and local release preparation outside base-check."""
import hashlib
import json
import os
from pathlib import Path
import runpy
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
SCRIPTS = Path(__file__).resolve().parent
ROOT = SCRIPTS.parent
HarnessRecords = runpy.run_path(str(SCRIPTS / 'test-release-contract.py'))['HarnessRecords']
AF_PIN = runpy.run_path(str(SCRIPTS / 'af-pin.py'))
RELEASE_POLICY = AF_PIN['release_policy']
GIT = ['git', '--no-replace-objects', '-c', 'user.name=Fixture',
       '-c', 'user.email=fixture@example.invalid', '-c', 'core.hooksPath=/dev/null']


def adopt_published_pin(checkout, version):
    """Replay pin adoption from publication evidence already in the fixture."""
    sections = RELEASE_POLICY.release_sections((checkout / AF_PIN['CHANGELOG']).read_text())
    if version not in sections:
        raise ValueError(f'no published release section for {version}')
    targets = RELEASE_POLICY.release_targets(sections, version)
    digests = RELEASE_POLICY.PUBLISHED_DIGESTS.get(version)
    if digests is None:
        archives = AF_PIN['release_archives'](version, targets)
        sums = AF_PIN['signed_checksums'](version, archives, AF_PIN['read_evidence'](checkout, version),
                                        AF_PIN['release_key'](checkout))
        digests = {target: sums[name] for name, target in archives.items()}

    lock = checkout / AF_PIN['LOCK']
    before = lock.read_bytes().decode('utf-8')
    if AF_PIN['pin'](before) == (version, digests):
        return
    signed_digests = {target: f'sha256:{digest}' for target, digest in sorted(digests.items())}
    replacements = {
        ('af',): f'[af]\nversion = "{version}"\n\n',
        ('af', 'digests'): '[af.digests]\n' + ''.join(
            f'{target} = "{digest}"\n' for target, digest in signed_digests.items()) + '\n',
    }
    after = ''.join(replacements.get(name, before[start:end])
                    for name, start, end in AF_PIN['table_spans'](before))
    AF_PIN['validate_pin_edit'](before, after, version, signed_digests)
    lock.write_bytes(after.encode('utf-8'))


def source_state(cwd, env):
    state = {}
    git = [*GIT, '--no-optional-locks']
    for name, args in (
        ('head', ['rev-parse', '--verify', 'HEAD']),
        ('tree', ['rev-parse', '--verify', 'HEAD^{tree}']),
    ):
        result = subprocess.run([*git, *args], cwd=cwd, env=env, capture_output=True, text=True)
        state[name] = result.stdout.strip() if result.returncode == 0 else None
    result = subprocess.run([*git, 'status', '--porcelain=v1', '-z', '--no-renames',
                             '--untracked-files=all'], cwd=cwd, env=env, capture_output=True)
    paths = result.stdout.split(b'\0')[:-1]
    state['status'] = ({'count': len(paths), 'sample': [os.fsdecode(path) for path in paths[:5]]}
                       if result.returncode == 0 else None)
    return state


class Acceptance(HarnessRecords):
    def test_release_pin_prerequisite_uses_published_digests(self):
        version, prospective = '0.15.3-rc.4', '0.15.3-rc.5'
        with tempfile.TemporaryDirectory(prefix='devrec-published-pin-') as temporary:
            checkout = Path(temporary)
            lock = checkout / AF_PIN['LOCK']
            lock.parent.mkdir()
            source_lock = (ROOT / AF_PIN['LOCK']).read_bytes()
            lock.write_bytes(source_lock)
            (checkout / AF_PIN['CHANGELOG']).write_text(
                '## [0.15.3-rc.4] - 2026-11-28\n\n## [0.15.3-rc.3] - 2026-11-27\n')
            records = RELEASE_POLICY.devrec_records.STATE
            shutil.copytree(ROOT / records, checkout / records)
            env = {**os.environ, 'AF_PIN_TARGET_BASE': ''}
            command = [sys.executable, '-I', str(SCRIPTS / 'af-pin.py'), '--check-next', prospective]

            # Reproduce the old fixture exactly: the RC4 selector with the RC3 digests.
            adopt_published_pin(checkout, '0.15.3-rc.3')
            lock.write_bytes(lock.read_bytes().replace(b'version = "0.15.3-rc.3"',
                                                       b'version = "0.15.3-rc.4"', 1))
            result = self.run_step(command, checkout, env, 1, None)
            self.assertIn(f'differs from the published digests for {version}', result.stderr)

            adopt_published_pin(checkout, version)
            adopted = lock.read_bytes()
            self.assertEqual(AF_PIN['pin'](adopted.decode('utf-8')),
                             (version, RELEASE_POLICY.PUBLISHED_DIGESTS[version]))
            self.assertEqual(AF_PIN['non_pin_content'](adopted.decode('utf-8')),
                             AF_PIN['non_pin_content'](source_lock.decode('utf-8')))
            self.run_step(command, checkout, env, 0, None)
            adopt_published_pin(checkout, version)
            self.assertEqual(lock.read_bytes(), adopted)
            self.assertEqual((ROOT / AF_PIN['LOCK']).read_bytes(), source_lock)

    def test_release_pin_adoption_authenticates_later_publication(self):
        version = '0.15.3-rc.9'
        targets = ('aarch64-apple-darwin', 'aarch64-unknown-linux-musl', 'x86_64-unknown-linux-musl')
        with tempfile.TemporaryDirectory(prefix='devrec-signed-pin-') as temporary:
            checkout = Path(temporary)
            lock = checkout / AF_PIN['LOCK']
            lock.parent.mkdir()
            shutil.copyfile(ROOT / AF_PIN['LOCK'], lock)
            before = lock.read_bytes()
            (checkout / AF_PIN['CHANGELOG']).write_text(f'## [{version}] - today\n')
            evidence = checkout / AF_PIN['evidence_path'](version)
            evidence.mkdir(parents=True)
            sums = evidence / AF_PIN['CHECKSUM_FILES'][0]
            digest = 'a' * 64
            rows = [f'{digest}  af-v{version}-{target}.tar.gz\n' for target in targets]
            sums.write_text(''.join(rows[:-1]))
            key = checkout / AF_PIN['RELEASE_KEY']
            key.parent.mkdir(parents=True)
            secret = checkout / 'fixture.key'
            ed25519 = AF_PIN['minisign_ed25519_flags']()
            subprocess.run(['minisign', '-G', '-W', *ed25519, '-p', key, '-s', secret],
                           check=True, capture_output=True)
            with self.assertRaisesRegex(ValueError, 'missing or unexpected signed release checksum evidence'):
                adopt_published_pin(checkout, version)
            self.assertEqual(lock.read_bytes(), before)

            def sign():
                subprocess.run(['minisign', '-S', '-q', *ed25519, '-s', secret, '-m', sums,
                                '-x', f'{sums}.minisig', '-t', f'af v{version}'],
                               check=True, capture_output=True)

            sign()
            with self.assertRaisesRegex(ValueError, 'signed complete target inventory differs'):
                adopt_published_pin(checkout, version)
            self.assertEqual(lock.read_bytes(), before)
            sums.write_text(''.join(rows))
            sign()
            adopt_published_pin(checkout, version)
            adopted = lock.read_bytes()
            self.assertEqual(AF_PIN['pin'](adopted.decode('utf-8')), (version, dict.fromkeys(targets, digest)))
            sums.write_bytes(sums.read_bytes().replace(digest.encode(), b'b' * 64))
            with self.assertRaisesRegex(ValueError, 'signature does not verify'):
                adopt_published_pin(checkout, version)
            self.assertEqual(lock.read_bytes(), adopted)

    def run_step(self, argv, cwd, env, status, _timeout):
        # This operator rehearsal leaves deadlines to the commands it runs.
        context = {key: env.get(key, '') for key in ('AF_HARNESS_PR_BASE', 'AF_HARNESS_EXACT_RELEASE')}
        print(f'\n{cwd} {json.dumps(context, sort_keys=True)}\n$ {shlex.join(argv)}'
              f'\nbefore {json.dumps(source_state(cwd, env), sort_keys=True)}', flush=True)
        try:
            result = subprocess.run(argv, cwd=cwd, env=env, capture_output=argv[0] != 'make',
                                    text=True)
        except KeyboardInterrupt:
            print(f'\nafter {json.dumps(source_state(cwd, env), sort_keys=True)}', flush=True)
            raise
        output = (result.stdout or '') + (result.stderr or '')
        if output:
            print(output.rstrip('\n'), flush=True)
        print(f'exit {result.returncode}'
              f'\nafter {json.dumps(source_state(cwd, env), sort_keys=True)}', flush=True)
        self.assertEqual(result.returncode, status, output)
        return result

    def test_source_state_leaves_the_index_untouched(self):
        env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1')
        with tempfile.TemporaryDirectory(prefix='devrec-source-state-') as temporary:
            source = Path(temporary) / 'source'
            checkout = Path(temporary) / 'checkout'

            def git(cwd, *args):
                return subprocess.check_output([*GIT, *args], cwd=cwd, env=env, text=True).strip()

            source.mkdir()
            git(source, 'init', '-q', '-b', 'main')
            for number in range(8):
                (source / f'note-{number}.md').write_text('fixture\n')
            git(source, 'add', '.')
            git(source, 'commit', '-qm', 'notes')
            git(source, 'clone', '-q', '--no-local', '--no-checkout', '--', str(source), str(checkout))
            index = checkout / '.git/index'
            self.assertFalse(index.exists())
            state = source_state(checkout, env)
            self.assertFalse(index.exists())
            self.assertEqual(state['status']['count'], 8)
            self.assertEqual(len(state['status']['sample']), 5)
            git(checkout, 'switch', '--detach', state['head'])
            self.assertEqual(source_state(checkout, env)['status'], {'count': 0, 'sample': []})

    def test_admission_against_pinned_main_base(self):
        from perflab import kernel_guard as guard

        env = {key: value for key, value in os.environ.items() if not key.startswith('GIT_')}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_OPTIONAL_LOCKS='0',
                   AF_HARNESS_PR_BASE='', AF_HARNESS_EXACT_RELEASE='false')
        with tempfile.TemporaryDirectory(prefix='devrec-adoption-') as temporary:
            checkout = Path(temporary) / 'source'

            def git(cwd, *args):
                return self.run_step([*GIT, *args], cwd, env, 0, None).stdout.strip()

            head = git(ROOT, 'rev-parse', 'HEAD')
            self.assertEqual(git(ROOT, 'status', '--porcelain'), '')
            git(ROOT, 'clone', '--no-local', '--', str(ROOT), str(checkout))
            base = '7fe9aafe4347607cc00ad76f41a2e36a29e9079f'
            self.assertEqual(guard.DEVREC_ADOPTION_BASE, base)
            git(checkout, 'merge-base', '--is-ancestor', base, head)
            self.assertEqual(git(checkout, 'rev-parse', f'{base}^{{tree}}'),
                             '461ac16cf9371ec3a2089ca34eacc1e223a5341f')
            self.assertEqual(git(checkout, 'rev-parse', f'{base}:{guard.RELEASE_CONTRACT}'),
                             '5fbc21ab0a570ef0bdb68585b8ed9ba0611209c1')
            git(checkout, 'ls-tree', base, f'{guard.STAGED_DIR}/')
            self.assertEqual(git(checkout, 'ls-tree', base, guard.RELEASE_BINDING), '')
            git(checkout, 'switch', '--detach', base)
            git(checkout, 'merge', '--no-ff', '--no-edit', head)
            self.assertEqual(git(checkout, 'rev-parse', 'HEAD^{tree}'),
                             git(checkout, 'rev-parse', f'{head}^{{tree}}'))
            env['AF_HARNESS_PR_BASE'] = base
            for action in ('--preflight', '--check'):
                self.run_step(['python3', '-I', 'scripts/performance/cli.py', 'harness-digest',
                               action], checkout, env, 0, None)

    def check_feature(self, run, harness, **kwargs):
        run(['make', 'base-check'], timeout=None, **kwargs)

    def after_merge(self, checkout, run, harness):
        from perflab import kernel_guard as guard

        fixtures = runpy.run_path(str(SCRIPTS / 'test-dev-release.py'))
        scratch = checkout.parent
        remote, state, db = (scratch / name for name in ('remote.git', 'release-state', 'github.json'))
        tools = scratch / 'fixture-bin'
        fixtures['write_fixture_executables'](tools)
        # Only the GitHub transport is simulated. Git, Cargo and all source checks are real.
        for tool in tools.iterdir():
            if tool.name != 'gh':
                tool.unlink()
        fixtures['publish_fixture_db'](db, {'remote': str(remote), 'source': str(checkout),
                                             'checks': 'pending'})
        git = GIT
        original = run([*git, 'rev-parse', 'HEAD']).stdout.strip()
        # The fixture represents a repository where the current RC's pin PR has
        # already merged. The release controller still enforces the pin prerequisite.
        version = json.loads((checkout / guard.RELEASE_CONTRACT).read_bytes())['version']
        evidence = AF_PIN['evidence_path'](version)
        if version not in RELEASE_POLICY.PUBLISHED_DIGESTS and not (checkout / evidence).exists():
            sections = RELEASE_POLICY.release_sections((checkout / AF_PIN['CHANGELOG']).read_text())
            targets = RELEASE_POLICY.release_targets(sections, version)
            (checkout / evidence).mkdir(parents=True)
            sums = checkout / evidence / AF_PIN['CHECKSUM_FILES'][0]
            sums.write_text(''.join(f'{hashlib.sha256(name.encode()).hexdigest()}  {name}\n'
                                    for name in AF_PIN['release_archives'](version, targets)))
            key = checkout / AF_PIN['RELEASE_KEY']
            key.parent.mkdir(parents=True, exist_ok=True)
            key.unlink(missing_ok=True)
            secret = scratch / 'fixture-release.key'
            ed25519 = AF_PIN['minisign_ed25519_flags']()
            run(['minisign', '-G', '-W', *ed25519, '-p', str(key), '-s', str(secret)])
            run(['minisign', '-S', '-q', *ed25519, '-s', str(secret), '-m', str(sums),
                 '-x', f'{sums}.minisig', '-t', f'af v{version}'])
            run([*git, 'add', '--', evidence.as_posix(), AF_PIN['RELEASE_KEY'].as_posix()])
        adopt_published_pin(checkout, version)
        if run([*git, 'status', '--porcelain']).stdout:
            run([*git, 'commit', '-am', 'fixture: adopt current RC pin'])
        run([*git, 'init', '--bare', '-b', 'main', str(remote)])
        run([*git, 'push', str(remote), 'HEAD:refs/heads/main'])
        source = run([*git, 'rev-parse', 'HEAD']).stdout.strip()
        env = {**{key: value for key, value in os.environ.items() if not key.startswith('GIT_')},
               'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1',
               'PATH': f'{tools}{os.pathsep}{os.environ["PATH"]}',
               'FAKE_DB': str(db), 'REAL_GIT': fixtures['GIT'],
               'AF_HARNESS_PR_BASE': '', 'AF_HARNESS_EXACT_RELEASE': 'false'}
        exact_source = source_state(checkout, env)
        self.assertEqual(exact_source['head'], source)
        self.assertEqual(exact_source['status'], {'count': 0, 'sample': []})
        for command in ('rc', 'resume'):
            argv = ['./dev', 'release', command, '--step', '--repo', 'o/r', '--remote',
                    str(remote), '--state', str(state), '--source', source, '--format', 'json']
            self.run_step(argv, checkout, env, 0, None)
            self.assertEqual(source_state(checkout, env), exact_source)
            retained = json.loads((state / 'run.json').read_bytes())
            self.assertEqual(retained['receipts']['preparation']['status'], 'complete')
            self.assertEqual(retained['receipts']['validation']['status'], 'complete')
            self.assertEqual(retained['receipts']['checks']['status'], 'waiting')
            if command == 'rc':
                candidate = retained['candidate']
            self.assertEqual(retained['candidate'], candidate)
        self.assertFalse(run([*git, '--git-dir', str(remote), 'tag', '--list']).stdout)
        run([*git, 'fetch', str(remote), retained['plan']['branch']])
        try:
            run([*git, 'merge', '--no-ff', '--no-edit', candidate])
            integrated = run([*git, 'rev-parse', 'HEAD']).stdout.strip()
            tree = run([*git, 'rev-parse', 'HEAD^{tree}']).stdout.strip()
            self.assertEqual(tree, retained['candidate_tree'])
            run([*harness, '--check'])
            run([*harness, '--preflight'], pr_base=source)
            run([*harness, '--preflight'], exact=True)
            run(['python3', '-I', 'scripts/release-contract.py', '--verify-bound'])

            # The authorized preparation command also supports an exact retry
            # before the release commit is made.
            run([*git, 'reset', '--soft', source])
            run([*harness, '--prepare-release', source])
            self.assertEqual(run([*git, 'write-tree']).stdout.strip(), tree)
            run([*git, 'diff', '--exit-code'])
            run([*git, 'reset', '--hard', integrated])
            self.assertFalse(run([*git, 'status', '--porcelain']).stdout)
            print(f'Both feature merge orders produced the same tree and rendered bytes. '
                  f'Validating the integrated release tree {tree} from source {source}.', flush=True)
            run(['make', 'check'], timeout=None)
            self.assertEqual(run([*git, 'rev-parse', 'HEAD']).stdout.strip(), integrated)
            self.assertFalse(run([*git, 'status', '--porcelain']).stdout)

            run([*git, 'reset', '--soft', source])
            pin = checkout / guard.RELEASE_BINDING
            pin.write_text(run([*git, 'show', f'{source}:{guard.RELEASE_BINDING}']).stdout)
            self.assertIn('partially replaced',
                          run([*harness, '--prepare-release', source], status=2).stderr)
            run([*git, 'restore', '--staged', '--worktree', '--source', candidate, '--',
                 guard.RELEASE_BINDING])
            driver = checkout / 'scripts/performance/cli.py'
            driver.write_bytes(driver.read_bytes() + b'\n')
            self.assertIn('differ from the exact release source',
                          run([*harness, '--prepare-release', source], status=2).stderr)
        finally:
            run([*git, 'reset', '--hard', original])


if __name__ == '__main__':
    unittest.main(defaultTest='Acceptance')
