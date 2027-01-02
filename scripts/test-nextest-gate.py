#!/usr/bin/env python3
"""Exercise the real gate entry on a tiny sealed-source Rust project, offline: its private
JUnit store, the isolation rerun of failed tests and the report a Task check reads."""
from contextlib import contextmanager, redirect_stderr, redirect_stdout
import hashlib
import importlib.util
from io import StringIO
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

# The gate script is loaded as a module below; no bytecode is left beside it.
sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parent.parent
NL = chr(10)
MANY = 26  # one more failed test than the isolation rerun's bound
SPEC = importlib.util.spec_from_file_location(
    'make_test_fixture', ROOT / 'scripts/make-test-fixture.py')
MAKE_FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MAKE_FIXTURE)


def print_fixture_output(output, stream):
    # The Task reporter treats unprefixed Nextest status and `flaky:` lines as evidence.
    for line in output.splitlines():
        print(f'[nested fixture] {line}', file=stream)


@contextmanager
def fixture_diagnostics():
    stdout, stderr = StringIO(), StringIO()
    try:
        with redirect_stdout(stdout), redirect_stderr(stderr):
            yield
    finally:
        print_fixture_output(stdout.getvalue(), sys.stdout)
        print_fixture_output(stderr.getvalue(), sys.stderr)


def run(command, repo, env):
    result = subprocess.run(command, cwd=repo, env=env, capture_output=True, text=True)
    print_fixture_output(result.stdout, sys.stdout)
    print_fixture_output(result.stderr, sys.stderr)
    return result


def check_fixture_output_boundary():
    # Cover every line shape recognized by af_contracts::task::state::failing_tests.
    synthetic = '\n'.join([
        'flaky: af::it demo::flaky_case',
        *(f'    {status} [0.001s] af::it demo::case_{status.lower()}'
          for status in ('FAIL', 'FLAKY', 'TIMEOUT', 'SIGABRT', 'SIGSEGV', 'SIGKILL')),
        'test demo::libtest ... FAILED',
    ])
    code = ('import sys; print(sys.argv[1]); print(sys.argv[1], file=sys.stderr); '
            'sys.exit(int(sys.argv[2]))')
    expected = ''.join(f'[nested fixture] {line}{NL}' for line in synthetic.splitlines())
    for exit_code in (0, 100):
        stdout, stderr = StringIO(), StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            result = run([sys.executable, '-c', code, synthetic, str(exit_code)],
                         ROOT, os.environ)
        assert result.returncode == exit_code, result
        assert result.stdout == result.stderr == synthetic + NL, result
        assert stdout.getvalue() == stderr.getvalue() == expected

    stdout, stderr = StringIO(), StringIO()
    failure = AssertionError('fixture assertion failed')
    try:
        with redirect_stdout(stdout), redirect_stderr(stderr), fixture_diagnostics():
            print(synthetic)
            print(synthetic, file=sys.stderr)
            raise failure
    except AssertionError as err:
        assert err is failure
    else:
        raise AssertionError('fixture diagnostics suppressed an assertion failure')
    assert stdout.getvalue() == stderr.getvalue() == expected


def manifest(repo):
    return {str(p.relative_to(repo)): (hashlib.sha256(p.read_bytes()).hexdigest(),
                                     p.stat().st_mode & 0o777)
            for p in repo.rglob('*') if p.is_file()}


# `fails_when_crowded` fails exactly when `crowd` runs beside it: `crowd` holds a marker until
# the other has seen it. Alone, as the isolation rerun runs it, it sees nothing and passes.
LIB = NL.join([
    'use std::path::PathBuf;',
    'use std::time::{Duration, Instant};',
    'fn crowd_dir() -> Option<PathBuf> { std::env::var_os("AF_GATE_CROWD_DIR").map(PathBuf::from) }',
    'fn wait_for(path: &std::path::Path, seconds: u64) -> bool {',
    '    let deadline = Instant::now() + Duration::from_secs(seconds);',
    '    while Instant::now() < deadline {',
    '        if path.exists() { return true; }',
    '        std::thread::sleep(Duration::from_millis(20));',
    '    }',
    '    false',
    '}',
    '#[test] fn always_passes() { assert_eq!(2+2,4); }',
    '#[test] fn controlled_failure() {',
    'assert!(std::env::var_os("AF_STORE_TEST_FAIL").is_none()); }',
    '#[test] fn crowd() {',
    '    let Some(dir) = crowd_dir() else { return };',
    '    std::fs::write(dir.join("marker"), b"").unwrap();',
    '    wait_for(&dir.join("seen"), 60);',
    '    std::fs::remove_file(dir.join("marker")).unwrap();',
    '}',
    '#[test] fn fails_when_crowded() {',
    '    let Some(dir) = crowd_dir() else { return };',
    '    if wait_for(&dir.join("marker"), 10) {',
    '        std::fs::write(dir.join("seen"), b"").unwrap();',
    '        panic!("another test was running beside this one");',
    '    }',
    '}',
] + [f'#[test] fn many_{n}() {{ assert!(std::env::var_os("AF_GATE_MANY_FAIL").is_none()); }}'
     for n in range(MANY)] + [''])

# (label, environment, gate passes, flaky, failed, rerun, failed count)
SCENARIOS = [
    ('passing', {}, True, [], [], 'not_needed', 0),
    ('failing twice', {'AF_STORE_TEST_FAIL': '1'}, False, [], ['controlled_failure'],
     'isolated', 1),
    ('flaky', {'AF_GATE_CROWD_DIR': None}, True, ['fails_when_crowded'], [], 'isolated', 0),
    ('flaky and failing twice', {'AF_GATE_CROWD_DIR': None, 'AF_STORE_TEST_FAIL': '1'}, False,
     ['fails_when_crowded'], ['controlled_failure'], 'isolated', 1),
    ('over the rerun bound', {'AF_GATE_MANY_FAIL': '1'}, False, [],
     sorted(f'many_{n}' for n in range(MANY)), 'over_bound', MANY),
]

# A tiny ignored test with the production selector's identity. It proves report placement and
# execution through the actual Makefile command, not containment (the real live probe does that).
PROBE_NAME = 'task_review_execute_checks::a_container_check_executes_on_the_native_task_host'
PROBE = NL.join([
    'mod task_review_execute_checks {',
    '    #[test] #[ignore]',
    '    fn a_container_check_executes_on_the_native_task_host() {',
    '        use std::io::Write;',
    '        let mut marker = std::fs::OpenOptions::new().create(true).append(true)',
    '            .open(std::env::var_os("AF_GATE_PROBE_MARKER").unwrap()).unwrap();',
    '        marker.write_all(b"executed").unwrap();',
    '        assert!(std::env::var_os("AF_GATE_PROBE_FAIL").is_none());',
    '    }',
    '}',
    '',
])


