#!/usr/bin/env python3
"""Hermetic fixture tests for per-version release manifest and qualification gates (GA 24)."""
import fcntl
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / 'scripts'
MANIFEST_SCRIPT = SCRIPTS / 'release-manifest.py'
MINISIGN = shutil.which('minisign')
GIT = shutil.which('git')


def load_module(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


RM = load_module('test_rm_mod', MANIFEST_SCRIPT)
AF_PIN = load_module('test_rm_af_pin', SCRIPTS / 'af-pin.py')
RELEASE_CONTRACT = load_module('test_rm_release_contract', SCRIPTS / 'release-contract.py')


def make_tar_gz(path, executable_bytes, extra_files=None):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    with tarfile.open(path, 'w:gz', format=tarfile.USTAR_FORMAT) as bundle:
        info = tarfile.TarInfo(name='af')
        info.size = len(executable_bytes)
        info.mode = 0o755
        info.mtime = 1700000000
        bundle.addfile(info, io.BytesIO(executable_bytes))
        for rel, body in sorted((extra_files or {}).items()):
            entry = tarfile.TarInfo(name=rel)
            entry.size = len(body)
            entry.mode = 0o644
            entry.mtime = 1700000000
            bundle.addfile(entry, io.BytesIO(body))


def sign_sums(secret_key, sums_path, version):
    sig_path = Path(str(sums_path) + '.minisig')
    subprocess.run(
        [MINISIGN, '-S', '-W', '-s', str(secret_key), '-m', str(sums_path),
         '-x', str(sig_path), '-t', f'af v{version}'],
        check=True, capture_output=True, text=True,
    )
    return sig_path


def write_fixture_pin_files(repo_root, targets, secret_key, version):
    evidence = repo_root / f'.af/release-checksums/v{version}'
    evidence.mkdir(parents=True, exist_ok=True)
    sums = evidence / 'SHA256SUMS'
    digests = {}
    lines = []
    for target in targets:
        name = f'af-v{version}-{target}.tar.gz'
        h = hashlib.sha256(f'fixture-archive-{version}-{target}'.encode()).hexdigest()
        digests[target] = h
        lines.append(f'{h}  {name}\n')
    sums.write_text(''.join(lines), encoding='utf-8')
    sign_sums(secret_key, sums, version)
    (repo_root / '.af/af.lock').write_text(
        f'version = 1\n\n[af]\nversion = "{version}"\n\n[af.digests]\n'
        + ''.join(f'{target} = "sha256:{digests[target]}"\n' for target in targets),
        encoding='utf-8',
    )


class ReleaseManifestFixtures(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not MINISIGN or not GIT:
            raise unittest.SkipTest('minisign and git are required for release manifest fixtures')
        cls._template_tmp = tempfile.TemporaryDirectory(prefix='af-rm-template-')
        cls.template_root = Path(cls._template_tmp.name).resolve()
        cls.template_repo = cls.template_root / 'repo'
        cls.template_repo.mkdir()
        cls._build_template_repo(cls.template_repo)

    @classmethod
    def tearDownClass(cls):
        cls._template_tmp.cleanup()

    @classmethod
    def _build_template_repo(cls, repo):
        for rel in (
            'scripts/release_policy.py',
            'scripts/devrec_records.py',
            'scripts/af-pin.py',
            'scripts/release-contract.py',
            'scripts/release-manifest.py',
            'scripts/test-classes.py',
            'scripts/telemetry-overhead.py',
            'rust-toolchain.toml',
        ):
            dst = repo / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / rel, dst)

        for directory in (
            'schemas',
            '.config/devrec',
            'scripts/performance/perflab',
            'scripts/vendor/devrec',
            'fixtures/telemetry-bench',
            'examples/golden-e2e',
        ):
            shutil.copytree(ROOT / directory, repo / directory, copy_function=shutil.copyfile)

        for d in (repo, *repo.rglob('*')):
            if d.is_dir():
                d.chmod(d.stat().st_mode | stat.S_IRWXU)

        cls.targets = sorted(
            row['target'] for row in RM.release_policy.build_matrix(repo)['include']
        )
        cls.secret_key = cls.template_root / 'release.key'
        pub_key = repo / 'crates/af/keys/release.pub'
        pub_key.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [MINISIGN, '-G', '-W', *AF_PIN.minisign_ed25519_flags(MINISIGN),
             '-s', str(cls.secret_key), '-p', str(pub_key)],
            check=True, capture_output=True, text=True,
        )
        pub_text = pub_key.read_text(encoding='utf-8').strip()
        install_src = (ROOT / 'install.sh').read_text(encoding='utf-8')
        patched_install = re.sub(
            r"^RELEASE_PUB='[^']*'$",
            lambda _m: f"RELEASE_PUB='{pub_text}'",
            install_src,
            count=1,
            flags=re.M,
        )
        (repo / 'install.sh').write_text(patched_install, encoding='utf-8')

        archive_note = f"<!-- af-release-targets:v1 {' '.join(cls.targets)} -->"
        (repo / 'Cargo.toml').write_text(
            '[workspace]\nexclude = ["scripts/vendor/devrec"]\n'
            '[workspace.package]\nversion = "0.16.0"\n',
            encoding='utf-8',
        )
        (repo / 'CHANGELOG.md').write_text(
            '# Changelog\n\n## [Unreleased]\n\n'
            f'## [0.16.0] - 2026-12-28\n\n{archive_note}\n',
            encoding='utf-8',
        )
        write_fixture_pin_files(repo, cls.targets, cls.secret_key, '0.16.0')

        env = {
            **os.environ,
            'GIT_CONFIG_GLOBAL': '/dev/null',
            'GIT_CONFIG_NOSYSTEM': '1',
            'GIT_CONFIG_COUNT': '2',
            'GIT_CONFIG_KEY_0': 'maintenance.autoDetach',
            'GIT_CONFIG_VALUE_0': 'false',
            'GIT_CONFIG_KEY_1': 'gc.autoDetach',
            'GIT_CONFIG_VALUE_1': 'false',
        }
        subprocess.run([GIT, 'init', '-q', '-b', 'main', str(repo)], check=True, env=env)
        subprocess.run([GIT, '-C', str(repo), 'config', 'maintenance.auto', 'false'], check=True, env=env)
        subprocess.run([GIT, '-C', str(repo), 'config', 'gc.auto', '0'], check=True, env=env)
        subprocess.run([GIT, '-C', str(repo), 'add', '-A'], check=True, env=env)
        subprocess.run(
            [GIT, '-C', str(repo), '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
             'commit', '-qm', 'baseline 0.16.0'],
            check=True, env=env,
        )
        cls.baseline_sha = subprocess.check_output(
            [GIT, '-C', str(repo), 'rev-parse', 'HEAD'], text=True, env=env
        ).strip()

        # Prepare candidate release 0.16.1-rc.1 on top of baseline_sha.
        cls.version = '0.16.1-rc.1'
        (repo / 'Cargo.toml').write_text(
            '[workspace]\nexclude = ["scripts/vendor/devrec"]\n'
            f'[workspace.package]\nversion = "{cls.version}"\n',
            encoding='utf-8',
        )
        (repo / 'CHANGELOG.md').write_text(
            '# Changelog\n\n## [Unreleased]\n\n'
            f'## [{cls.version}] - 2026-12-29\n\n{archive_note}\n\n'
            f'## [0.16.0] - 2026-12-28\n\n{archive_note}\n',
            encoding='utf-8',
        )
        contract_doc = {
            'schema': 'af.dev-release-contract/2',
            'version': cls.version,
            'source': cls.baseline_sha,
            'capabilities': RELEASE_CONTRACT.capabilities(repo),
        }
        (repo / 'scripts/release-contract.json').write_text(
            json.dumps(contract_doc, indent=2, sort_keys=True) + '\n', encoding='utf-8'
        )
        subprocess.run([GIT, '-C', str(repo), 'add', '-A'], check=True, env=env)
        subprocess.run(
            [GIT, '-C', str(repo), '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid',
             'commit', '-qm', f'release: v{cls.version}'],
            check=True, env=env,
        )
        cls.release_commit_sha = subprocess.check_output(
            [GIT, '-C', str(repo), 'rev-parse', 'HEAD'], text=True, env=env
        ).strip()
        subprocess.run([GIT, '-C', str(repo), 'repack', '-a', '-d', '-q'], check=True, env=env)
        subprocess.run([GIT, '-C', str(repo), 'pack-refs', '--all'], check=True, env=env)

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='af-rm-case-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.repo = self.root / 'repo'
        shutil.copytree(self.template_repo, self.repo, symlinks=True)
        self.state = self.root / 'state'
        self.state.mkdir(mode=0o700)
        self.assets = self.root / 'assets'
        self.dist = self.root / 'dist'
        self.receipts = self.root / 'receipts'
        self.grant = self.root / 'grant.json'
        self.now_utc = '2026-12-29T12:00:00Z'

        self.write_signed_bundle()
        self.write_upstream_receipts()
        self.write_grant()

    def write_signed_bundle(self, *, version=None, source=None, repo_name='o/r',
                            exe_suffix=b'', secret_key=None, comment_version=None):
        version = version or self.version
        source = source or self.release_commit_sha
        secret_key = secret_key or self.secret_key
        comment_version = comment_version or version
        if self.assets.exists():
            shutil.rmtree(self.assets)
        if self.dist.exists():
            shutil.rmtree(self.dist)
        self.assets.mkdir()
        self.dist.mkdir()

        sums_lines = []
        self.exe_digests = {}
        self.archive_digests = {}
        for target in self.targets:
            name = f'af-v{version}-{target}.tar.gz'
            exe = f'#!/bin/sh\necho af {version} {target}\n'.encode() + exe_suffix
            self.exe_digests[target] = 'sha256:' + hashlib.sha256(exe).hexdigest()
            archive_path = self.dist / name
            make_tar_gz(archive_path, exe, {'completions/af.bash': b'# bash\n'})
            h = hashlib.sha256(archive_path.read_bytes()).hexdigest()
            self.archive_digests[target] = 'sha256:' + h
            sums_lines.append(f'{h}  {name}\n')

        prov = {
            'schema': 'af.release-provenance/1',
            'version': version,
            'source': source,
            'repository': repo_name,
            'run_id': '52500000001',
        }
        prov_path = self.dist / 'release-provenance.json'
        prov_bytes = (json.dumps(prov, sort_keys=True) + '\n').encode('utf-8')
        prov_path.write_bytes(prov_bytes)
        prov_h = hashlib.sha256(prov_bytes).hexdigest()
        sums_lines.append(f'{prov_h}  release-provenance.json\n')

        sums_path = self.assets / 'SHA256SUMS'
        sums_path.write_text(''.join(sums_lines), encoding='utf-8')
        sign_sums(secret_key, sums_path, comment_version)
        shutil.copyfile(self.repo / 'install.sh', self.assets / 'install.sh')

    def write_upstream_receipts(self, *, source_sha=None, baseline_sha=None, overrides=None, omit=()):
        source_sha = source_sha or self.baseline_sha
        baseline_sha = baseline_sha or self.baseline_sha
        overrides = overrides or {}
        if self.receipts.exists():
            shutil.rmtree(self.receipts)
        self.receipts.mkdir()
        for ga_id in RM.REQUIRED_UPSTREAM_RECEIPTS:
            if ga_id in omit:
                continue
            ga_dir = self.receipts / f'GA-{ga_id}'
            ga_dir.mkdir()
            doc = {
                'revision': RM.GA_REVISION,
                'id': ga_id,
                'manifest_sha256': None,
                'source_sha': baseline_sha if ga_id == '01' else source_sha,
                'state': 'verified' if ga_id == '01' else 'accepted',
                'verifier': f'independent-verifier-{ga_id}',
                'checks': [f'GA {ga_id} fixture check passed'],
                'blocker': (
                    'Cross-OS native extension qualification remains on HOLD until AFL_REFERENCE_APPROVED_LOCK refresh'
                    if ga_id == '01' else None
                ),
            }
            doc.update(overrides.get(ga_id, {}))
            (ga_dir / 'receipt.json').write_text(json.dumps(doc, indent=2, sort_keys=True) + '\n', encoding='utf-8')

    def write_grant(self, **overrides):
        doc = {
            'schema': RM.GRANT_SCHEMA,
            'grant_id': 'ga-24-fixture-grant-001',
            'approved_by': 'owner-fixture-authority',
            'repository': 'o/r',
            'allowed_version': self.version,
            'allowed_source_sha': self.baseline_sha,
            'spend_limit_usd': 25.0,
            'af_task_tokens_limit': 5000000,
            'signing_authorized': True,
            'expires_utc': '2026-12-31T23:59:59Z',
        }
        doc.update(overrides)
        self.grant.write_text(json.dumps(doc, indent=2, sort_keys=True) + '\n', encoding='utf-8')

    def write_gate_receipt(self, gate_id, manifest_sha256, *, state='verified', source_sha=None, blocker=None):
        path = self.root / f'gate-{gate_id}-receipt.json'
        doc = {
            'revision': RM.GA_REVISION,
            'id': gate_id,
            'manifest_sha256': manifest_sha256,
            'source_sha': source_sha or self.baseline_sha,
            'state': state,
            'verifier': f'independent-qa-{gate_id}',
            'run_url': f'https://example.test/runs/ga-{gate_id}',
            'checks': [f'GA {gate_id} qualification check passed'],
            'blocker': blocker,
        }
        path.write_text(json.dumps(doc, indent=2, sort_keys=True) + '\n', encoding='utf-8')
        return path

    def run_cli(self, *args, ok=True):
        result = subprocess.run(
            [sys.executable, '-I', '-B', str(MANIFEST_SCRIPT), *args],
            cwd=ROOT, capture_output=True, text=True, timeout=60,
        )
        if ok:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, 'expected non-zero exit:\n' + result.stdout)
        return result

    def build_args(self, command='build', **extra):
        args = [
            command,
            '--repo-root', str(self.repo),
            '--repo', extra.get('repo', 'o/r'),
            '--version', extra.get('version', self.version),
            '--source-sha', extra.get('source_sha', self.baseline_sha),
            '--release-commit-sha', extra.get('release_commit_sha', self.release_commit_sha),
            '--assets-dir', str(extra.get('assets_dir', self.assets)),
            '--dist-dir', str(extra.get('dist_dir', self.dist)),
            '--receipts-dir', str(extra.get('receipts_dir', self.receipts)),
            '--baseline-source-sha', extra.get('baseline_source_sha', self.baseline_sha),
            '--grant', str(extra.get('grant', self.grant)),
            '--now-utc', extra.get('now_utc', self.now_utc),
            '--state-dir', str(extra.get('state_dir', self.state)),
            '--require-cut-gate',
            '--run-url', 'https://example.test/actions/runs/52500000001/attempts/1',
            '--pr-url', 'https://example.test/pull/1550',
            '--release-url', f'https://example.test/releases/tag/v{self.version}',
        ]
        if extra.get('pin_mode'):
            args += ['--pin-mode', extra['pin_mode']]
        if extra.get('native_reference_report'):
            args += ['--native-reference-report', str(extra['native_reference_report'])]
        return args

    def test_schemas_are_strict_and_never_require_ga_19(self):
        mschema = json.loads(self.run_cli('schema', 'manifest').stdout)
        qschema = json.loads(self.run_cli('schema', 'qualification').stdout)
        self.assertEqual(mschema['title'], 'af.release-manifest/1')
        self.assertFalse(mschema['additionalProperties'])
        self.assertEqual(
            mschema['properties']['upstream_receipts']['properties']['required_ids']['items']['enum'],
            ['01', '06', '11', '18', '20', '21'],
        )
        self.assertNotIn('19', json.dumps(mschema))
        self.assertEqual(qschema['title'], 'af.release-qualification/1')
        self.assertEqual(sorted(qschema['properties']['gates']['properties']), ['25', '28', '32'])
        self.assertNotIn('19', json.dumps(qschema))

    def test_build_signed_manifest_emits_verified_inputs_for_ga_11_12_25_28_32(self):
        res = self.run_cli(*self.build_args())
        payload = json.loads(res.stdout)
        manifest = payload['manifest']
        self.assertFalse(payload['reused'])
        self.assertEqual(manifest['schema'], 'af.release-manifest/1')
        self.assertEqual(manifest['mode'], 'signed')
        self.assertEqual(manifest['targets'], self.targets)
        self.assertEqual(manifest['signature']['status'], 'verified')
        self.assertEqual(manifest['signature']['trusted_comment'], f'af v{self.version}')
        self.assertTrue(manifest['installer']['embedded_release_key_matches'])
        self.assertEqual(manifest['lock']['pinned_version'], '0.16.0')
        self.assertEqual(manifest['lock']['pin_status'], 'pending_pin_pr')
        self.assertEqual(manifest['upstream_receipts']['status'], 'complete')
        self.assertEqual(manifest['upstream_receipts']['required_ids'], ['01', '06', '11', '18', '20', '21'])
        self.assertNotIn('19', manifest['upstream_receipts']['receipts'])
        self.assertEqual(manifest['authority']['status'], 'granted')
        self.assertTrue(manifest['authority']['signing_authorized'])
        self.assertEqual(manifest['components']['native_reference_lock']['status'], 'stale_hold')
        self.assertFalse(manifest['components']['native_reference_lock']['cross_os_claim_eligible'])

        for target in self.targets:
            self.assertEqual(manifest['artifacts'][target]['archive_sha256'], self.archive_digests[target])
            self.assertEqual(manifest['artifacts'][target]['executable_sha256'], self.exe_digests[target])

        # Verify on-disk manifest, signed bundle, repo pin/installer, and all emitted inputs.
        verify_res = self.run_cli(
            'verify',
            '--manifest', payload['manifest_path'],
            '--repo-root', str(self.repo),
            '--assets-dir', str(self.assets),
            '--dist-dir', str(self.dist),
            '--inputs-dir', payload['inputs_dir'],
            '--require-cut-gate',
        )
        self.assertTrue(json.loads(verify_res.stdout)['valid'])

        inputs_dir = Path(payload['inputs_dir'])
        for target in self.targets:
            checksum_text = (inputs_dir / f'checksums/{target}.sha256').read_text(encoding='utf-8')
            self.assertIn(self.archive_digests[target].removeprefix('sha256:'), checksum_text)
            self.assertIn(self.exe_digests[target].removeprefix('sha256:'), checksum_text)

        lock_input = json.loads((inputs_dir / 'lock/pin-check-input.json').read_text(encoding='utf-8'))
        self.assertEqual(lock_input['manifest_sha256'], manifest['manifest_sha256'])
        self.assertEqual(lock_input['expected_digests'], self.archive_digests)

        ga11 = json.loads((inputs_dir / 'docs/ga-11-github-docs.json').read_text(encoding='utf-8'))
        ga12 = json.loads((inputs_dir / 'docs/ga-12-website-manifest.json').read_text(encoding='utf-8'))
        ga25 = json.loads((inputs_dir / 'qualification/ga-25-local-input.json').read_text(encoding='utf-8'))
        ga28 = json.loads((inputs_dir / 'qualification/ga-28-distributed-input.json').read_text(encoding='utf-8'))
        ga32 = json.loads((inputs_dir / 'qualification/ga-32-replay-input.json').read_text(encoding='utf-8'))
        for doc in (ga11, ga12, ga25, ga28, ga32):
            self.assertEqual(doc['manifest_sha256'], manifest['manifest_sha256'])
        self.assertEqual(ga25['required_upstream_receipts'], ['01', '06', '11', '18', '20', '21'])
        self.assertEqual(ga28['required_upstream_receipts'], ['01', '06', '11', '18', '20', '21'])
        self.assertFalse(ga12['llms_txt_eligible'])  # RC is prerelease; llms.txt requires stable
        self.assertEqual(ga32['expected_digests']['executables'], self.exe_digests)

        # Confirm zero GA 19 reference in structured manifest or qualification inputs.
        self.assertNotIn('19', ga25['required_upstream_receipts'])
        self.assertNotIn('19', ga28['required_upstream_receipts'])
        self.assertNotIn('19', manifest['upstream_receipts']['required_ids'])

    def test_duplicate_request_reuses_candidate_and_completed_receipts_without_second_charge(self):
        first = json.loads(self.run_cli(*self.build_args()).stdout)
        msha = first['manifest']['manifest_sha256']
        r25 = self.write_gate_receipt('25', msha)
        r28 = self.write_gate_receipt('28', msha)
        self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', '25', '--receipt', str(r25))
        self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', '28', '--receipt', str(r28))

        # Re-recording the exact same gate receipt is idempotent.
        dup_gate = json.loads(
            self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', '25', '--receipt', str(r25)).stdout
        )
        self.assertTrue(dup_gate['reused'])

        # Duplicate manifest request reuses exact manifest, zero second charge, preserves 25 & 28.
        second = json.loads(self.run_cli(*self.build_args()).stdout)
        self.assertTrue(second['reused'])
        self.assertEqual(second['invalidated_gates'], [])
        self.assertEqual(second['manifest']['manifest_sha256'], msha)
        qual = second['qualification']
        self.assertEqual(qual['charge_count'], 1)
        self.assertEqual(qual['reuse_count'], 1)
        self.assertEqual(qual['invocation_count'], 2)
        self.assertEqual(qual['gates']['25']['status'], 'complete')
        self.assertEqual(qual['gates']['28']['status'], 'complete')
        self.assertEqual(qual['gates']['32']['status'], 'pending')

    def test_interrupted_run_resumes_only_incomplete_steps_and_refuses_drift(self):
        manifest = RM.build_manifest(
            repo_root=self.repo,
            repository='o/r',
            version=self.version,
            source_sha=self.baseline_sha,
            release_commit_sha=self.release_commit_sha,
            assets_dir=self.assets,
            dist_dir=self.dist,
            receipts_dir=self.receipts,
            baseline_source_sha=self.baseline_sha,
            grant_path=self.grant,
            require_cut_gate=True,
            now_utc=self.now_utc,
            run_urls={
                'release_workflow': 'https://example.test/actions/runs/52500000001/attempts/1',
                'pull_request': 'https://example.test/pull/1550',
                'release_page': f'https://example.test/releases/tag/v{self.version}',
                'qualification_workflow': None,
            },
        )
        with self.assertRaises(KeyboardInterrupt):
            RM.reconcile_qualification_state(
                self.state, manifest, repo_root=self.repo, simulate_interrupt_after='manifest_freeze'
            )
        interrupted = json.loads(self.run_cli('status', '--state-dir', str(self.state)).stdout)
        self.assertEqual(interrupted['status'], 'in_progress')
        self.assertEqual(interrupted['qualification']['steps']['manifest_freeze']['status'], 'complete')
        self.assertEqual(interrupted['qualification']['steps']['emit_inputs']['status'], 'pending')
        self.assertEqual(interrupted['qualification']['charge_count'], 1)

        # Resume completes emit_inputs without allocating a second charge.
        resumed = json.loads(self.run_cli(*self.build_args('resume')).stdout)
        self.assertTrue(resumed['reused'])
        self.assertEqual(resumed['resumed_steps'], ['emit_inputs'])
        self.assertEqual(resumed['qualification']['charge_count'], 1)
        self.assertEqual(resumed['qualification']['steps']['emit_inputs']['status'], 'complete')
        self.assertEqual(resumed['qualification']['status'], 'ready_for_qualification')

        # Changing an input and invoking resume MUST fail closed with manifest_drift.
        example_file = self.repo / 'examples/golden-e2e/01-parallel-research.afl'
        example_file.write_text(example_file.read_text(encoding='utf-8') + '\n// drift\n', encoding='utf-8')
        drifted = self.run_cli(*self.build_args('resume'), ok=False)
        self.assertIn('manifest_drift', drifted.stderr)

    def test_concurrent_active_cut_and_second_version_fail_closed(self):
        # Hold the exclusive repository lease directly, mimicking an active cut.
        lock_path = self.state / 'lock'
        with lock_path.open('a') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            try:
                blocked = self.run_cli(*self.build_args(), ok=False)
                self.assertIn('concurrent_release', blocked.stderr)
            finally:
                fcntl.flock(held, fcntl.LOCK_UN)

        # Freeze version 0.16.1-rc.1, then try allocating 0.16.1-rc.2 in the same state dir.
        self.run_cli(*self.build_args())
        other_ver = '0.16.1-rc.2'
        other_repo = self.root / 'other-repo'
        shutil.copytree(self.repo, other_repo, symlinks=True)
        archive_note = f"<!-- af-release-targets:v1 {' '.join(self.targets)} -->"
        (other_repo / 'Cargo.toml').write_text(
            '[workspace]\nexclude = ["scripts/vendor/devrec"]\n'
            f'[workspace.package]\nversion = "{other_ver}"\n',
            encoding='utf-8',
        )
        (other_repo / 'CHANGELOG.md').write_text(
            '# Changelog\n\n## [Unreleased]\n\n'
            f'## [{other_ver}] - 2026-12-29\n\n{archive_note}\n\n'
            f'## [0.16.0] - 2026-12-28\n\n{archive_note}\n',
            encoding='utf-8',
        )
        (other_repo / 'scripts/release-contract.json').write_text(
            json.dumps({
                'schema': 'af.dev-release-contract/2',
                'version': other_ver,
                'source': self.baseline_sha,
                'capabilities': RELEASE_CONTRACT.capabilities(other_repo),
            }, indent=2, sort_keys=True) + '\n',
            encoding='utf-8',
        )
        self.write_signed_bundle(version=other_ver)
        self.write_grant(allowed_version=other_ver)
        res = self.run_cli(
            'build',
            '--repo-root', str(other_repo),
            '--repo', 'o/r',
            '--version', other_ver,
            '--source-sha', self.baseline_sha,
            '--release-commit-sha', self.release_commit_sha,
            '--assets-dir', str(self.assets),
            '--dist-dir', str(self.dist),
            '--receipts-dir', str(self.receipts),
            '--baseline-source-sha', self.baseline_sha,
            '--grant', str(self.grant),
            '--now-utc', self.now_utc,
            '--state-dir', str(self.state),
            '--require-cut-gate',
            ok=False,
        )
        self.assertIn('version_conflict', res.stderr)
        status = json.loads(self.run_cli('status', '--state-dir', str(self.state)).stdout)
        self.assertEqual(status['manifest']['version'], self.version)

    def test_wrong_archive_and_executable_hashes_fail_closed(self):
        # 1. Corrupt archive bytes without updating signed SHA256SUMS.
        first_archive = self.dist / f'af-v{self.version}-{self.targets[0]}.tar.gz'
        original = first_archive.read_bytes()
        first_archive.write_bytes(original + b'\x00')
        bad_arch = self.run_cli(*self.build_args(), ok=False)
        self.assertIn('archive_hash_mismatch', bad_arch.stderr)
        first_archive.write_bytes(original)

        # 2. Build valid manifest, then swap executable inside archive (re-signed) and verify fails.
        good = json.loads(self.run_cli(*self.build_args()).stdout)
        self.write_signed_bundle(exe_suffix=b'# mutated binary\n')
        bad_exe = self.run_cli(
            'verify',
            '--manifest', good['manifest_path'],
            '--repo-root', str(self.repo),
            '--assets-dir', str(self.assets),
            '--dist-dir', str(self.dist),
            '--require-signed',
            ok=False,
        )
        self.assertIn('executable_hash_mismatch', bad_exe.stderr)

        # 3. Archive missing the `af` executable member fails closed.
        bad_tar = self.root / 'no-af.tar.gz'
        with tarfile.open(bad_tar, 'w:gz') as bundle:
            info = tarfile.TarInfo(name='README.txt')
            info.size = 4
            bundle.addfile(info, io.BytesIO(b'none'))
        with self.assertRaisesRegex(RM.ManifestError, 'invalid_archive_member'):
            RM.inspect_archive(bad_tar, 'no-af.tar.gz')

        # 4. Archive containing symlink `af` or traversal member fails closed.
        sym_tar = self.root / 'sym-af.tar.gz'
        with tarfile.open(sym_tar, 'w:gz') as bundle:
            info = tarfile.TarInfo(name='af')
            info.type = tarfile.SYMTYPE
            info.linkname = '/bin/sh'
            bundle.addfile(info)
        with self.assertRaisesRegex(RM.ManifestError, 'invalid_archive_member'):
            RM.inspect_archive(sym_tar, 'sym-af.tar.gz')

    def test_missing_invalid_wrong_key_and_wrong_comment_signatures_fail_closed(self):
        # 1. Missing signature file.
        sig_path = self.assets / 'SHA256SUMS.minisig'
        sig_bytes = sig_path.read_bytes()
        sig_path.unlink()
        self.assertIn('missing_signature', self.run_cli(*self.build_args(), ok=False).stderr)

        # 2. Corrupted signature bytes.
        sig_path.write_bytes(sig_bytes[:-4] + b'XXXX')
        self.assertIn('invalid_signature', self.run_cli(*self.build_args(), ok=False).stderr)

        # 3. Signed by an unauthorized keypair.
        other_sec = self.root / 'rogue.key'
        other_pub = self.root / 'rogue.pub'
        subprocess.run(
            [MINISIGN, '-G', '-W', *AF_PIN.minisign_ed25519_flags(MINISIGN),
             '-s', str(other_sec), '-p', str(other_pub)],
            check=True, capture_output=True, text=True,
        )
        self.write_signed_bundle(secret_key=other_sec)
        self.assertIn('invalid_signature', self.run_cli(*self.build_args(), ok=False).stderr)

        # 4. Valid signature with wrong trusted version comment.
        self.write_signed_bundle(comment_version='9.9.9')
        self.assertIn('invalid_signature', self.run_cli(*self.build_args(), ok=False).stderr)

        # 5. Wrong provenance repository/source.
        self.write_signed_bundle(repo_name='evil/fork')
        self.assertIn('provenance_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)

    def test_invalid_pin_and_installer_key_drift_fail_closed(self):
        # 1. pin_mode=exact refuses when .af/af.lock still pins 0.16.0.
        self.assertIn('invalid_pin', self.run_cli(*self.build_args(pin_mode='exact'), ok=False).stderr)

        # 2. Drifted digest inside .af/af.lock for current version fails closed.
        lock = self.repo / '.af/af.lock'
        original_lock = lock.read_text(encoding='utf-8')
        lock.write_text(
            f'version = 1\n\n[af]\nversion = "{self.version}"\n\n[af.digests]\n'
            + ''.join(f'{t} = "sha256:{"0" * 64}"\n' for t in self.targets),
            encoding='utf-8',
        )
        self.assertIn('invalid_pin', self.run_cli(*self.build_args(pin_mode='exact'), ok=False).stderr)
        self.assertIn('invalid_pin', self.run_cli(*self.build_args(pin_mode='prospective'), ok=False).stderr)
        lock.write_text(original_lock, encoding='utf-8')

        # 3. Drifted embedded RELEASE_PUB in install.sh fails closed.
        installer = self.repo / 'install.sh'
        original_install = installer.read_text(encoding='utf-8')
        installer.write_text(original_install.replace('RELEASE_PUB=\'', 'RELEASE_PUB=\'tampered\n', 1), encoding='utf-8')
        shutil.copyfile(installer, self.assets / 'install.sh')
        self.assertIn('installer_key_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)
        installer.write_text(original_install, encoding='utf-8')
        shutil.copyfile(installer, self.assets / 'install.sh')

        # 4. Published install.sh differing from repo install.sh fails closed.
        (self.assets / 'install.sh').write_text(original_install + '\n# drift\n', encoding='utf-8')
        self.assertIn('installer_key_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)

    def test_stale_missing_blocked_and_ga_19_receipts_fail_closed(self):
        # 1. Missing required receipt (GA 21).
        self.write_upstream_receipts(omit=('21',))
        self.assertIn('missing_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # 2. Stale source SHA on GA 20.
        self.write_upstream_receipts(overrides={'20': {'source_sha': 'f' * 40}})
        self.assertIn('stale_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # 3. Wrong GA revision on GA 11.
        self.write_upstream_receipts(overrides={'11': {'revision': 'GA-20261229.1'}})
        self.assertIn('stale_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # 4. Unaccepted state on GA 18.
        self.write_upstream_receipts(overrides={'18': {'state': 'pending'}})
        self.assertIn('unaccepted_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # 5. Unresolved blocker on GA 06.
        self.write_upstream_receipts(overrides={'06': {'blocker': 'unreproduced runtime panic'}})
        self.assertIn('blocked_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # 6. Excluded GA 19 receipt supplied -> MUST fail closed!
        self.write_upstream_receipts()
        ga19 = self.receipts / 'GA-19'
        ga19.mkdir()
        (ga19 / 'receipt.json').write_text(json.dumps({
            'revision': RM.GA_REVISION, 'id': '19', 'source_sha': self.baseline_sha,
            'state': 'accepted', 'verifier': 'rogue', 'checks': ['should never be admitted'],
        }), encoding='utf-8')
        self.assertIn('excluded_ga_receipt', self.run_cli(*self.build_args(), ok=False).stderr)
        shutil.rmtree(ga19)

        # 7. Native reference report with cross_os_claim_eligible=False fails closed; True upgrades status.
        bad_ext = self.root / 'bad-ext.json'
        bad_ext.write_text(json.dumps({
            'schema': 'afl/ext-test-report@1',
            'cross_os_claim_eligible': False,
            'closure_digest': 'sha256:' + 'a' * 64,
        }), encoding='utf-8')
        self.assertIn(
            'native_reference_unqualified',
            self.run_cli(*self.build_args(native_reference_report=bad_ext), ok=False).stderr,
        )
        good_ext = self.root / 'good-ext.json'
        good_ext.write_text(json.dumps({
            'schema': 'afl/ext-test-report@1',
            'cross_os_claim_eligible': True,
            'closure_digest': 'sha256:' + 'b' * 64,
            'source_sha': self.release_commit_sha,
        }), encoding='utf-8')
        upgraded = json.loads(self.run_cli(*self.build_args(native_reference_report=good_ext)).stdout)
        self.assertEqual(upgraded['manifest']['components']['native_reference_lock']['status'], 'verified')
        self.assertTrue(upgraded['manifest']['components']['native_reference_lock']['cross_os_claim_eligible'])

    def test_missing_expired_unsigned_and_scoped_grants_fail_closed(self):
        # 1. Missing grant with --require-cut-gate.
        no_grant = [a for a in self.build_args() if a not in ('--grant', str(self.grant))]
        self.assertIn('missing_grant', self.run_cli(*no_grant, ok=False).stderr)

        # 2. Signing not authorized.
        self.write_grant(signing_authorized=False)
        self.assertIn('missing_signing_authority', self.run_cli(*self.build_args(), ok=False).stderr)

        # 3. Expired grant.
        self.write_grant(expires_utc='2026-12-29T11:59:59Z')
        self.assertIn('expired_grant', self.run_cli(*self.build_args(), ok=False).stderr)

        # 4. Wrong allowed_version.
        self.write_grant(allowed_version='0.16.2-rc.1')
        self.assertIn('grant_scope_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)

        # 5. Grant trying to authorize excluded GA 19.
        self.write_grant(allowed_ga_ids=['19'])
        self.assertIn('excluded_ga_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

    def test_manifest_change_invalidates_prior_gates_25_28_32_and_blocks_stale_replay(self):
        first = json.loads(self.run_cli(*self.build_args()).stdout)
        m1 = first['manifest']['manifest_sha256']
        for gate_id in ('25', '28', '32'):
            rec = self.write_gate_receipt(gate_id, m1)
            self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', gate_id, '--receipt', str(rec))

        # Excluded gate 19 refused on record-gate.
        rec19 = self.write_gate_receipt('19', m1)
        self.assertIn(
            'excluded_ga_receipt',
            self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', '19', '--receipt', str(rec19), ok=False).stderr,
        )

        status_q = json.loads(self.run_cli('status', '--state-dir', str(self.state)).stdout)
        self.assertEqual(status_q['status'], 'qualified')

        # Mutate one bundled example -> new manifest_sha256 -> invalidates 25, 28, 32!
        example = self.repo / 'examples/golden-e2e/04-pr-review-gate.afl'
        example.write_text(example.read_text(encoding='utf-8') + '\n// updated example\n', encoding='utf-8')
        second = json.loads(self.run_cli(*self.build_args()).stdout)
        m2 = second['manifest']['manifest_sha256']
        self.assertNotEqual(m1, m2)
        self.assertFalse(second['reused'])
        self.assertEqual(second['superseded_manifest_sha256'], m1)
        self.assertEqual(second['invalidated_gates'], ['25', '28', '32'])
        qual = second['qualification']
        self.assertEqual(qual['charge_count'], 2)
        for gate_id in ('25', '28', '32'):
            self.assertEqual(qual['gates'][gate_id]['status'], 'invalidated')
            self.assertIn(m1, qual['gates'][gate_id]['invalidated_reason'])
            self.assertIn(m2, qual['gates'][gate_id]['invalidated_reason'])

        # Old archived manifest is preserved in history/.
        old_archive = self.state / 'manifest/history' / f'{self.version}-{m1.removeprefix("sha256:")}.json'
        self.assertTrue(old_archive.is_file())

        # Replaying a GA 25 receipt bound to M1 against M2 MUST fail closed!
        stale25 = self.write_gate_receipt('25', m1)
        stale_res = self.run_cli(
            'record-gate', '--state-dir', str(self.state), '--gate', '25', '--receipt', str(stale25), ok=False
        )
        self.assertIn('stale_qualification_receipt', stale_res.stderr)

        # Fresh receipts bound to M2 qualify cleanly.
        for gate_id in ('25', '28', '32'):
            fresh = self.write_gate_receipt(gate_id, m2)
            self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', gate_id, '--receipt', str(fresh))
        final_status = json.loads(self.run_cli('status', '--state-dir', str(self.state)).stdout)
        self.assertEqual(final_status['status'], 'qualified')

    def test_provisional_rehearsal_and_tampered_artifact_or_input_fail_closed(self):
        prov_state = self.root / 'prov-state'
        prov_state.mkdir(mode=0o700)
        res = self.run_cli(
            'build',
            '--repo-root', str(self.repo),
            '--repo', 'o/r',
            '--version', self.version,
            '--source-sha', self.baseline_sha,
            '--release-commit-sha', self.release_commit_sha,
            '--provisional',
            '--provisional-reason', 'pre-signing fixture rehearsal',
            '--state-dir', str(prov_state),
        )
        payload = json.loads(res.stdout)
        self.assertEqual(payload['manifest']['mode'], 'provisional')
        self.assertEqual(payload['manifest']['signature']['status'], 'provisional_unsigned')
        self.assertFalse((Path(payload['inputs_dir']) / 'qualification/ga-32-replay-input.json').exists())

        # Provisional manifest refuses --require-signed verify and GA 32 final replay gate.
        self.assertIn(
            'unsigned_candidate',
            self.run_cli('verify', '--manifest', payload['manifest_path'], '--require-signed', ok=False).stderr,
        )
        r32 = self.write_gate_receipt('32', payload['manifest']['manifest_sha256'])
        self.assertIn(
            'unsigned_candidate',
            self.run_cli('record-gate', '--state-dir', str(prov_state), '--gate', '32', '--receipt', str(r32), ok=False).stderr,
        )

        # Signed manifest tampered on disk OR emitted input tampered on disk fails closed.
        signed = json.loads(self.run_cli(*self.build_args()).stdout)
        emitted_site = Path(signed['inputs_dir']) / 'docs/ga-12-website-manifest.json'
        emitted_site.write_text(emitted_site.read_text(encoding='utf-8') + '\n', encoding='utf-8')
        self.assertIn(
            'manifest_drift',
            self.run_cli(
                'verify', '--manifest', signed['manifest_path'], '--inputs-dir', signed['inputs_dir'], ok=False
            ).stderr,
        )
        mpath = Path(signed['manifest_path'])
        tampered = json.loads(mpath.read_text(encoding='utf-8'))
        tampered['profile'] = 'full'
        mpath.write_text(json.dumps(tampered), encoding='utf-8')
        self.assertIn('invalid_manifest', self.run_cli('verify', '--manifest', str(mpath), ok=False).stderr)

    def _rehash_manifest(self, manifest_dict, name='rehashed.json'):
        doc = json.loads(json.dumps(manifest_dict))
        doc['manifest_sha256'] = RM.compute_manifest_sha256(doc)
        path = self.root / name
        path.write_text(json.dumps(doc, indent=2, sort_keys=True) + '\n', encoding='utf-8')
        return path

    def test_tampered_rehashed_manifest_fails_closed_on_schema_types_receipts_and_poison(self):
        built = json.loads(self.run_cli(*self.build_args()).stdout)
        base = built['manifest']

        # B1: bool-as-int in authority limits refused even when manifest_sha256 is recomputed.
        b1 = json.loads(json.dumps(base))
        b1['authority']['af_task_tokens_limit'] = True
        b1['authority']['spend_limit_usd'] = False
        b1_path = self._rehash_manifest(b1, 'b1.json')
        self.assertIn('missing_grant', self.run_cli('verify', '--manifest', str(b1_path), '--require-cut-gate', ok=False).stderr)

        # B2: negative spend / string token limit refused.
        b2a = json.loads(json.dumps(base))
        b2a['authority']['spend_limit_usd'] = -999999
        self.assertIn(
            'missing_grant',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b2a, 'b2a.json')), '--require-cut-gate', ok=False).stderr,
        )
        b2b = json.loads(json.dumps(base))
        b2b['authority']['af_task_tokens_limit'] = 'unlimited'
        self.assertIn(
            'missing_grant',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b2b, 'b2b.json')), '--require-cut-gate', ok=False).stderr,
        )

        # B3: poisoned upstream_receipts.receipts entry values (GA 19, failed state, stale SHA, bool count).
        b3_ga19 = json.loads(json.dumps(base))
        b3_ga19['upstream_receipts']['receipts']['21'] = {
            'id': '19', 'revision': 'WRONG', 'state': 'failed',
            'source_sha': '0' * 40, 'manifest_sha256': None,
            'receipt_sha256': 'not-a-digest', 'verifier': '', 'checks_count': True,
        }
        self.assertIn(
            'excluded_ga_receipt',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b3_ga19, 'b3-19.json')), '--require-cut-gate', ok=False).stderr,
        )
        b3_mismatch = json.loads(json.dumps(base))
        b3_mismatch['upstream_receipts']['receipts']['21']['id'] = '20'
        self.assertIn(
            'invalid_manifest',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b3_mismatch, 'b3-id.json')), '--require-cut-gate', ok=False).stderr,
        )
        b3_failed = json.loads(json.dumps(base))
        b3_failed['upstream_receipts']['receipts']['21']['state'] = 'failed'
        self.assertIn(
            'unaccepted_upstream_receipt',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b3_failed, 'b3-state.json')), '--require-cut-gate', ok=False).stderr,
        )
        b3_stale = json.loads(json.dumps(base))
        b3_stale['upstream_receipts']['receipts']['21']['source_sha'] = '0' * 40
        self.assertIn(
            'stale_upstream_receipt',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b3_stale, 'b3-sha.json')), '--require-cut-gate', ok=False).stderr,
        )
        b3_count = json.loads(json.dumps(base))
        b3_count['upstream_receipts']['receipts']['21']['checks_count'] = True
        self.assertIn(
            'invalid_manifest',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b3_count, 'b3-cnt.json')), '--require-cut-gate', ok=False).stderr,
        )

        # B4: invalid profile, controller_run_identity, components.native_reference_lock, validation, run_urls, release_contract.
        for label, mutator, expected_err in (
            ('profile', lambda d: d.__setitem__('profile', 'INVALID_PROFILE'), 'invalid_manifest'),
            ('ctrl-id', lambda d: d.__setitem__('controller_run_identity', 'not-a-sha64'), 'invalid_manifest'),
            ('nrl-forged-verified', lambda d: d['components'].__setitem__('native_reference_lock', {
                'status': 'verified', 'cross_os_claim_eligible': True,
                'lock_sha256': None, 'report_sha256': None, 'note': 'forged',
            }), 'native_reference_unqualified'),
            ('nrl-stale-true', lambda d: d['components']['native_reference_lock'].__setitem__('cross_os_claim_eligible', True), 'native_reference_unqualified'),
            ('validation', lambda d: d.__setitem__('validation', 'corrupted'), 'invalid_manifest'),
            ('run-urls-key', lambda d: d['run_urls'].__setitem__('leak', 'https://example.test/x'), 'invalid_manifest'),
            ('rc-source', lambda d: d['components']['release_contract'].__setitem__('source', '0' * 40), 'stale_release_contract'),
        ):
            mutated = json.loads(json.dumps(base))
            mutator(mutated)
            res = self.run_cli(
                'verify', '--manifest', str(self._rehash_manifest(mutated, f'b4-{label}.json')),
                '--require-cut-gate', ok=False,
            )
            self.assertIn(expected_err, res.stderr, f'case {label}: {res.stderr}')

        # B5: invalid calendar date refused; expired grant refused under --now-utc.
        b5 = json.loads(json.dumps(base))
        b5['authority']['expires_utc'] = '2026-99-99T99:99:99Z'
        self.assertIn(
            'invalid_timestamp',
            self.run_cli('verify', '--manifest', str(self._rehash_manifest(b5, 'b5.json')), '--require-cut-gate', ok=False).stderr,
        )
        expired_verify = self.run_cli(
            'verify', '--manifest', built['manifest_path'], '--require-cut-gate',
            '--now-utc', '2027-01-01T00:00:00Z', ok=False,
        )
        self.assertIn('expired_grant', expired_verify.stderr)

        # B11: null required_ids fails cleanly with ManifestError (no uncaught TypeError traceback).
        b11 = json.loads(json.dumps(base))
        b11['upstream_receipts']['required_ids'] = None
        b11_res = self.run_cli(
            'verify', '--manifest', str(self._rehash_manifest(b11, 'b11.json')),
            '--require-cut-gate', ok=False,
        )
        self.assertIn('invalid_manifest', b11_res.stderr)
        self.assertNotIn('Traceback', b11_res.stderr)
        self.assertNotIn('TypeError', b11_res.stderr)

        # B12: credential-bearing URLs and local host paths refused at both build and verify time.
        for bad_url in (
            'https://x-access-token:tok123@github.com/o/r/actions/runs/1',
            '/Users/private-dev/secrets/pr.txt',
            'file:///home/dev/manifest.json',
        ):
            b12 = json.loads(json.dumps(base))
            b12['run_urls']['pull_request'] = bad_url
            res_verify = self.run_cli(
                'verify', '--manifest', str(self._rehash_manifest(b12, 'b12.json')),
                '--require-cut-gate', ok=False,
            )
            self.assertRegex(res_verify.stderr, r'unredacted_secret_or_path|invalid_manifest')
            bad_build_args = [
                bad_url if arg == 'https://example.test/pull/1550' else arg
                for arg in self.build_args()
            ]
            res_build = self.run_cli(*bad_build_args, ok=False)
            self.assertRegex(res_build.stderr, r'unredacted_secret_or_path|invalid_manifest')

    def test_verify_assets_without_repo_root_and_repo_component_drift_fail_closed(self):
        built = json.loads(self.run_cli(*self.build_args()).stdout)
        manifest_path = built['manifest_path']
        base = built['manifest']
        empty_dir = self.root / 'empty-assets'
        empty_dir.mkdir()
        pub_key = self.repo / 'crates/af/keys/release.pub'

        # B6: passing --assets-dir/--dist-dir WITHOUT --repo-root or --release-pub MUST fail closed.
        no_pub = self.run_cli(
            'verify', '--manifest', manifest_path,
            '--assets-dir', str(empty_dir), '--dist-dir', str(empty_dir),
            '--require-signed', '--require-cut-gate', ok=False,
        )
        self.assertIn('missing_input', no_pub.stderr)

        # B6 with --release-pub against empty dir fails closed on missing signature; real bundle passes.
        missing_sig = self.run_cli(
            'verify', '--manifest', manifest_path,
            '--assets-dir', str(empty_dir), '--dist-dir', str(empty_dir),
            '--release-pub', str(pub_key), '--require-signed', '--require-cut-gate', ok=False,
        )
        self.assertIn('missing_signature', missing_sig.stderr)

        standalone_ok = self.run_cli(
            'verify', '--manifest', manifest_path,
            '--assets-dir', str(self.assets), '--dist-dir', str(self.dist),
            '--release-pub', str(pub_key), '--require-signed', '--require-cut-gate',
        )
        self.assertTrue(json.loads(standalone_ok.stdout)['valid'])

        # Standalone verification also catches tampered assets/install.sh.
        orig_asset_install = (self.assets / 'install.sh').read_text(encoding='utf-8')
        (self.assets / 'install.sh').write_text(orig_asset_install + '\n# tampered\n', encoding='utf-8')
        bad_inst = self.run_cli(
            'verify', '--manifest', manifest_path,
            '--assets-dir', str(self.assets), '--dist-dir', str(self.dist),
            '--release-pub', str(pub_key), '--require-signed', ok=False,
        )
        self.assertIn('installer_key_mismatch', bad_inst.stderr)
        (self.assets / 'install.sh').write_text(orig_asset_install, encoding='utf-8')

        # B9: verify --repo-root detects forged components even when manifest_sha256 is rehashed.
        for label, field, subkey in (
            ('schemas', 'schemas', 'sha256'),
            ('examples', 'examples', 'sha256'),
            ('policy', 'policy', 'sha256'),
            ('tests-catalog', 'tests', 'catalog_sha256'),
        ):
            forged = json.loads(json.dumps(base))
            forged['components'][field][subkey] = 'sha256:' + ('0' * 64)
            forged_path = self._rehash_manifest(forged, f'b9-{label}.json')
            res = self.run_cli(
                'verify', '--manifest', str(forged_path),
                '--repo-root', str(self.repo), '--require-signed', ok=False,
            )
            self.assertIn('component_drift', res.stderr, f'case {label}: {res.stderr}')

    def test_grant_ga24_scope_dict_check_failures_and_uppercase_verified_receipts(self):
        # B7: grant with allowed_ga_ids excluding 24 fails closed; including 24 succeeds.
        self.write_grant(allowed_ga_ids=['25'])
        self.assertIn('grant_scope_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)
        self.write_grant(allowed_ga_ids=[])
        self.assertIn('grant_scope_mismatch', self.run_cli(*self.build_args(), ok=False).stderr)
        self.write_grant(allowed_ga_ids=['24', '25', '28', '32'])
        self.run_cli(*self.build_args())

        # B8a: dict check entries with failing/blocked/missing statuses fail closed in upstream receipts.
        for bad_checks in (
            [{'name': 'critical', 'status': 'FAIL'}],
            [{'name': 'secondary', 'result': 'BLOCKED'}],
            [{'name': 'missing-status'}],
            [''],
        ):
            self.write_upstream_receipts(overrides={'21': {'checks': bad_checks}})
            self.assertIn('unaccepted_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        # B8b: real workspace uppercase VERIFIED / ACCEPTED states & passing dict checks succeed,
        # while LOCALLY_VERIFIED / HOLD / CHANGES_REQUESTED fail closed.
        for bad_state in ('LOCALLY_VERIFIED', 'locally_verified', 'HOLD', 'CHANGES_REQUESTED', 'BLOCKED'):
            self.write_upstream_receipts(overrides={'18': {'state': bad_state}})
            self.assertIn('unaccepted_upstream_receipt', self.run_cli(*self.build_args(), ok=False).stderr)

        self.write_upstream_receipts(overrides={
            '01': {'state': 'VERIFIED', 'checks': [{'name': 'pin-audit', 'status': 'PASS'}]},
            '21': {'state': 'ACCEPTED', 'checks': [{'name': 'docs-gate', 'result': 'OK'}]},
        })
        built = json.loads(self.run_cli(*self.build_args()).stdout)
        self.assertEqual(built['manifest']['upstream_receipts']['receipts']['01']['state'], 'verified')
        self.assertEqual(built['manifest']['upstream_receipts']['receipts']['21']['state'], 'accepted')

        # Same rules enforced on record-gate (GA 25/28/32): reject FAIL dicts, LOCALLY_VERIFIED, blank verifier;
        # accept uppercase VERIFIED + passing dict checks.
        msha = built['manifest']['manifest_sha256']
        bad_gate = self.root / 'gate-25-bad.json'
        for override, expected in (
            ({'checks': [{'name': 'smoke', 'status': 'FAIL'}]}, 'unaccepted_qualification_receipt'),
            ({'state': 'LOCALLY_VERIFIED'}, 'unaccepted_qualification_receipt'),
            ({'verifier': '   '}, 'unaccepted_qualification_receipt'),
            ({'run_url': 'https://user:pass@example.test/run/1'}, 'unredacted_secret_or_path'),
        ):
            doc = {
                'revision': RM.GA_REVISION, 'id': '25', 'manifest_sha256': msha,
                'source_sha': self.baseline_sha, 'state': 'VERIFIED',
                'verifier': 'independent-qa-25', 'run_url': 'https://example.test/runs/25',
                'checks': [{'name': 'smoke', 'status': 'PASS'}], 'blocker': None,
            }
            doc.update(override)
            bad_gate.write_text(json.dumps(doc), encoding='utf-8')
            res = self.run_cli(
                'record-gate', '--state-dir', str(self.state), '--gate', '25', '--receipt', str(bad_gate), ok=False
            )
            self.assertIn(expected, res.stderr)

        good_gate = self.root / 'gate-25-upper.json'
        good_gate.write_text(json.dumps({
            'revision': RM.GA_REVISION, 'id': '25', 'manifest_sha256': msha,
            'source_sha': self.baseline_sha, 'state': 'VERIFIED',
            'verifier': 'independent-qa-25', 'run_url': 'https://example.test/runs/25',
            'checks': [{'name': 'smoke', 'status': 'PASS'}], 'blocker': None,
        }), encoding='utf-8')
        recorded = json.loads(
            self.run_cli('record-gate', '--state-dir', str(self.state), '--gate', '25', '--receipt', str(good_gate)).stdout
        )
        self.assertEqual(recorded['qualification']['gates']['25']['status'], 'complete')


if __name__ == '__main__':
    unittest.main()
