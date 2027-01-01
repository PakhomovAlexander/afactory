#!/usr/bin/env python3
"""Replay independent AF DevRec changes with the installed, pinned CLI."""
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import devrec_records as records
import release_policy


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


classes = load('test-classes')
inventory = load('contract-inventory')
POLICY_RECORDS = ('release-target', 'release-validation', 'release-pr-workflow', 'release-pr-input')
VALIDATION_FILES = release_policy.REQUIRED_VALIDATION_INPUTS - {release_policy.CATALOG_IDENTITY}


def fragment(id_, family, key, value, **fields):
    return {'schema_version': 1, 'id': id_, 'title': id_, 'kind': 'docs',
            'metadata': {'family': family, 'key': key}, 'body': json.dumps(value), **fields}


def write(root, declaration):
    path = root / records.RECORDS / (declaration['id'] + '.json')
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(records.json_bytes(declaration))


def run_fixture_build(args, root, env, timeout):
    # The Linux gate owner tracks descendants that enter their own process
    # group. Keep the build in the gate's group on other platforms.
    if sys.platform != 'linux':
        return subprocess.run(args, cwd=root, env=env, capture_output=True, timeout=timeout)
    # Cargo can pipe compiler output through private pipes. Use a separate
    # inherited writer to account for its descendants as well as the leader.
    # Capture output in files so waiting for EOF cannot block a writing child.
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        reader, writer = os.pipe()
        try:
            try:
                child = subprocess.Popen(args, cwd=root, env=env, stdout=stdout, stderr=stderr,
                                         process_group=0, pass_fds=(writer,))
            finally:
                os.close(writer)
            with child:
                deadline = time.monotonic() + timeout
                try:
                    # Keep the leader unreaped until EOF so its PID still identifies the group
                    # if the drain times out after Cargo itself has exited.
                    if not select.select([reader], [], [], timeout)[0] or os.read(reader, 1):
                        raise subprocess.TimeoutExpired(args, timeout)
                    child.wait(timeout=max(0, deadline - time.monotonic()))
                except BaseException as error:
                    try:
                        os.killpg(child.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    if not select.select([reader], [], [], 5)[0] or os.read(reader, 1):
                        raise RuntimeError('Cargo fixture descendants did not close the lifetime pipe')
                    if isinstance(error, subprocess.TimeoutExpired):
                        stdout.seek(0)
                        stderr.seek(0)
                        error.output = stdout.read()
                        error.stderr = stderr.read()
                    raise
            stdout.seek(0)
            stderr.seek(0)
            return subprocess.CompletedProcess(args, child.returncode, stdout.read(), stderr.read())
        finally:
            os.close(reader)


class Bootstrap(unittest.TestCase):
    def test_sealed_checkouts_share_verified_host_build_with_restricted_nextest_path(self):
        with tempfile.TemporaryDirectory(prefix='af-devrec-bootstrap-') as temporary:
            base = Path(temporary).resolve()
            roots = [base / 'first checkout', base / 'second checkout']
            for root in roots:
                scripts = root / 'scripts'
                shutil.copytree(records.VENDOR, scripts / 'vendor/devrec')
                shutil.copyfile(ROOT / 'scripts/devrec_records.py', scripts / 'devrec_records.py')
                shutil.copyfile(ROOT / 'rust-toolchain.toml', root / 'rust-toolchain.toml')
                (root / 'Cargo.toml').write_text('deliberately invalid workspace manifest')
                write(root, fragment('test-record', 'tests-exact', 'af::it a::new', 'uix'))
                directories = [path for path in root.rglob('*') if path.is_dir()] + [root]
                for path in root.rglob('*'):
                    if path.is_file():
                        path.chmod(0o444)
                for path in directories:
                    path.chmod(0o555)

            tools = base / 'bin'
            tools.mkdir()
            fake = tools / 'cargo'
            real = shutil.which(os.environ.get('CARGO', 'cargo'))
            self.assertIsNotNone(real)
            target = base / 'target'
            env = dict(os.environ, CARGO=real, AF_DEVREC_TARGET_DIR=str(target),
                       CARGO_BUILD_TARGET='not-a-real-target',
                       PATH=str(tools) + os.pathsep + os.environ['PATH'])
            # A successful stub still cannot authorize use of a cached binary.
            fake.write_text(f'#!{sys.executable}\nimport subprocess, sys\n'
                            f'if sys.argv[1:] == ["-vV"]:\n'
                            f'    sys.exit(subprocess.call([{real!r}, "-vV"]))\n')
            fake.chmod(0o755)

            def start(root, environment):
                return subprocess.Popen([sys.executable, '-I', str(root / 'scripts/devrec_records.py')],
                                        env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

            try:
                with start(roots[0], env) as first, start(roots[1], env) as second:
                    binaries = []
                    for child in (first, second):
                        output, error = child.communicate(timeout=300)
                        self.assertEqual(child.returncode, 0, error)
                        binaries.append(output.strip())
                self.assertEqual(*binaries)
                for root in roots:
                    result = subprocess.check_output([binaries[0], '--root', str(root / '.config/devrec'), 'check'])
                    self.assertEqual(json.loads(result), {'schema': 'devrec/check@1', 'records': 1})
                self.assertFalse(any(path.is_symlink() for path in target.rglob('*')))
                with start(roots[0], dict(env, CARGO=str(fake))) as child:
                    _, error = child.communicate(timeout=30)
                    self.assertNotEqual(child.returncode, 0)
                    self.assertIn('Cargo did not build the pinned DevRec host executable', error)
            finally:
                for root in roots:
                    for path in [root, *(path for path in root.rglob('*') if path.is_dir())]:
                        path.chmod(0o755)


class PublicCli(unittest.TestCase):
    @unittest.skipUnless(sys.platform == 'linux', 'Linux gate ownership tracks nested groups')
    def test_timed_out_build_stops_compiler_before_cleanup(self):
        with tempfile.TemporaryDirectory(prefix='af-revised-help-timeout-') as temporary:
            root = Path(temporary)
            compiler = (
                'import fcntl, pathlib, time\n'
                'with open("compiler.lock", "w") as lock:\n'
                '    fcntl.flock(lock, fcntl.LOCK_EX)\n'
                '    pathlib.Path("compiler-started").touch()\n'
                '    time.sleep(60)\n'
            )
            cargo = (
                'import subprocess, sys, time\n'
                'subprocess.Popen([sys.executable, "-c", sys.argv[1]], '
                'stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, close_fds=False)\n'
                'print("fake cargo output", flush=True)\n'
                'time.sleep(float(sys.argv[2]))\n'
            )
            for delay in ('0', '60'):
                with self.subTest(cargo_exit_delay=delay):
                    marker = root / 'compiler-started'
                    marker.unlink(missing_ok=True)
                    with self.assertRaises(subprocess.TimeoutExpired) as timeout:
                        run_fixture_build([sys.executable, '-c', cargo, compiler, delay], root,
                                          os.environ, timeout=2)
                    self.assertEqual(timeout.exception.output, b'fake cargo output\n')
                    self.assertTrue(marker.is_file())
                    with (root / 'compiler.lock').open('r+') as lock:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)

    @mock.patch.dict(os.environ, {'CARGO_NET_OFFLINE': 'true'})
    def test_help_tracks_revised_shipped_schemas_in_rebuilt_af(self):
        with tempfile.TemporaryDirectory(prefix='af-revised-help-',
                                         dir=os.environ.get('AF_CHECK_SCRATCH')) as temporary:
            scratch = Path(temporary).resolve()
            root = scratch / 'source'
            # The Task gate may mount the source read-only. Copy the inputs without
            # inheriting directory permissions or the parent Cargo target and lock.
            excluded = {'.git', '.agents', '.aws', '.codex', '.scratch', 'target'}
            shutil.copytree(ROOT, root, symlinks=True,
                            ignore=lambda directory, names: excluded & set(names)
                            if Path(directory) == ROOT else (),
                            copy_function=shutil.copyfile)
            for directory, _, _ in os.walk(root):
                path = Path(directory)
                path.chmod(path.stat().st_mode | stat.S_IWUSR)

            repository = root / '.config/devrec'
            declarations = records.project(root, ['shipped-schema'])['shipped-schema']
            versions = (root / 'scripts/performance/perflab/af_wire_versions.tsv').read_text()
            wire_ids = {key: id_ for _, key, kind, id_ in
                        (line.split('\t') for line in versions.splitlines()) if kind == 'schema'}
            revisions = {}
            for key in ('task-attention', 'task-inspection', 'result-document'):
                prior = declarations[key]
                selection = json.loads(prior['body'])
                old_file = selection.get('path')
                if selection.get('current'):
                    version = wire_ids[key].rsplit('@', 1)[1]
                    old_file = f'{key}-v{version}.json'
                schema = json.loads((root / 'schemas' / old_file).read_bytes())
                old_id = schema['properties']['schema']['const']
                prefix, version = old_id.rsplit('@', 1)
                next_version = int(version) + 1
                new_file = root / 'schemas' / f'{key}-v{next_version}.json'
                with new_file.open('xb') as output:
                    new_id = f'{prefix}@{next_version}'
                    schema['properties']['schema']['const'] = new_id
                    schema['$id'] = schema['$id'].rsplit(':', 1)[0] + f':{next_version}'
                    if 'title' in schema:
                        schema['title'] = schema['title'].replace(old_id, new_id)
                    output.write(records.json_bytes(schema))
                successor = fragment(f'help-regression-{key}', 'shipped-schema', key,
                                     {'path': new_file.name}, revises=prior['id'],
                                     revision=prior.get('revision', 1) + 1)
                (repository / 'revision.json').write_bytes(records.json_bytes(successor))
                receipt = records.run(repository, 'revise', 'revision.json')
                self.assertEqual(receipt['record']['id'], successor['id'])
                print(f'DevRec revise {prior["id"]}: {old_id} -> {new_id}', flush=True)
                revisions[key] = (old_id, new_id, new_file)
            (repository / 'revision.json').unlink()
            print(records.run(repository, 'check'), flush=True)

            def run(*args, timeout=60, build_fixture=False):
                print(f'$ {shlex.join(map(str, args))}', flush=True)
                env = dict(os.environ, NO_COLOR='1')
                if build_fixture:
                    result = run_fixture_build(args, root, env, timeout)
                else:
                    result = subprocess.run(args, cwd=root, capture_output=True, timeout=timeout,
                                            env=env)
                self.assertEqual(result.returncode, 0, result.stderr.decode(errors='replace'))
                return result

            cargo = os.environ.get('CARGO', 'cargo')
            host = next(line.removeprefix('host: ') for line in
                        run(cargo, '-vV').stdout.decode().splitlines() if line.startswith('host: '))
            target = root / 'target'
            build = run(cargo, 'build', '--offline', '--locked', '--bin', 'af',
                        '--config', 'profile.dev.debug=0', '--target', host,
                        '--target-dir', target, timeout=1200, build_fixture=True)
            print(build.stderr.decode().strip().splitlines()[-1], flush=True)
            af = target / host / 'debug/af'

            listing = run(af, 'schema', 'show').stdout.decode()
            shipped = {line.split()[0] for line in listing.splitlines()}
            for old_id, new_id, new_file in revisions.values():
                self.assertNotIn(old_id, shipped)
                self.assertIn(new_id, shipped)
                resolved = run(af, 'schema', 'show', new_id).stdout
                self.assertEqual(resolved, new_file.read_bytes())
                print(f'  {json.loads(resolved)["properties"]["schema"]["const"]} (exact schema bytes)')

            topics = {}
            for topic in ('task-states', 'json', 'scenarios'):
                text = run(af, 'help', topic).stdout.decode()
                payload = json.loads(run(af, 'help', topic, '--json').stdout)
                self.assertEqual(text, f'af help {topic} — {payload["description"]}\n\n{payload["text"]}\n')
                topics[topic] = text

            old_attention, attention, _ = revisions['task-attention']
            old_inspection, inspection, _ = revisions['task-inspection']
            old_document, document, document_file = revisions['result-document']
            states, json_help, scenarios = (topics[key] for key in ('task-states', 'json', 'scenarios'))
            for page, line in [
                    (states, f'Under --json, `{attention}` holds all seven groups.'),
                    (states, 'finished/gate_failed/check_failed'),
                    (json_help, f'  af review inspect TASK_ID --json    {inspection}'),
                    (json_help, f'  af task list --attention --json      {attention}: seven groups'),
                    (scenarios, f'`{document}` JSON document.'),
                    (scenarios, '`af/SourceTree@1`')]:
                self.assertIn(line, page)
                print(next(match for match in page.splitlines() if line in match))
            self.assertNotIn(old_attention, states + json_help)
            self.assertNotIn(old_inspection, json_help)
            example = json.loads(scenarios.split('```json\n', 1)[1].split('\n```', 1)[0])
            self.assertEqual(example['schema'], document)
            resolved = run(af, 'schema', 'show', example['schema']).stdout
            self.assertEqual(resolved, document_file.read_bytes())
            self.assertNotIn(old_document, scenarios)
            self.assertNotIn('#shipped-schema-ids', scenarios)


class ConcurrentRecords(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        # Public policy rendering uses real checked input paths and the actual catalog exporter.
        for name in sorted(VALIDATION_FILES):
            target = self.root / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, target)
        for family, group in records.project(ROOT, POLICY_RECORDS).items():
            for record in group.values():
                write(self.root, fragment(record['id'], family, record['metadata']['key'],
                                          json.loads(record['body'])))

    def test_vendored_cli_matches_upstream_blobs(self):
        pin = json.loads((records.VENDOR / 'PIN.json').read_bytes())
        self.assertEqual(pin['commit'], 'c6b232a9fff61617d7b0a72398582113405adee3')
        for name, expected in pin['git_blobs'].items():
            body = (records.VENDOR / name).read_bytes()
            header = ('blob %d\0' % len(body)).encode('ascii')
            self.assertEqual(hashlib.sha1(header + body).hexdigest(), expected, name)
        reply = records.run(self.root, '--version')
        self.assertEqual(reply['version'], '0.1.0')

    def test_independent_assignments_family_and_revision_commute(self):
        # #879 and #1287/#1288. Both branches use the real CLI to create their records.
        base = fragment('family-existing', 'contract-families', 'existing', {'name': 'existing'})
        write(self.root, base)
        write(self.root, fragment('current-statement', 'release-compatibility', 'statement', 'Current.'))
        changes = [
            [fragment('assign-a', 'tests-exact', 'af::it a::new', 'uix'),
             fragment('family-new', 'contract-families', 'new', {'name': 'new'}),
             fragment('require-a', 'release-feature', 'a.json',
                      {'order': 20, 'tokens': ['af/a@1']})],
            [fragment('assign-b', 'tests-exact', 'af::it b::new', 'e2e'),
             fragment('family-existing-next', 'contract-families', 'existing',
                      {'name': 'existing', 'test': 'a.rs'}, revises=base['id'], revision=2),
             fragment('require-b', 'release-feature', 'b.json',
                      {'order': 10, 'tokens': ['af/b@1']})],
        ]
        sets = []
        for branch in changes:
            path = self.root / ('branch-' + branch[0]['id'])
            shutil.copytree(self.root / records.RECORDS, path / records.RECORDS)
            authored = []
            for entry in branch:
                stage = path / '.config/devrec'
                (stage / 'input.json').write_bytes(records.json_bytes(entry))
                command = 'revise' if 'revises' in entry else 'new'
                actual = records.run(stage, command, 'input.json')['record']
                self.assertEqual(actual['id'], entry['id'])
                authored.append(actual)
            sets.append(authored)

        def render(target):
            policy = release_policy.declaration(target, classes.catalog_bytes)
            return (classes.catalog_bytes(target),
                    records.json_bytes(inventory.declaration(target)),
                    records.json_bytes(policy),
                    records.run(target / '.config/devrec', 'render', '--nightly')['text'],
                    list(policy['required_features'].items()))

        base_catalog = classes.catalog_bytes(self.root)
        outputs = []
        for name, order in (('ab', sets), ('ba', reversed(sets))):
            target = self.root / name
            for path in VALIDATION_FILES:
                (target / path).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(self.root / path, target / path)
            shutil.copytree(self.root / records.RECORDS, target / records.RECORDS)
            for branch in order:
                for entry in branch:
                    write(target, entry)
            outputs.append(render(target))
        self.assertEqual(*outputs)
        self.assertNotEqual(outputs[0][0], base_catalog)
        self.assertEqual(json.loads(outputs[0][0])['exact'],
                         {'af::it a::new': 'uix', 'af::it b::new': 'e2e'})
        self.assertEqual(json.loads(outputs[0][1])['families'],
                         [{'name': 'existing', 'test': 'a.rs'}, {'name': 'new'}])
        self.assertEqual(outputs[0][4], [('b.json', ['af/b@1']), ('a.json', ['af/a@1'])])

    def test_catalog_rejects_unknown_class_before_rendering(self):
        write(self.root, fragment('unrecognized-class', 'tests-exact', 'af::it a::new', 'typo'))
        with self.assertRaisesRegex(ValueError, 'unknown exact class'):
            classes.catalog_bytes(self.root)

    def test_release_policy_hashes_independent_input_from_the_combined_tree(self):
        write(self.root, fragment('statement', 'release-compatibility', 'statement', 'Current.'))
        write(self.root, fragment('review-extra', 'release-pr-input', 'extra.txt', 'file'))
        extra = self.root / 'extra.txt'
        extra.write_text('before\n')
        workflow = '.github/workflows/validate.yml'
        old_workflow = (self.root / workflow).read_text()
        before = release_policy.declaration(self.root, classes.catalog_bytes)
        extra.write_text('after\n')
        updated_workflow = old_workflow + '\n# Independent validation workflow change.\n'
        (self.root / workflow).write_text(updated_workflow)
        after = release_policy.declaration(self.root, classes.catalog_bytes)
        old = before['pr_validation']['source_files']
        current = after['pr_validation']['source_files']
        self.assertEqual(current['extra.txt'], hashlib.sha256(b'after').hexdigest())
        self.assertNotEqual(old.pop('extra.txt'), current.pop('extra.txt'))
        self.assertEqual(old.pop(workflow), hashlib.sha256(old_workflow.strip().encode()).hexdigest())
        self.assertEqual(current.pop(workflow), hashlib.sha256(updated_workflow.strip().encode()).hexdigest())
        self.assertEqual(old, current)

    def test_compacted_baseline_late_revision_and_interrupted_finalize(self):
        root = self.root / 'release-fixture'
        store = root / records.STATE
        staged = store.parent
        original = fragment('existing', 'tests-exact', 'af::it a::old', 'functional')
        unaffected = fragment('unaffected', 'tests-exact', 'af::it a::other', 'uix')
        write(root, original)
        write(root, unaffected)
        plan = records.run(staged, 'release', 'prepare', 'fixture')
        self.assertEqual(records.run(staged, 'release', 'prepare', 'fixture'), plan)
        rendered = records.run(staged, 'render', '--nightly')['text']
        late = fragment('late', 'tests-exact', 'af::it a::old', 'e2e',
                        revises='existing', revision=2)
        write(root, late)
        expected = classes.catalog_bytes(root)
        journal = store / 'transaction.json'
        # Model the durable journal left after its initial write. The real finalizer
        # checks the plan digest, rendering, pending hashes and late composition.
        prepared = (store / 'releases/fixture/plan.json').read_bytes()
        journal.write_bytes(records.json_bytes({
            'schema': 'devrec/transaction@1', 'release_id': 'fixture',
            'plan_digest': 'sha256:' + hashlib.sha256(prepared).hexdigest(),
            'baseline': {'schema_version': 1, 'records': plan['records'], 'consumed': plan['included']},
            'included': plan['included'], 'rendered': rendered,
        }))
        with self.assertRaisesRegex(ValueError, 'unfinished release'):
            classes.catalog_bytes(root)
        with self.assertRaisesRegex(ValueError, 'unfinished release'):
            records.run(staged, 'check')
        path = root / records.RECORDS / 'existing.json'
        path.write_bytes(path.read_bytes() + b'\n')
        with self.assertRaisesRegex(ValueError, 'recovery consumed record changed'):
            records.run(staged, 'release', 'finalize', 'fixture')
        write(root, original)
        for point in ('baseline', 'rendered', 'consume', 'done'):
            with self.subTest(point=point):
                with mock.patch.dict(os.environ, {'DEVREC_TEST_FAILPOINT': point}):
                    with self.assertRaisesRegex(ValueError, f'injected interruption after {point}'):
                        records.run(staged, 'release', 'finalize', 'fixture')
                with self.assertRaisesRegex(ValueError, 'unfinished release'):
                    classes.catalog_bytes(root)
        completed = records.run(staged, 'release', 'finalize', 'fixture')
        self.assertEqual(records.run(staged, 'release', 'finalize', 'fixture'), completed)
        self.assertFalse(journal.exists())
        self.assertFalse(path.exists())
        self.assertTrue((root / records.RECORDS / 'late.json').is_file())
        self.assertEqual(classes.catalog_bytes(root), expected)
        self.assertEqual(json.loads(expected)['exact'],
                         {'af::it a::old': 'e2e', 'af::it a::other': 'uix'})

    def test_compatibility_and_inspection_conflicts_require_explicit_successors(self):
        # #1227 and #1266. Concurrent writers publish competing revisions, not a winner.
        for family, key, old, left, right in [
                ('release-compatibility', 'statement', 'Current', 'Different A', 'Different B'),
                ('shipped-schema', 'task-inspection', {'current': True},
                 {'path': 'task-inspection-v25.json'}, {'path': 'task-inspection-v26.json'})]:
            with self.subTest(family=family):
                original = family + '-original'
                a, b = family + '-a', family + '-b'
                write(self.root, fragment(original, family, key, old))
                write(self.root, fragment(a, family, key, left, revises=original, revision=2))
                write(self.root, fragment(b, family, key, right, revises=original, revision=2))
                with self.assertRaisesRegex(ValueError, 'competing revisions.*explicit common successor'):
                    records.values(self.root, family)
                write(self.root, fragment(family + '-resolution', family, key, right,
                                          revises=a, revision=3, supersedes=[a, b]))
                self.assertEqual(records.values(self.root, family), {key: right})


def load_tests(loader, suite, pattern):
    # The remaining performance guard tests are selected by the perf class.
    sys.path.insert(0, str(ROOT / 'scripts/performance'))
    from tests import test_kernel_guard

    suite.addTests(loader.loadTestsFromNames([
        'Bootstrap.test_git_build_identity_changes_the_public_harness_fingerprint',
        'Staged.test_git_excluded_measure_is_refused_until_admitted_to_inventory',
        'Staged.test_compacted_measure_inventory_uses_the_captured_baseline_bytes',
        'Staged.test_the_cli_checks_and_re_pins',
        'Staged.test_undeclared_metric_is_refused_before_writing_policy_or_inventory',
    ], test_kernel_guard))
    return suite


if __name__ == '__main__':
    unittest.main()