def gate_module():
    spec = importlib.util.spec_from_file_location('nextest_gate', ROOT / 'scripts' /
                                                  'nextest-gate.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def check_rerun_bounds():
    """The rerun stops at its time bound and keeps every test it did not show flaky failed; it
    reruns nothing above its test bound; and `--repeat` is an argument, never the environment."""
    gate = gate_module()
    now = [0.0]

    def clock():
        return now[0]

    ran = []

    def run_one(test, left):
        ran.append((test, left))
        now[0] += 400
        return test[1] != 'b'

    failed = [('x', 'a'), ('x', 'b'), ('x', 'c'), ('x', 'd')]
    flaky, again, state = gate.rerun_alone(failed, run_one, clock)
    assert (flaky, again, state) == ([('x', 'a'), ('x', 'c')], [('x', 'b'), ('x', 'd')],
                                     'over_bound'), (flaky, again, state)
    assert [left for _, left in ran] == [900, 500, 100], ran
    ran.clear()
    now[0] = 0.0
    assert gate.rerun_alone(failed, run_one, clock, max_seconds=10_000) == (
        [('x', 'a'), ('x', 'c'), ('x', 'd')], [('x', 'b')], 'isolated')
    many = [('x', str(n)) for n in range(26)]
    assert gate.rerun_alone(many, lambda *_: True) == ([], many, 'over_bound')
    os.environ['NEXTEST_REPEAT'] = '3'
    try:
        assert gate.own_options(['--profile', 'ci']) == (None, ['--profile', 'ci'])
    finally:
        del os.environ['NEXTEST_REPEAT']
    assert gate.own_options(['--repeat', '20', '--profile', 'ci']) == (20, ['--profile', 'ci'])
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'filter with spaces.txt'
        expression = ' | '.join(f'test(=module::case_{n})' for n in range(300))
        assert len(expression) > 1024
        path.write_text(expression)
        repeat, arguments = gate.own_options(['--repeat', '2', '--filterset-file', str(path),
                                               '--profile', 'ci'])
        assert repeat == 2 and arguments == ['-E', expression, '--profile', 'ci']
        assert gate.without_selection(arguments) == ['--profile', 'ci']
        try:
            gate.own_options(['--filterset-file'])
        except SystemExit:
            pass
        else:
            raise AssertionError('missing filter file argument was accepted')
        path.unlink()
        try:
            gate.own_options(['--filterset-file', str(path)])
        except FileNotFoundError:
            pass
        else:
            raise AssertionError('missing filter file fell back to an unfiltered run')
    assert gate.without_selection(['--locked', '--test-threads', '4', '-E', 'all()',
                                   '--profile=ci', '-j=2']) == ['--locked', '--profile=ci']
    opts, rest = gate.parse_gate_options(['--strict-flakes', '--offline', '--diagnostics-dir',
                                          '/tmp/diag', '--profile', 'ci', '--', '--offline'])
    assert opts == {'repeat': None, 'strict_flakes': True, 'diagnostics_dir': Path('/tmp/diag'),
                    'offline': True}, opts
    assert rest == ['--profile', 'ci', '--', '--offline'], rest
    opts2, rest2 = gate.parse_gate_options(['--profile', 'ci', '--', '--strict-flakes', '--offline'])
    assert opts2 == {'repeat': None, 'strict_flakes': False, 'diagnostics_dir': None,
                     'offline': False}, opts2
    assert rest2 == ['--profile', 'ci', '--', '--strict-flakes', '--offline'], rest2
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / 'out'
        run_dir = Path(tmp) / 'run'
        junit = run_dir / 'store/ci/junit.xml'
        junit.parent.mkdir(parents=True)
        junit.write_text(
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<testsuites name="nextest-run" tests="1" failures="1">\n'
            '  <testsuite name="af::it" tests="1">\n'
            '    <testcase classname="af::it" name="demo::flaky_case" time="0.25">'
            '<failure message="race">panicked in parallel</failure></testcase>\n'
            '  </testsuite>\n'
            '</testsuites>\n'
        )
        original_runner = gate.isolated_runner
        gate.isolated_runner = lambda _args, _run, **_kw: (lambda _test, _sec: True)
        try:
            with fixture_diagnostics():
                normal_code = gate.settle_failures(
                    gate.TESTS_FAILED, ['--profile', 'ci', '--test-threads', '4'], run_dir, junit,
                    strict_flakes=False, diagnostics_dir=out)
                assert normal_code == 0, normal_code
                strict_code = gate.settle_failures(
                    gate.TESTS_FAILED, ['--profile', 'ci', '--test-threads', '4'], run_dir, junit,
                    strict_flakes=True, diagnostics_dir=out)
                assert strict_code == gate.TESTS_FAILED == 100, strict_code
        finally:
            gate.isolated_runner = original_runner
        # First-failure artifacts live strictly under diagnostics/first-failure/, never out/*.xml.
        assert list(out.glob('*.xml')) == []
        diag_dir = out / 'diagnostics' / 'first-failure'
        assert (diag_dir / 'junit.xml').is_file()
        evidence = json.loads((diag_dir / 'flake-evidence.json').read_text())
        assert evidence['schema'] == 'af.flake-evidence/1', evidence
        assert evidence['strict_flakes'] is True and evidence['exit_code'] == 100, evidence
        assert evidence['flaky'][0]['name'] == 'af::it demo::flaky_case', evidence
        assert evidence['failed_twice'] == [], evidence
    print('PASS: the isolation rerun stops at its time and test bounds, preserves first-failure '
          'diagnostics under diagnostics/first-failure/, enforces --strict-flakes (exit 100), '
          'and --repeat is an argument only')


def check_nested_fixture_and_diagnostics_isolation():
    """Nested synthetic fixture JUnit XML isolates into out/nested-fixtures/ without touching
    outer shared JUnit or out/*.xml, and first-failure diagnostics land in
    out/diagnostics/first-failure/."""
    gate = gate_module()
    assert gate.nested_fixture_reports_dir({}) is None
    assert gate.nested_fixture_reports_dir({gate.NESTED_FIXTURES_DIR_ENV: '/tmp/nested'}) is None
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp).resolve()
        out = root / 'out'
        nested = out / 'nested-fixtures'
        diag = out / 'diagnostics' / 'first-failure'
        out.mkdir(parents=True)
        # Never fail open when AF_GATE_OUTER_ACTIVE=1 and AF_NESTED_FIXTURE_JUNIT_DIR is unset.
        fallback_nested = gate.nested_fixture_reports_dir({
            gate.OUTER_GATE_ACTIVE_ENV: '1',
            'TMPDIR': str(root),
        })
        assert fallback_nested is not None and fallback_nested.is_dir() and fallback_nested.parent == root
        assert (fallback_nested.stat().st_mode & 0o777) == 0o700
        shutil.rmtree(fallback_nested, ignore_errors=True)
        # child_env() absolutizes relative nested paths and scrubs outer gate targets/streams.
        scrubbed = gate.child_env({
            gate.NESTED_FIXTURES_DIR_ENV: 'relative/nested-fixtures',
            'AF_GATE_NEXTEST_TARGET': str(root / 'outer-target'),
            'AF_GATE_NEXTEST_RUN': str(root / 'outer-run'),
            'AF_GATE_DIAGNOSTICS_DIR': str(diag),
            'AF_FOCUSED_TEST_EVIDENCE': '1',
            'AF_GATE_TEST_REPORT': str(root / 'outer-report.jsonl'),
            'AF_CHECK_REPORT': str(root / 'outer-check.jsonl'),
            'GITHUB_STEP_SUMMARY': str(root / 'outer-summary.md'),
            'PATH': '/usr/bin',
        })
        assert scrubbed[gate.OUTER_GATE_ACTIVE_ENV] == '1'
        assert Path(scrubbed[gate.NESTED_FIXTURES_DIR_ENV]).is_absolute()
        assert scrubbed[gate.NESTED_FIXTURES_DIR_ENV] == str(Path('relative/nested-fixtures').resolve())
        for leaked in gate.OUTER_GATE_SCRUB_ENV:
            assert leaked not in scrubbed, f'{leaked} must be scrubbed from child_env'
        assert gate.nested_fixture_reports_dir({
            gate.OUTER_GATE_ACTIVE_ENV: '1',
            gate.NESTED_FIXTURES_DIR_ENV: str(nested),
        }) == nested
        parsed, rest = gate.extract_diagnostics_dir(['--diagnostics-dir', str(diag), '--profile', 'ci'], env={})
        assert parsed == diag and rest == ['--profile', 'ci']
        parsed2, rest2 = gate.extract_diagnostics_dir([f'--diagnostics-dir={diag}', '--profile', 'ci'], env={})
        assert parsed2 == diag and rest2 == ['--profile', 'ci']
        # Arguments after `--` belong to the test binary and must be preserved verbatim.
        parsed3, rest3 = gate.extract_diagnostics_dir(
            ['--profile', 'ci', '--', '--diagnostics-dir', str(diag), '--nocapture'], env={}
        )
        assert parsed3 is None and rest3 == ['--profile', 'ci', '--', '--diagnostics-dir', str(diag), '--nocapture']
        parsed4, rest4 = gate.extract_diagnostics_dir(
            ['--diagnostics-dir', str(diag), '--profile', 'ci', '--', '--diagnostics-dir=/tmp/test-arg'], env={}
        )
        assert parsed4 == diag and rest4 == ['--profile', 'ci', '--', '--diagnostics-dir=/tmp/test-arg']

        # Fake cargo shim that writes a JUnit file with a deliberate failure on parallel runs
        # and passes when invoked with --test-threads 1 (isolated rerun).
        tools = root / 'tools'
        tools.mkdir()
        cargo = tools / 'cargo'
        cargo.write_text(NL.join([
            f'#!{sys.executable}',
            'import json, os, pathlib, sys, xml.etree.ElementTree as ET',
            'args = sys.argv[1:]',
            'if os.environ.get("RECORD_CHILD_ENV"):',
            '    pathlib.Path(os.environ["RECORD_CHILD_ENV"]).write_text(json.dumps(dict(os.environ)))',
            'config = pathlib.Path(args[-1].removeprefix("af-gate:"))',
            'junit = config.parent / "store/ci/junit.xml"',
            'junit.parent.mkdir(parents=True, exist_ok=True)',
            'isolated = "--test-threads" in args and args[args.index("--test-threads") + 1] == "1"',
            'mode = os.environ.get("FIXTURE_MODE", "nested_fail")',
            'root_el = ET.Element("testsuites", tests="1")',
            'suite = ET.SubElement(root_el, "testsuite", name="af::it")',
            'case = ET.SubElement(suite, "testcase", classname="af::it", name="synthetic::case", time="0.01")',
            'if mode == "nested_fail" or (mode == "flaky" and not isolated):',
            '    ET.SubElement(case, "failure", message="deliberate synthetic failure")',
            '    ET.ElementTree(root_el).write(junit, encoding="unicode")',
            '    sys.exit(100)',
            'ET.ElementTree(root_el).write(junit, encoding="unicode")',
            'sys.exit(0)',
            '',
        ]))
        cargo.chmod(0o755)
        work = root / 'workspace'
        (work / 'target/nextest/ci').mkdir(parents=True)
        outer_shared = work / 'target/nextest/ci/junit.xml'
        outer_shared.write_text('<testsuites><testsuite name="outer"/></testsuites>')
        outer_run = root / 'outer-run'
        (outer_run / 'store/ci').mkdir(parents=True)
        outer_run_junit = outer_run / 'store/ci/junit.xml'
        outer_run_junit.write_text('<testsuites><testsuite name="outer-run"/></testsuites>')

        base_env = {
            'PATH': str(tools) + os.pathsep + os.environ['PATH'],
            'LC_ALL': 'C',
            'TZ': 'UTC',
            'HOME': str(root),
            'TMPDIR': str(root),
        }
        # 1. Nested synthetic fixture run (even when outer AF_GATE_NEXTEST_TARGET / RUN and
        # outer report/summary/focused-evidence env vars are inherited)
        outer_gate_report = root / 'outer-gate-test-report.jsonl'
        outer_check_report = root / 'outer-check-report.jsonl'
        outer_summary = root / 'outer-step-summary.md'
        nested_env = dict(
            base_env,
            AF_GATE_OUTER_ACTIVE='1',
            AF_NESTED_FIXTURE_JUNIT_DIR=str(nested),
            AF_GATE_NEXTEST_TARGET=str(root / 'outer-target'),
            AF_GATE_NEXTEST_RUN=str(outer_run),
            AF_GATE_DIAGNOSTICS_DIR=str(diag),
            AF_GATE_TEST_REPORT=str(outer_gate_report),
            AF_CHECK_REPORT=str(outer_check_report),
            AF_FOCUSED_TEST_EVIDENCE='1',
            GITHUB_STEP_SUMMARY=str(outer_summary),
            FIXTURE_MODE='nested_fail',
        )
        res = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--profile', 'ci'],
            cwd=work, env=nested_env, capture_output=True, text=True, timeout=20,
        )
        assert res.returncode == 100, res.stderr
        assert list(out.glob('*.xml')) == [], list(out.glob('*.xml'))
        nested_xmls = list(nested.rglob('junit.xml'))
        assert nested_xmls, 'nested synthetic fixture JUnit must be isolated under out/nested-fixtures/'
        assert outer_shared.read_text() == '<testsuites><testsuite name="outer"/></testsuites>'
        assert outer_run_junit.read_text() == '<testsuites><testsuite name="outer-run"/></testsuites>'
        assert not outer_gate_report.exists(), 'nested fixture must not pollute AF_GATE_TEST_REPORT'
        assert not outer_check_report.exists(), 'nested fixture must not pollute AF_CHECK_REPORT'
        assert not outer_summary.exists(), 'nested fixture must not pollute GITHUB_STEP_SUMMARY'
        assert not diag.exists(), 'nested fixture must not write into outer AF_GATE_DIAGNOSTICS_DIR'
        assert 'test evidence ' not in res.stdout, res.stdout

        # 1a. Nested run with AF_GATE_OUTER_ACTIVE=1 and AF_NESTED_FIXTURE_JUNIT_DIR UNSET
        # must fail closed into a private ephemeral temp dir (never touching outer shared JUnit,
        # outer target/run, outer diagnostics, or outer reports/summary), and clean up on pass.
        fallback_tmp = root / 'fallback-tmp'
        fallback_tmp.mkdir()
        unset_nested_env = {k: v for k, v in nested_env.items() if k != gate.NESTED_FIXTURES_DIR_ENV}
        unset_nested_env['TMPDIR'] = str(fallback_tmp)
        unset_nested_env['FIXTURE_MODE'] = 'flaky'
        res_unset_pass = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--profile', 'ci'],
            cwd=work, env=unset_nested_env, capture_output=True, text=True, timeout=20,
        )
        assert res_unset_pass.returncode == 0, res_unset_pass.stdout + res_unset_pass.stderr
        assert list(fallback_tmp.iterdir()) == [], list(fallback_tmp.iterdir())
        assert outer_shared.read_text() == '<testsuites><testsuite name="outer"/></testsuites>'
        assert outer_run_junit.read_text() == '<testsuites><testsuite name="outer-run"/></testsuites>'
        assert not outer_gate_report.exists()
        assert not outer_check_report.exists()
        assert not outer_summary.exists()
        assert not diag.exists()

        # 1b. Passing nested synthetic fixture run cleans up its private run directory under
        # out/nested-fixtures/ so passing runs do not accumulate across a long suite.
        before_pass_runs = set(nested.iterdir())
        nested_pass_env = dict(nested_env, FIXTURE_MODE='flaky')
        res_pass = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--profile', 'ci'],
            cwd=work, env=nested_pass_env, capture_output=True, text=True, timeout=20,
        )
        assert res_pass.returncode == 0, res_pass.stdout + res_pass.stderr
        assert set(nested.iterdir()) == before_pass_runs, (before_pass_runs, set(nested.iterdir()))
        assert outer_shared.read_text() == '<testsuites><testsuite name="outer"/></testsuites>'

        # 1c. Nested `--repeat 3` cleans up all 3 passing run directories and removes the
        # ephemeral fallback temp dir when AF_NESTED_FIXTURE_JUNIT_DIR is unset.
        nested_repeat_env = dict(nested_env, FIXTURE_MODE='pass')
        res_repeat = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--repeat', '3', '--profile', 'ci'],
            cwd=work, env=nested_repeat_env, capture_output=True, text=True, timeout=20,
        )
        assert res_repeat.returncode == 0, res_repeat.stdout + res_repeat.stderr
        assert set(nested.iterdir()) == before_pass_runs, (before_pass_runs, set(nested.iterdir()))
        unset_repeat_env = dict(unset_nested_env, FIXTURE_MODE='pass')
        res_unset_repeat = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--repeat', '3', '--profile', 'ci'],
            cwd=work, env=unset_repeat_env, capture_output=True, text=True, timeout=20,
        )
        assert res_unset_repeat.returncode == 0, res_unset_repeat.stdout + res_unset_repeat.stderr
        assert list(fallback_tmp.iterdir()) == [], list(fallback_tmp.iterdir())

        # 2. Outer run with a flaky test preserves first-failure diagnostics under
        # out/diagnostics/first-failure/, absolutizes relative AF_NESTED_FIXTURE_JUNIT_DIR for
        # children, and scrubs outer gate env vars from child processes.
        recorded_env_file = root / 'child-env.json'
        outer_env = dict(
            base_env,
            AF_GATE_DIAGNOSTICS_DIR=str(diag),
            AF_NESTED_FIXTURE_JUNIT_DIR=os.path.relpath(nested, work),
            AF_GATE_TEST_REPORT=str(outer_gate_report),
            AF_CHECK_REPORT=str(outer_check_report),
            AF_FOCUSED_TEST_EVIDENCE='1',
            AF_CHECK_SOURCE_SNAPSHOT='sha256:' + 'a' * 64,
            GITHUB_STEP_SUMMARY=str(outer_summary),
            RECORD_CHILD_ENV=str(recorded_env_file),
            FIXTURE_MODE='flaky',
        )
        res2 = subprocess.run(
            [sys.executable, str(ROOT / 'scripts/nextest-gate.py'), '--profile', 'ci'],
            cwd=work, env=outer_env, capture_output=True, text=True, timeout=20,
        )
        assert res2.returncode == 0, res2.stdout + res2.stderr
        child_seen = json.loads(recorded_env_file.read_text(encoding='utf-8'))
        assert child_seen[gate.OUTER_GATE_ACTIVE_ENV] == '1'
        assert child_seen[gate.NESTED_FIXTURES_DIR_ENV] == str(nested)
        for leaked in gate.OUTER_GATE_SCRUB_ENV:
            assert leaked not in child_seen, f'child process inherited {leaked}'
        assert list(out.glob('*.xml')) == [], list(out.glob('*.xml'))
        assert (diag / 'junit.xml').is_file()
        diag_cases = list(ET.parse(diag / 'junit.xml').getroot().iter('testcase'))
        assert len(diag_cases) == 1 and diag_cases[0].find('failure') is not None
        evidence = json.loads((diag / 'flake-evidence.json').read_text(encoding='utf-8'))
        assert evidence['schema'] == gate.FLAKE_EVIDENCE_SCHEMA == 'af.flake-evidence/1', evidence
        assert evidence['strict_flakes'] is False, evidence
        assert evidence['exit_code'] == 0, evidence
        assert evidence['rerun'] == 'isolated', evidence
        assert evidence['parallel_failed'] == ['af::it synthetic::case'], evidence
        assert [item['name'] for item in evidence['flaky']] == ['af::it synthetic::case'], evidence
        assert evidence['flaky'][0]['message'] == 'deliberate synthetic failure', evidence
        assert evidence['failed_twice'] == [], evidence
        assert evidence['first_failure_junit'] == 'junit.xml', evidence
    print('PASS: nested synthetic fixture JUnit isolates under out/nested-fixtures/ and '
          'first-failure diagnostics preserve under out/diagnostics/first-failure/')


def report_lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def check_full_route(repo, base, env, before):
    """Execute the actual full wrapper/Make graph, with the shared tiny Rust fixture.

    Only unrelated CI payloads and sandbox probe bodies are controlled stand-ins. The
    ordinary Rust selection, exact ignored native selection, owner and report writers are real.
    The host's captured FULL gate must separately execute the actual live container bodies.
    """
    target = Path(env['XDG_CACHE_HOME']) / 'af/gate-target'
    for label, parallel, failure in [('full', False, ''), ('parallel-full', True, ''),
                                     ('parallel-build-fails', True, 'build'),
                                     ('missing-runtime', False, 'sandbox'),
                                     ('timeout-probe-fails', False, 'timeout'),
                                     ('native-probe-fails', False, 'native')]:
        marker, events = base / (label + '-native'), base / (label + '-events')
        report = base / (label + '-report.jsonl')
        selected = dict(env, FULL_ROUTE='1', AF_GATE_PROBE_MARKER=str(marker),
                        AF_GATE_ROUTE_EVENTS=str(events), AF_GATE_ROUTE_FAIL=failure,
                        AF_CHECK_REPORT=str(report))
        if parallel:
            selected['MAKEFLAGS'] = '-j4'
        if failure == 'native':
            selected['AF_GATE_PROBE_FAIL'] = '1'
        previous = set(target.glob('nextest-reports/run-*'))
        result = run(['bash', 'scripts/verify.sh', '--profile', 'full'], repo, selected)
        assert (result.returncode == 0) == (not failure), (label, result)
        runs = set(target.glob('nextest-reports/run-*')) - previous
        assert len(runs) == 1, (label, runs)
        run_dir = runs.pop()
        if failure == 'build':
            assert events.read_text().splitlines() == ['test-build']
            assert not marker.exists() and not list(run_dir.rglob('junit.xml'))
            records = report_lines(report)
            assert [(r['record'], r.get('label'), r.get('exit_code')) for r in records] == [
                ('step', 'test-build', 19)], records
            assert 'controlled compilation failure' in result.stderr
            assert manifest(repo) == before and not (repo / 'target').exists()
            continue
        # One build and one ordinary Rust run precede every live probe, even under -j.
        # Failures stop the remaining probe commands, without an alternate/local fallback.
        wanted = ['test-build', 'test', 'sandbox']
        if failure != 'sandbox':
            wanted.append('timeout')
        assert events.read_text().splitlines() == wanted, (label, events.read_text())
        assert marker.exists() == (failure not in ('sandbox', 'timeout')), label
        if marker.exists():
            assert marker.read_bytes() == b'executed', label  # No retry or duplicate proof.
        if failure == 'sandbox':
            assert 'controlled missing container runtime' in result.stderr
        if failure == 'timeout':
            assert 'controlled timeout cleanup failure' in result.stderr
        records = report_lines(report)
        assert [(r['record'], r.get('label')) for r in records] == [
            ('step', 'test-build'), ('step', 'test'), ('tests', None)], (label, records)
        assert all(r['exit_code'] == 0 for r in records if r['record'] == 'step')
        tests = records[-1]
        # Single-run mode reports its own JUnit/status, not an isolation-rerun tests record.
        # The folded ordinary selection remains clean even when the later proof fails.
        assert tests['failed_count'] == 0, (label, tests)
        if failure == 'native':
            assert 'isolation rerun:' not in result.stdout
        ordinary = ET.parse(run_dir / 'store/ci/junit.xml').findall('.//testcase')
        assert len(ordinary) == 4 + MANY, (label, ordinary)
        assert not any(c.find('failure') is not None for c in ordinary)
        native_junit = run_dir / 'repeat-1/store/ci/junit.xml'
        assert native_junit.exists() == marker.exists(), label
        if native_junit.exists():
            cases = ET.parse(native_junit).findall('.//testcase')
            assert [(c.get('classname'), c.get('name')) for c in cases] == [
                ('af-runtime::it', PROBE_NAME)], (label, cases)
            assert (cases[0].find('failure') is not None) == (failure == 'native')
            assert cases[0].find('skipped') is None
        assert manifest(repo) == before and not (repo / 'target').exists()
        assert not list(target.rglob('store.toml'))
    print('PASS: actual full wrapper/Make graph executes ordinary Rust once then all probes; '
          'parallel build ordering, missing-runtime/cleanup/native failure propagation, '
          'single execution, external reports and sealed source preserved')


def check_chunked_evidence(repo, base, env):
    # Stand in only for the nextest child. The real wrapper expands the filter file,
    # reads the private JUnit and writes the retained diagnostic lines.
    tools = base / 'evidence-tools'
    tools.mkdir()
    cargo = tools / 'cargo'
    cargo.write_text(NL.join([
        f'#!{sys.executable}',
        'import json, os, pathlib, sys, xml.etree.ElementTree as ET',
        'count = int(os.environ["FIXTURE_CASES"])',
        'config = pathlib.Path(sys.argv[-1].removeprefix("af-gate:"))',
        'config.with_name("argv.json").write_text(json.dumps(sys.argv))',
        'junit = config.parent / "store/ci/junit.xml"',
        'junit.parent.mkdir(parents=True)',
        'suite = ET.Element("testsuite", name="af::it")',
        'for index in range(count):',
        '    case = ET.SubElement(suite, "testcase", classname="af::it",',
        '                         name=f"module::test_case_{index:04d}")',
        '    if index == count - 2: ET.SubElement(case, "skipped")',
        'ET.ElementTree(suite).write(junit)',
        'print(f"Starting {count} tests across 1 binary (17 tests skipped)", file=sys.stderr)',
        '',
    ]))
    cargo.chmod(0o755)
    snapshot = 'sha256:' + 'b' * 64
    for count in (2349, 399):
        names = [f'module::test_case_{index:04d}' for index in range(count)]
        expression = 'binary_id(=af::it) & test(/^(' + '|'.join(names) + ')$/)'
        assert len(expression) > 8192
        filter_file = base / f'filter-{count}.txt'
        filter_file.write_text(expression)
        target = base / f'evidence-{count}'
        result = subprocess.run(
            [sys.executable, 'scripts/nextest-gate.py', '--workspace', '--locked', '--profile',
             'ci', '--no-tests', 'fail', '--filterset-file', str(filter_file)],
            cwd=repo, env=dict(env, PATH=str(tools) + os.pathsep + env['PATH'],
                               AF_GATE_NEXTEST_TARGET=str(target), FIXTURE_CASES=str(count),
                               AF_FOCUSED_TEST_EVIDENCE='1', AF_CHECK_SOURCE_SNAPSHOT=snapshot),
            capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, result.stderr
        lines = [line for line in result.stdout.splitlines()
                 if line.startswith(('test evidence ', 'test-evidence-chunk '))]
        assert max(map(len, lines)) < 8192
        assert sum(map(len, lines)) < 1024 * 1024
        row = json.loads(lines[0].removeprefix('test evidence '))
        chunks = [json.loads(line.removeprefix('test-evidence-chunk ')) for line in lines[1:]]
        argv_chunks = [chunk for chunk in chunks if 'argv_json' in chunk]
        case_chunks = [chunk for chunk in chunks if 'cases' in chunk]
        for key, group in [('argv_chunks', argv_chunks), ('case_chunks', case_chunks)]:
            assert row[key] > 1
            assert [chunk['index'] for chunk in group] == list(range(row[key]))
        argv_json = ''.join(chunk['argv_json'] for chunk in argv_chunks)
        child_argv, = target.glob('nextest-reports/*/argv.json')
        assert json.loads(argv_json) == ['cargo', *json.loads(child_argv.read_text())[1:]]
        assert expression in json.loads(argv_json)
        assert row['argv_sha256'] == hashlib.sha256(argv_json.encode()).hexdigest()
        assert row['snapshot_id'] == snapshot and row['exit_code'] == 0
        assert row['selected'] == count and row['filtered_or_ignored'] == 17
        assert row['counts'] == dict(passed=count - 1, skipped=1, failed=0)
        assert row['selected_without_case'] == 0 and row['assertions'] == 'unobserved'
        assert not row['names_truncated'] and not row['argv_truncated']
        assert [case for chunk in case_chunks for case in chunk['cases']] == [
            ['af::it', name, 'skipped' if index == count - 2 else 'passed']
            for index, name in enumerate(names)]
    print('PASS: bounded retained evidence reconstructs exact class argv and all 2349 + 399 case rows')


def main():
    check_fixture_output_boundary()
    check_rerun_bounds()
    check_nested_fixture_and_diagnostics_isolation()
    with tempfile.TemporaryDirectory(prefix='af gate space " ') as tmp:
        base = Path(tmp)
        repo = base / 'source'
        (repo / 'src').mkdir(parents=True)
        (repo / 'scripts').mkdir()
        (repo / '.config').mkdir()
        (repo / 'tests').mkdir()
        for name in ['verify.sh', 'verify-body.sh', 'gate-owner.py',
                     'ci-linker-wrapper.py', 'ci-linker-wrapper.sh', 'nextest-gate.py',
                     'ci-step.py', 'test-time-report.py', 'test-classes.py',
                     'gate_test_evidence.py']:
            shutil.copy2(ROOT / 'scripts' / name, repo / 'scripts' / name)
        # Keep real verify.sh / gate-owner.py supervision while insulating this miniature
        # fixture from host RAM/disk/slot admission (tested directly in test-worker-admission.py).
        (repo / 'scripts' / 'worker-admission.py').write_text(NL.join([
            '#!/usr/bin/env python3',
            'import os, pathlib, sys',
            'sys.dont_write_bytecode = True',
            'def detect_vcpus(): return max(1, os.cpu_count() or 1)',
            'def detect_usable_ram_gib(): return 16.0',
            'def compute_cargo_build_jobs(v, r): return min(max(1, int(v)), max(1, int(r // 2)))',
            'if __name__ == "__main__":',
            '    args = sys.argv[1:]',
            '    assert args and args[0] == "supervise" and "--" in args, args',
            '    sep = args.index("--")',
            '    opts, cmd = args[1:sep], args[sep + 1:]',
            '    gate_owner = pathlib.Path(opts[opts.index("--gate-owner") + 1]) if "--gate-owner" in opts else None',
            '    cur = os.umask(0o022); os.umask(cur | 0o022)',
            '    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"',
            '    os.environ.setdefault("CARGO_BUILD_JOBS", str(compute_cargo_build_jobs(detect_vcpus(), 16.0)))',
            '    if sys.platform == "linux" and gate_owner and gate_owner.is_file():',
            '        os.execvp(sys.executable, [sys.executable, str(gate_owner), *cmd])',
            '    os.execvp(cmd[0], cmd)',
            '',
        ]), encoding='utf-8')
        (repo / 'scripts' / 'worker-admission.py').chmod(0o755)
        # The test recipe starts nextest through the quarantine exclusion, which reads these.
        # Omit workspace-only [[profile.ci.overrides]] blocks whose binary_id(...) targets this
        # miniature single-crate fixture does not build (nextest refuses unmatched binary_ids).
        nextest_cfg = (ROOT / '.config/nextest.toml').read_text(encoding='utf-8')
        nextest_cfg = re.sub(
            r'\[\[profile\.ci\.overrides\]\]\n(?:(?!\[).*\n)*',
            lambda m: '' if 'binary_id(' in m.group(0) else m.group(0),
            nextest_cfg,
        )
        (repo / '.config/nextest.toml').write_text(nextest_cfg, encoding='utf-8')
        shutil.copyfile(ROOT / 'scripts/devrec_records.py', repo / 'scripts/devrec_records.py')
        shutil.copytree(ROOT / '.config/devrec', repo / '.config/devrec')
        shutil.copytree(ROOT / 'scripts/vendor/devrec', repo / 'scripts/vendor/devrec')
        # An empty quarantine, not this repository's: its identities name binaries this
        # miniature crate does not build, and nextest refuses a `binary_id` that matches none.
        (repo / '.config' / 'test-quarantine.json').write_text(
            '{"schema": "af.test-quarantine/1", "tests": {}}\n')
        shutil.copyfile(ROOT / 'rust-toolchain.toml', repo / 'rust-toolchain.toml')
        # Use the actual Makefile test recipe; other gate stages do not apply to
        # this miniature crate. The production check target is not modified.
        makefile = (ROOT / 'Makefile').read_text()
        # Retain both targets and the runner conditionals, independent of release comments.
        recipe = MAKE_FIXTURE.test_recipe(makefile)
        probe_recipe = makefile.split('review-kernel-container-probes:\n', 1)[1].split(
            '\n\n', 1)[0].splitlines()[-1]
        (repo / 'Full.mk').write_text(makefile)
        (repo / 'Makefile').write_text(NL.join([
            'ifeq ($(FULL_ROUTE),1)', 'include Full.mk',
            'CI_STEP = python3 scripts/fixture-step.py',
            # These unrelated stand-in suites produce no base evidence. Keep their unused
            # shell arguments simple; the real nextest reports still exercise the quoted path.
            'BASE_EVIDENCE = unused-fixture-evidence', 'else',
            'TEST_RUNNER = nextest', 'TEST_THREADS = 4',
            'CI_STEP = python3 scripts/ci-step.py',
            'check: $(if $(PROBE_ONLY),native-probe-store,test)', recipe,
            # Only the native recipe applies to this miniature crate; keep its exact selector.
            'native-probe-store:', probe_recipe, 'endif', '']))
        # Keep the production full graph and its build/test receipt commands. Unrelated
        # preflight/lint/Python/feature suites are no-ops, avoiding a nested real gate.
        (repo / 'scripts/fixture-step.py').write_text(NL.join([
            'import os, pathlib, subprocess, sys',
            'if sys.argv[3] not in ("test-build", "test"): sys.exit(0)',
            'with pathlib.Path(os.environ["AF_GATE_ROUTE_EVENTS"]).open("a") as f:',
            '    f.write(sys.argv[3] + "\\n")',
            'sys.exit(subprocess.call([sys.executable, "scripts/ci-step.py", *sys.argv[1:]]))',
            '',
        ]))
        (repo / 'Cargo.toml').write_text(NL.join([
            '[package]', 'name="af-runtime"', 'version="0.1.0"',
            'edition="2021"', '']))
        (repo / 'src/lib.rs').write_text(LIB)
        (repo / 'tests/it.rs').write_text(PROBE)
        # The children's temporary directory is a private one under `base`: under a managed
        # sandbox the platform default (`/var/folders/...`) is not writable, and rustc and
        # cargo fail to create their temporary files without a writable TMPDIR.
        env = {'PATH': os.environ['PATH'], 'LC_ALL': 'C', 'TZ': 'UTC',
               'HOME': str(base / 'home'), 'XDG_CACHE_HOME': str(base / 'cache'),
               'TMPDIR': str(base / 'tmp')}
        # Keep HOME/cache isolated without hiding the installed pinned toolchain
        # from rustup proxies. No ambient compiler flags or wrappers are inherited.
        env['CARGO'] = shutil.which('cargo')
        env['AF_DEVREC_TARGET_DIR'] = (os.environ.get('AF_DEVREC_TARGET_DIR') or os.environ.get('CARGO_TARGET_DIR')
                                       or os.environ.get('AF_CHECK_SCRATCH') or str(ROOT / 'target'))
        for name, default in [('RUSTUP_HOME', '.rustup'), ('CARGO_HOME', '.cargo')]:
            env[name] = os.environ.get(name, str(Path.home() / default))
        Path(env['HOME']).mkdir()
        Path(env['TMPDIR']).mkdir()
        tools = base / 'tools'
        tools.mkdir()
        real_cargo = shutil.which('cargo')
        assert real_cargo
        # The sandbox bodies are stand-ins only in this routing fixture. Assert the exact
        # retained commands; all other Cargo calls execute the actual tiny Rust project.
        sandbox_args = ['test', '--locked', '-p', 'af-sandbox', '--test',
                        'container_probes', '--', '--ignored']
        timeout_args = ['test', '--locked', '-p', 'af-sandbox',
                        'container::tests::a_timed_out_container_is_removed_before_execution_returns',
                        '--', '--ignored', '--exact']
        cargo = tools / 'cargo'
        cargo.write_text(NL.join([
            f'#!{sys.executable}', 'import os, pathlib, sys',
            'args = sys.argv[1:]',
            'if args == ["test", "--locked", "--no-run"] and '
            'os.environ.get("AF_GATE_ROUTE_FAIL") == "build":',
            '    print("controlled compilation failure", file=sys.stderr)',
            '    sys.exit(19)',
            'if "af-sandbox" in args:',
            f'    assert args in ({sandbox_args!r}, {timeout_args!r}), args',
            f'    kind = "sandbox" if args == {sandbox_args!r} else "timeout"',
            '    with pathlib.Path(os.environ["AF_GATE_ROUTE_EVENTS"]).open("a") as f:',
            '        f.write(kind + "\\n")',
            '    if os.environ.get("AF_GATE_ROUTE_FAIL") == kind:',
            '        print("controlled missing container runtime" if kind == "sandbox" else',
            '              "controlled timeout cleanup failure", file=sys.stderr)',
            '        sys.exit(23)',
            '    sys.exit(0)',
            f'os.execv({real_cargo!r}, [{real_cargo!r}, *args])', '',
        ]))
        cargo.chmod(0o755)
        env['PATH'] = str(tools) + os.pathsep + env['PATH']
        env['TEST_THREADS'] = '4'
        assert run(['cargo', 'generate-lockfile', '--offline'], repo, env).returncode == 0
        paths = [repo, *repo.rglob('*')]
        try:
            for p in paths:
                p.chmod(0o555 if p.is_dir() else 0o444)
            before = manifest(repo)
            # Explicitly prove that filesystem permissions enforce the seal.
            try:
                (repo / 'forbidden-write').write_text('must fail')
            except PermissionError:
                pass
            else:
                raise AssertionError('read-only fixture not enforced (run unprivileged)')
            target = Path(env['XDG_CACHE_HOME']) / 'af/gate-target'
            for index, (label, extra, passes, flaky, failed, rerun, failed_count) in enumerate(
                    SCENARIOS):
                selected = dict(env)
                for name, value in extra.items():
                    if value is None:
                        crowd = base / f'crowd-{index}'
                        crowd.mkdir()
                        value = str(crowd)
                    selected[name] = value
                report = base / f'report-{index}.jsonl'
                selected['AF_CHECK_REPORT'] = str(report)
                result = run(['bash', 'scripts/verify.sh'], repo, selected)
                assert (result.returncode == 0) == passes, label
                # The gate ends with the slow-test summary of the JUnit nextest just wrote: the
                # parallel run's, whose failures the rerun may have forgiven.
                tail = result.stdout[result.stdout.rindex('gate step timings: '):]
                assert f'{NL}### Test time: {4 + MANY} tests in ' in tail, (label, tail)
                assert (f'{NL}Failed tests:{NL}' in tail) == (label != 'passing'), (label, tail)
                full = lambda names: [f'af-runtime {name}' for name in names]
                assert ((f'{NL}flaky: ' + ', '.join(full(flaky)) + NL) in result.stdout) == \
                    bool(flaky), (label, result.stdout)
                if rerun == 'isolated' and failed:
                    assert f'{NL}failed twice: {", ".join(full(failed))}{NL}' in result.stdout, (
                        label, result.stdout)
                lines = report_lines(report)
                assert [(line['record'], line.get('label'), line.get('stage'))
                        for line in lines] == [('step', 'test-build', 'build'),
                                               ('step', 'test', 'tests'),
                                               ('tests', None, None)], (label, lines)
                assert all(line['schema'] == 'af.check-report/1' for line in lines), lines
                tests = lines[2]
                assert tests['test_threads'] == 4, tests
                assert tests['rerun'] == rerun, (label, tests)
                assert tests['failed_count'] == failed_count, (label, tests)
                assert sorted(tests['failed']) == sorted(full(failed)), (label, tests)
                assert tests['flaky'] == [{'name': name, 'parallel': 'failed',
                                           'isolated': 'passed'} for name in full(flaky)], (
                    label, tests)
                assert lines[1]['exit_code'] == (0 if passes else 100), (label, lines)
                assert manifest(repo) == before
                assert not (repo / 'target').exists()
                assert not list(target.rglob('store.toml'))
            runs = sorted(target.glob('nextest-reports/run-*'))
            assert len(runs) == len(SCENARIOS), runs
            reports = [run / 'store/ci/junit.xml' for run in runs]
            cases = [ET.parse(p).findall('.//testcase') for p in reports]
            assert all(len(c) == 4 + MANY for c in cases), cases
            failures = sorted(sum(c.find('failure') is not None for c in cs) for cs in cases)
            assert failures == [0, 1, 1, 2, MANY], failures
            # Every isolated rerun ran exactly the one test it names, alone.
            isolated = sorted(target.glob('nextest-reports/run-*/isolated-*/store/ci/junit.xml'))
            assert len(isolated) == 4, isolated
            assert all(len(ET.parse(p).findall('.//testcase')) == 1 for p in isolated)
            # Reproduce the native gate's read-only source condition with the production
            # probe recipe. verify.sh/gate-owner.py supply the report store and supervision.
            marker = base / 'native-probe-executed'
            probe_report = base / 'native-probe-report.jsonl'
            selected = dict(env, PROBE_ONLY='1', AF_GATE_PROBE_MARKER=str(marker),
                            AF_CHECK_REPORT=str(probe_report))
            result = run(['bash', 'scripts/verify.sh'], repo, selected)
            assert result.returncode == 0, result
            assert marker.read_bytes() == b'executed'
            live_runs = set(target.glob('nextest-reports/run-*')) - set(runs)
            assert len(live_runs) == 1, live_runs
            junit = next(iter(live_runs)) / 'repeat-1/store/ci/junit.xml'
            cases = ET.parse(junit).findall('.//testcase')
            assert [(c.get('classname'), c.get('name')) for c in cases] == [
                ('af-runtime::it', PROBE_NAME)], cases
            assert not any(c.find('failure') is not None or c.find('skipped') is not None
                           for c in cases)
            marker.unlink()
            result = run(['bash', 'scripts/verify.sh'], repo,
                         dict(selected, AF_GATE_PROBE_FAIL='1'))
            assert result.returncode != 0, result
            assert marker.read_bytes() == b'executed'  # Exactly one failed execution, no retry.
            assert 'isolation rerun:' not in result.stdout
            failure_runs = set(target.glob('nextest-reports/run-*')) - set(runs) - live_runs
            assert len(failure_runs) == 1, failure_runs
            failed_junit = next(iter(failure_runs)) / 'repeat-1/store/ci/junit.xml'
            cases = ET.parse(failed_junit).findall('.//testcase')
            assert len(cases) == 1 and cases[0].find('failure') is not None, cases
            assert manifest(repo) == before and not (repo / 'target').exists()
            assert not list(target.rglob('store.toml'))
            check_full_route(repo, base, env, before)
            print('PASS: real verify entry, sealed source, external JUnit, failure propagation, '
                  'config cleanup, test-time summary, isolation rerun of failed tests alone '
                  '(flaky forgiven, failed twice fails, over 25 none rerun), check report lines')
        finally:
            for p in paths:
                p.chmod(0o755 if p.is_dir() else 0o644)
        # The same recipe also works in a writable checkout without gate report variables.
        marker.unlink()
        result = run(['make', 'native-probe-store'], repo,
                     dict(env, AF_GATE_PROBE_MARKER=str(marker)))
        assert result.returncode == 0 and marker.read_bytes() == b'executed', result
        junit = repo / 'target/nextest/ci/junit.xml'
        cases = ET.parse(junit).findall('.//testcase')
        assert [(c.get('classname'), c.get('name')) for c in cases] == [
            ('af-runtime::it', PROBE_NAME)], cases
        # A removed/renamed exact test must fail rather than claim empty coverage.
        marker.unlink()
        command = ['make', '-n', 'native-probe-store']
        recipe = subprocess.check_output(command, cwd=repo, env=env, text=True)
        command = shlex.split(recipe.replace(PROBE_NAME, 'retired_native_probe'))
        result = run(command, repo, dict(env, AF_GATE_PROBE_MARKER=str(marker)))
        assert result.returncode == 4 and not marker.exists(), result  # nextest NO_TESTS_RUN
        snapshot = 'sha256:' + 'a' * 64
        focused = dict(env, AF_FOCUSED_TEST_EVIDENCE='1', AF_CHECK_SOURCE_SNAPSHOT=snapshot)
        for name, settings in [('always_passes', {}), ('controlled_failure', {'AF_STORE_TEST_FAIL': '1'}),
                               ('retired', {})]:
            expression = f'test(={name})'
            result = run([sys.executable, 'scripts/nextest-gate.py', '--workspace', '--locked',
                          '--profile', 'ci', '--no-tests', 'fail', '-E', expression],
                         repo, dict(focused, **settings))
            records = [json.loads(line.removeprefix('test evidence ')) for line in result.stdout.splitlines()
                       if line.startswith('test evidence ')]
            assert records, result
            row = records[0]
            assert row['snapshot_id'] == snapshot and expression in row['argv'], row
            assert row['assertions'] == 'unobserved', row
            if name == 'retired':
                assert result.returncode != 0 and not row['cases'], row
                assert row['junit'] in ('empty', 'missing'), row
            else:
                outcome = 'failed' if settings else 'passed'
                assert (result.returncode == 0) == (not settings), result
                assert row['counts'][outcome] == 1 and row['filtered_or_ignored'] > 0, row
                assert row['cases'] == [['af-runtime', name, outcome]], row
                assert row['selected_without_case'] == 0, row
        check_chunked_evidence(repo, base, env)
        print('PASS: exact native probe recipe executes on sealed and writable sources; '
              'gate-owned JUnit records execution; failed proof runs once; obsolete selection fails')


if __name__ == '__main__':
    main()
