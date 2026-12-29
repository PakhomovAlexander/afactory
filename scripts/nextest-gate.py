#!/usr/bin/env python3
"""Give every nextest run a private report store, outside sealed sources when verify.sh selects
a target, and report the JUnit that run wrote.

    nextest-gate.py [--repeat N] [--filterset-file PATH] [--strict-flakes]
                    [--diagnostics-dir PATH] [--offline] NEXTEST_RUN_ARGUMENTS...

A gate run reruns the tests that failed in its parallel run once each, alone, before it fails
(ADR-0124): one at a time, with no other test alive. A test that passes alone is reported
`flaky` with both outcomes and does not fail an ordinary gate; under `--strict-flakes`
(automatically enabled for all release and merge-group contexts), isolated reruns run for
diagnostics only and any parallel failure exits 100. First-failure JUnit and structured flake
evidence are preserved under `<diagnostics-dir>/diagnostics/first-failure/` so authoritative
top-level JUnit discovery never confuses diagnostic artifacts with primary shard outputs. The
rerun is bounded: more than 25 failed tests, or 15 minutes of reruns, and the gate fails with
the whole list. When `AF_CHECK_REPORT` names a file, as a Task check sets it, the run appends
one `af.check-report/1` tests line to it: the thread count, what failed and what was flaky.
Under verify.sh those lines go to AF_GATE_TEST_REPORT in the gate's private run directory;
ci-step.py folds them into one tests record when the gate ends.

`--filterset-file PATH` reads the exact nextest filter from retained class evidence, so the
reported command stays bounded without truncating the selection. It becomes `-E` before nextest
runs, including before isolation reruns replace the original selection.

`--repeat N` runs the same selection N times in a row instead, each a whole parallel run, and
stops at the first that fails; it never reruns anything, because its purpose is to find the
flakes the rerun would forgive (`make test-repeat`). `--repeat` and `--strict-flakes` are
arguments only, never read from the environment, so no variable left in a shell changes what
`make check` runs."""
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import xml.etree.ElementTree as ET

sys.dont_write_bytecode = True

REPORT = Path(__file__).resolve().parent / 'test-time-report.py'
OFFLINE_WRAPPER = Path(__file__).resolve().parent / 'offline-isolation.py'
# nextest's exit status when tests failed and nothing else did: only then is there a failed set
# to rerun. Any other status (a build that failed, say) stands as it is.
TESTS_FAILED = 100
RERUN_MAX_TESTS = 25
RERUN_MAX_SECONDS = 15 * 60
FLAKE_EVIDENCE_SCHEMA = 'af.flake-evidence/1'
MAX_FAILURE_OUTPUT_CHARS = 8192
# Options that select or schedule tests: an isolated rerun replaces them with its own.
SELECTION_OPTIONS = ('--test-threads', '-j', '-E', '--filterset', '--filter-expr', '--partition')
# Non-authoritative isolation paths (B9 / B3): nested synthetic fixture JUnit outputs and
# first-failure diagnostic captures stay out of the outer authoritative `out/*.xml` glob.
OUTER_GATE_ACTIVE_ENV = 'AF_GATE_OUTER_ACTIVE'
NESTED_FIXTURES_DIR_ENV = 'AF_NESTED_FIXTURE_JUNIT_DIR'
DIAGNOSTICS_DIR_ENV = 'AF_GATE_DIAGNOSTICS_DIR'
OUTER_GATE_SCRUB_ENV = (
    'AF_GATE_NEXTEST_TARGET',
    'AF_GATE_NEXTEST_RUN',
    'AF_GATE_DIAGNOSTICS_DIR',
    'AF_FOCUSED_TEST_EVIDENCE',
    'AF_GATE_TEST_REPORT',
    'AF_CHECK_REPORT',
    'GITHUB_STEP_SUMMARY',
)


def is_nested_gate(env=None):
    """Return True when running nested inside an outer gate/class invocation."""
    source = os.environ if env is None else env
    return source.get(OUTER_GATE_ACTIVE_ENV) == '1'


def nested_fixture_reports_dir(env=None):
    """When running nested inside an outer gate/class run, isolate synthetic fixture JUnit
    under `AF_NESTED_FIXTURE_JUNIT_DIR` (e.g. `out/nested-fixtures/`), or a private temporary
    directory if `AF_GATE_OUTER_ACTIVE=1` is set without `AF_NESTED_FIXTURE_JUNIT_DIR`, so
    nested runs never fail open into outer shared JUnit or outer `out/*.xml`."""
    source = os.environ if env is None else env
    if not is_nested_gate(source):
        return None
    directory = source.get(NESTED_FIXTURES_DIR_ENV, '').strip()
    if directory:
        return Path(directory).resolve()
    tmp_root = source.get('TMPDIR', '').strip() or None
    return Path(tempfile.mkdtemp(prefix='af-nested-fixtures-', dir=tmp_root)).resolve()


def child_env(base_env=None, nested_dir=None):
    """Environment for child test processes so nested gate invocations isolate their JUnit,
    absolutize relative nested paths once against the outer cwd, and never inherit outer gate
    targets, diagnostics, reports, focused-evidence flags, or step summaries."""
    env = dict(os.environ if base_env is None else base_env)
    for key in OUTER_GATE_SCRUB_ENV:
        env.pop(key, None)
    env[OUTER_GATE_ACTIVE_ENV] = '1'
    directory = env.get(NESTED_FIXTURES_DIR_ENV, '').strip()
    if directory:
        env[NESTED_FIXTURES_DIR_ENV] = str(Path(directory).resolve())
    elif nested_dir is not None:
        env[NESTED_FIXTURES_DIR_ENV] = str(Path(nested_dir).resolve())
    else:
        env.pop(NESTED_FIXTURES_DIR_ENV, None)
    return env


def extract_diagnostics_dir(arguments, env=None):
    """Strip optional `--diagnostics-dir` from `arguments` without altering `own_options()`."""
    source = os.environ if env is None else env
    directory, rest, index = None, [], 0
    while index < len(arguments):
        argument = arguments[index]
        if argument == '--':
            rest.extend(arguments[index:])
            break
        if argument == '--diagnostics-dir':
            if index + 1 == len(arguments) or not arguments[index + 1].strip():
                raise SystemExit('nextest-gate.py: --diagnostics-dir needs a path')
            directory, index = arguments[index + 1].strip(), index + 2
            continue
        if argument.startswith('--diagnostics-dir='):
            value = argument.split('=', 1)[1].strip()
            if not value:
                raise SystemExit('nextest-gate.py: --diagnostics-dir needs a path')
            directory, index = value, index + 1
            continue
        rest.append(argument)
        index += 1
    if not directory:
        directory = source.get(DIAGNOSTICS_DIR_ENV, '').strip() or None
    return (Path(directory).resolve() if directory else None), rest


def _first_failure_dir(diagnostics_root):
    """Return the exact first-failure diagnostics directory.

    If `diagnostics_root` already targets `.../diagnostics/first-failure` or a per-invocation
    child `.../diagnostics/first-failure/<label>`, write directly into it so multi-invocation
    classes keep distinct diagnostics without double-nesting. Otherwise isolate files under
    `<diagnostics_root>/diagnostics/first-failure` so authoritative `out/*.xml` discovery
    never sees diagnostic artifacts.
    """
    path = Path(diagnostics_root)
    parts = path.parts
    if len(parts) >= 2 and parts[-2:] == ('diagnostics', 'first-failure'):
        return path
    if len(parts) >= 3 and parts[-3:-1] == ('diagnostics', 'first-failure'):
        return path
    return path / 'diagnostics' / 'first-failure'


def profile(arguments):
    for i, argument in enumerate(arguments):
        if argument in ('--profile', '-P') and i + 1 < len(arguments):
            return arguments[i + 1]
        if argument.startswith('--profile='):
            return argument.split('=', 1)[1]
    return 'default'


def clear(junit):
    """Remove the JUnit this run will write, so an earlier run's report is never this one's.
    Returns why it could not be removed, or None."""
    try:
        junit.unlink()
    except FileNotFoundError:
        pass
    except OSError as error:
        return f'cannot remove the earlier JUnit at {junit}: {error}'
    return None


def warn(message):
    try:
        print(f'warning: {message}', file=sys.stderr, flush=True)
    except BaseException:
        pass


def report(junit, stale, write_summary=True):
    """Print the slow-test summary of the run that just ended. It never changes the run's
    exit status: a missing, earlier or unreadable JUnit is a warning."""
    try:
        if stale:
            raise RuntimeError(stale)
        if not junit.is_file():
            raise RuntimeError(f'nextest wrote no JUnit at {junit}')
        result = subprocess.run([sys.executable, str(REPORT), 'summary', str(junit)],
                                capture_output=True, text=True, timeout=120)
        if result.returncode != 0:
            raise RuntimeError(result.stderr.strip() or f'exit {result.returncode}')
        print(result.stdout, end='', flush=True)
        summary = os.environ.get('GITHUB_STEP_SUMMARY') if write_summary else None
        if summary:
            with Path(summary).open('a') as stream:
                stream.write(result.stdout)
    except BaseException as error:  # Whatever went wrong, the suite's status stands.
        warn(f'no test-time report: {error}')


@contextmanager
def locked(lock):
    """Hold an exclusive lock on `lock` while the shared JUnit changes state, so concurrent runs
    clear, publish or retract it one at a time. The kernel drops it if this process dies."""
    lock.parent.mkdir(parents=True, exist_ok=True)
    with lock.open('a') as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(stream, fcntl.LOCK_UN)


def publish(junit, path):
    """Copy this run's JUnit to the shared path CI uploads, replacing it in one rename so a
    reader never sees half of it. Returns why it could not, or None."""
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        handle, partial = tempfile.mkstemp(prefix='.junit-', dir=path.parent)
        os.close(handle)
        try:
            shutil.copyfile(junit, partial)
            os.replace(partial, path)
        finally:
            Path(partial).unlink(missing_ok=True)
    except Exception as error:
        return f'cannot publish this run\'s JUnit to {path}: {error}'
    return None


def settle(junit, shared, lock):
    """Leave the shared path in this run's final state under the lock: its JUnit, or nothing if
    it wrote none or the copy failed. The run that settles last decides what CI uploads.
    Returns True when the private JUnit is no longer needed."""
    try:
        with locked(lock):
            published = publish(junit, shared) if junit.is_file() else None
            retracted = clear(shared) if published or not junit.is_file() else None
    except Exception as error:
        warn(f'cannot settle {shared}: {error}; this run\'s JUnit stays at {junit}')
        return False
    if retracted:
        warn(retracted)
    if published:
        warn(f'{published}; it stays at {junit}')
    return not published


def run_nextest(command, reports, named, junit, announce, nested=False):
    """Run nextest with a store in a private run directory under `reports` (or `named`), so
    concurrent runs never read or clear each other's JUnit, and print its summary; `announce`
    names the store first. Returns the exit status, the run directory and the run's JUnit."""
    reports.mkdir(parents=True, exist_ok=True)
    if named:
        run = Path(named).resolve()
        run.mkdir(parents=True, exist_ok=True)
    else:
        run = Path(tempfile.mkdtemp(prefix='run-', dir=reports))
    junit = run / 'store' / junit
    stale = clear(junit)
    config = run / 'store.toml'
    try:
        config.write_text('[store]' + chr(10) + 'dir = ' + json.dumps(str(run / 'store')) + chr(10))
        if announce:
            print(f'nextest gate reports: {run / "store"}', flush=True)
        invocation = command + ['--tool-config-file', f'af-gate:{config}']
        env = child_env(nested_dir=reports if nested else (reports / 'nested-fixtures'))
        if not nested and os.getenv('AF_FOCUSED_TEST_EVIDENCE') == '1':
            from gate_test_evidence import record
            selected = filtered = filtered_binaries = None
            with subprocess.Popen(invocation, stderr=subprocess.PIPE, env=env) as process:
                # Stream diagnostics unchanged. Bound each read even if a test emits a
                # line without newlines. nextest's Starting line counts skipped selections.
                for line in iter(lambda: process.stderr.readline(8192), b''):
                    sys.stderr.buffer.write(line)
                    sys.stderr.buffer.flush()
                    clean = re.sub(rb'\x1b\[[0-9;]*m', b'', line)
                    match = re.search(rb'^\s*Starting (\d+) tests? across \d+ binar(?:y|ies)'
                                      rb'(?: \(([^()]+) skipped\))?\s*$', clean)
                    if match and selected is None:
                        selected = int(match[1])
                        skipped = match[2] or b''
                        tests = re.search(rb'(\d+) tests?\b', skipped)
                        binaries = re.search(rb'(\d+) binar(?:y|ies)\b', skipped)
                        filtered = int(tests[1]) if tests else 0
                        filtered_binaries = int(binaries[1]) if binaries else 0
                code = process.wait()
            record(invocation, code, None if stale else junit, selected=selected, filtered=filtered,
                   filtered_binaries=filtered_binaries)
        else:
            code = subprocess.call(invocation, env=env)
    finally:
        config.unlink(missing_ok=True)
    report(junit, stale, write_summary=not nested)
    return code, run, junit


def parse_gate_options(arguments):
    """Parse nextest-gate.py's own options and return `(options_dict, nextest_arguments)`."""
    repeat, strict_flakes, diagnostics_dir, offline = None, False, None, False
    rest, index = [], 0
    while index < len(arguments):
        argument = arguments[index]
        if argument == '--':
            rest.extend(arguments[index:])
            break
        if argument == '--repeat':
            if index + 1 == len(arguments):
                raise SystemExit('nextest-gate.py: --repeat needs a whole number of runs')
            repeat, index = arguments[index + 1], index + 2
            continue
        if argument.startswith('--repeat='):
            repeat, index = argument.split('=', 1)[1], index + 1
            continue
        if argument == '--strict-flakes':
            strict_flakes, index = True, index + 1
            continue
        if argument == '--offline':
            offline, index = True, index + 1
            continue
        if argument == '--diagnostics-dir':
            if index + 1 == len(arguments) or not arguments[index + 1].strip():
                raise SystemExit('nextest-gate.py: --diagnostics-dir needs a path')
            diagnostics_dir, index = Path(arguments[index + 1].strip()), index + 2
            continue
        if argument.startswith('--diagnostics-dir='):
            value = argument.split('=', 1)[1].strip()
            if not value:
                raise SystemExit('nextest-gate.py: --diagnostics-dir needs a path')
            diagnostics_dir, index = Path(value), index + 1
            continue
        if argument == '--filterset-file':
            if index + 1 == len(arguments):
                raise SystemExit('nextest-gate.py: --filterset-file needs a path')
            rest.extend(['-E', Path(arguments[index + 1]).read_text()])
            index += 2
            continue
        rest.append(argument)
        index += 1
    if repeat is not None:
        if not repeat.isdigit() or int(repeat) < 1:
            raise SystemExit(f'nextest-gate.py: --repeat takes a whole number of runs, not '
                             f'{repeat!r}')
        repeat = int(repeat)
    return ({'repeat': repeat, 'strict_flakes': strict_flakes,
             'diagnostics_dir': diagnostics_dir, 'offline': offline}, rest)


def own_options(arguments):
    """Return the repeat count and nextest arguments, expanding retained filter files."""
    options, rest = parse_gate_options(arguments)
    return options['repeat'], rest


def wrap_offline(command, offline):
    """Wrap `command` through OS-level offline isolation when `offline` is enabled."""
    if not offline:
        return list(command)
    return [sys.executable, str(OFFLINE_WRAPPER), '--', *command]


def test_threads(arguments):
    """The thread count the run was given, or None when nextest chooses it."""
    for index, argument in enumerate(arguments):
        if argument in ('--test-threads', '-j') and index + 1 < len(arguments):
            value = arguments[index + 1]
        elif argument.startswith('--test-threads='):
            value = argument.split('=', 1)[1]
        else:
            continue
        return int(value) if value.isdigit() and int(value) > 0 else None
    return None


def without_selection(arguments):
    """`arguments` without the options that select or schedule tests."""
    kept, index = [], 0
    while index < len(arguments):
        argument = arguments[index]
        if argument in SELECTION_OPTIONS:
            index += 2
            continue
        if any(argument.startswith(option + '=') for option in SELECTION_OPTIONS):
            index += 1
            continue
        kept.append(argument)
        index += 1
    return kept


def failed_tests(junit):
    """Every (binary, test) the JUnit records as failed, or None when it cannot be read."""
    try:
        root = ET.parse(junit).getroot()
    except (OSError, ET.ParseError):
        return None
    failed = []
    for suite in root.iter('testsuite'):
        for case in suite.iter('testcase'):
            if case.find('failure') is not None or case.find('error') is not None:
                failed.append((case.get('classname') or suite.get('name') or '',
                               case.get('name') or ''))
    return failed


def test_name(test):
    binary, name = test
    return f'{binary} {name}'


def rerun_alone(failed, run_one, clock=time.monotonic, max_tests=RERUN_MAX_TESTS,
                max_seconds=RERUN_MAX_SECONDS):
    """(flaky, failed again or never rerun, rerun state): run each failed test again on its own,
    in order, through `run_one(test, seconds_left)`, which says whether it passed. Above
    `max_tests` nothing reruns; past `max_seconds` the rest does not, and either way the gate
    fails with every test not shown flaky (`over_bound`)."""
    if len(failed) > max_tests:
        return [], list(failed), 'over_bound'
    started = clock()
    flaky, again = [], []
    for index, test in enumerate(failed):
        left = max_seconds - (clock() - started)
        if left <= 0:
            return flaky, again + list(failed[index:]), 'over_bound'
        (flaky if run_one(test, left) else again).append(test)
    return flaky, again, 'isolated'


def run_supervised(command, seconds, env=None):
    """`command`'s exit status, or None when it ran past `seconds` and its process group was
    ended."""
    process = subprocess.Popen(command, start_new_session=True, env=env)
    try:
        return process.wait(timeout=seconds)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()
        return None


def failed_test_details(junit):
    """Map `(binary, test)` -> `{'message': str, 'output': str}` from a failing JUnit XML."""
    try:
        root = ET.parse(junit).getroot()
    except (OSError, ET.ParseError):
        return {}
    details = {}
    for suite in root.iter('testsuite'):
        for case in suite.iter('testcase'):
            node = case.find('failure')
            if node is None:
                node = case.find('error')
            if node is None:
                continue
            key = (case.get('classname') or suite.get('name') or '', case.get('name') or '')
            parts = [node.text or '', case.findtext('system-out') or '',
                     case.findtext('system-err') or '']
            combined = '\n'.join(part for part in parts if part)
            if len(combined) > MAX_FAILURE_OUTPUT_CHARS:
                combined = combined[:MAX_FAILURE_OUTPUT_CHARS]
            details[key] = {'message': node.get('message') or '', 'output': combined}
    return details


def preserve_first_failure_junit(junit, diagnostics_root):
    """Copy initial failing JUnit to `<diagnostics_root>/diagnostics/first-failure/junit.xml`
    (or directly under `diagnostics_root` when it already targets `diagnostics/first-failure`).

    Keeping diagnostic artifacts inside a dedicated subdirectory ensures authoritative top-level
    JUnit discovery (`out.glob('*.xml')`) never treats first-failure evidence as a shard result.
    """
    if junit is None or not Path(junit).is_file():
        return None
    destination = _first_failure_dir(diagnostics_root) / 'junit.xml'
    error = publish(Path(junit), destination)
    if error:
        warn(f'cannot preserve first-failure JUnit: {error}')
        return None
    return destination


def write_flake_evidence(diagnostics_root, *, threads, failed, flaky, again, rerun,
                         strict_flakes, exit_code, details, first_failure_junit):
    """Atomically write structured first-failure & flake diagnostics to
    `<diagnostics_root>/diagnostics/first-failure/flake-evidence.json` (or directly under
    `diagnostics_root` when it already targets `diagnostics/first-failure`)."""
    destination = _first_failure_dir(diagnostics_root) / 'flake-evidence.json'
    payload = {
        'schema': FLAKE_EVIDENCE_SCHEMA,
        'strict_flakes': bool(strict_flakes),
        'exit_code': exit_code,
        'test_threads': threads or os.cpu_count() or 1,
        'rerun': rerun,
        'first_failure_junit': first_failure_junit.name if first_failure_junit else None,
        'parallel_failed': [test_name(test) for test in failed],
        'flaky': [{
            'binary': test[0],
            'test': test[1],
            'name': test_name(test),
            'parallel': 'failed',
            'isolated': 'passed',
            'message': details.get(test, {}).get('message', ''),
            'output': details.get(test, {}).get('output', ''),
        } for test in flaky],
        'failed_twice': [test_name(test) for test in again],
    }
    try:
        destination.parent.mkdir(parents=True, exist_ok=True)
        handle, partial = tempfile.mkstemp(prefix='.flake-evidence-', dir=destination.parent)
        os.close(handle)
        try:
            Path(partial).write_text(json.dumps(payload, indent=2, sort_keys=True) + '\n',
                                     encoding='utf-8')
            os.replace(partial, destination)
        finally:
            Path(partial).unlink(missing_ok=True)
    except OSError as error:
        warn(f'cannot write flake evidence to {destination}: {error}')
        return None
    return destination


def isolated_runner(arguments, run, *, offline=False, nested=False):
    """`run_one` for `rerun_alone`: one nextest run of exactly `test`, one thread, with its own
    report store below `run`. It passed only if nextest exited 0 and recorded exactly that one
    test, passing."""
    base = wrap_offline(
        ['cargo', 'nextest', 'run', *without_selection(arguments), '--test-threads', '1'],
        offline,
    )
    junit = Path(profile(arguments)) / 'junit.xml'
    counter = iter(range(1, RERUN_MAX_TESTS + 1))

    def run_one(test, seconds):
        binary, name = test
        directory = run / f'isolated-{next(counter)}'
        store = directory / 'store'
        config = directory / 'store.toml'
        directory.mkdir(parents=True, exist_ok=True)
        config.write_text('[store]' + chr(10) + 'dir = ' + json.dumps(str(store)) + chr(10))
        print(f'isolation rerun: {test_name(test)}', flush=True)
        invocation = base + ['-E', f'binary_id(={binary}) & test(={name})',
                             '--tool-config-file', f'af-gate:{config}']
        try:
            code = run_supervised(
                invocation,
                seconds,
                env=child_env(nested_dir=run.parent if nested else (run.parent / 'nested-fixtures')),
            )
        finally:
            config.unlink(missing_ok=True)
        cases = failed_tests(store / junit)
        if not nested and os.getenv('AF_FOCUSED_TEST_EVIDENCE') == '1':
            from gate_test_evidence import record
            record(invocation, code, store / junit, selected=1)
        try:
            recorded = len(ET.parse(store / junit).getroot().findall('.//testcase'))
        except (OSError, ET.ParseError):
            recorded = 0
        return code == 0 and cases == [] and recorded == 1

    return run_one


def report_tests(threads, failed, flaky, rerun):
    """Append the run's tests line to the gate's private spool, or directly to
    `AF_CHECK_REPORT` outside verify.sh; a write failure warns without changing status."""
    path = os.environ.get('AF_GATE_TEST_REPORT') or os.environ.get('AF_CHECK_REPORT')
    if not path:
        return
    record = {'schema': 'af.check-report/1', 'record': 'tests',
              'test_threads': threads or os.cpu_count() or 1, 'failed_count': len(failed),
              'failed': [test_name(test) for test in failed[:100]],
              'flaky': [{'name': test_name(test), 'parallel': 'failed', 'isolated': 'passed'}
                        for test in flaky],
              'rerun': rerun}
    try:
        with Path(path).open('a') as stream:
            stream.write(json.dumps(record, sort_keys=True) + chr(10))
    except OSError as error:
        warn(f'cannot append the test run to {path}: {error}')


def settle_failures(code, arguments, run, junit, *, strict_flakes=False, diagnostics_dir=None,
                    offline=False, nested=False):
    """The gate's status once the tests that failed in parallel (exit `code`) ran again alone,
    with what it printed and reported.

    First-failure JUnit and structured flake evidence are written under
    `<diagnostics_dir>/diagnostics/first-failure/` (or directly under `diagnostics_dir` when it
    already targets `diagnostics/first-failure`), defaulting to `AF_GATE_DIAGNOSTICS_DIR` for
    outer runs or `run`. Under `strict_flakes=True`, isolated reruns run for diagnostics only
    and any parallel failure returns exit status 100 (`TESTS_FAILED`).
    """
    threads = test_threads(arguments)
    if code == 0:
        if not nested:
            report_tests(threads, [], [], 'not_needed')
        return 0
    failed = failed_tests(junit) if code == TESTS_FAILED else None
    if not failed:
        if not nested:
            report_tests(threads, [], [], 'not_run')
        return code
    if diagnostics_dir is not None:
        diag_root = Path(diagnostics_dir)
    elif not nested:
        env_diag = os.environ.get(DIAGNOSTICS_DIR_ENV, '').strip()
        diag_root = Path(env_diag).resolve() if env_diag else Path(run)
    else:
        diag_root = Path(run)
    first_failure_junit = preserve_first_failure_junit(junit, diag_root)
    details = failed_test_details(junit)
    if len(failed) > RERUN_MAX_TESTS:
        print(f'isolation rerun: {len(failed)} tests failed, more than the {RERUN_MAX_TESTS} '
              f'it reruns; none ran again', flush=True)
    else:
        print(f'isolation rerun: {len(failed)} failed in the parallel run; each runs again '
              f'alone', flush=True)
    flaky, again, rerun = rerun_alone(
        failed, isolated_runner(arguments, run, offline=offline, nested=nested)
    )
    if flaky:
        print('flaky: ' + ', '.join(test_name(test) for test in flaky), flush=True)
    if again:
        verb = 'failed twice' if rerun == 'isolated' else 'failed'
        print(f'{verb}: ' + ', '.join(test_name(test) for test in again), flush=True)
    if rerun == 'over_bound' and len(failed) <= RERUN_MAX_TESTS:
        print(f'isolation rerun: stopped at its {RERUN_MAX_SECONDS // 60}-minute bound',
              flush=True)
    if strict_flakes and (flaky or again):
        if flaky and not again:
            print('strict-flakes: failing gate (exit 100) because parallel failure(s) passed '
                  'only in isolation: ' + ', '.join(test_name(test) for test in flaky),
                  flush=True)
        final_code = TESTS_FAILED
    else:
        final_code = 0 if not again else code
    write_flake_evidence(diag_root, threads=threads, failed=failed, flaky=flaky, again=again,
                         rerun=rerun, strict_flakes=strict_flakes, exit_code=final_code,
                         details=details, first_failure_junit=first_failure_junit)
    if not nested:
        report_tests(threads, again, flaky, rerun)
    return final_code


def repeat_runs(repeat, command, reports, named_run, junit_name, announce, nested=False):
    """Run nextest `repeat` times in a row, each a whole run with its own store, stopping at the
    first that fails. Returns the status, the last run directory and its JUnit."""
    for index in range(1, repeat + 1):
        print(f'repeat: run {index} of {repeat}', flush=True)
        directory = Path(named_run) / f'repeat-{index}' if named_run else None
        code, run, junit = run_nextest(command, reports, directory, junit_name, announce,
                                       nested=nested)
        if code != 0:
            failed = failed_tests(junit) or []
            names = ', '.join(test_name(test) for test in failed) or f'exit {code}'
            print(f'repeat: run {index} of {repeat} failed: {names}', flush=True)
            return code, run, junit
        if not named_run and index < repeat:
            shutil.rmtree(run, ignore_errors=True)
    print(f'repeat: all {repeat} runs passed', flush=True)
    return 0, run, junit


def main():
    options, arguments = parse_gate_options(sys.argv[1:])
    repeat = options['repeat']
    strict_flakes = options['strict_flakes']
    diagnostics_dir = options['diagnostics_dir']
    offline = options['offline']
    if diagnostics_dir is None:
        env_diag = os.environ.get(DIAGNOSTICS_DIR_ENV, '').strip()
        if env_diag:
            diagnostics_dir = Path(env_diag).resolve()
    command = wrap_offline(['cargo', 'nextest', 'run', *arguments], offline)
    junit = Path(profile(arguments)) / 'junit.xml'
    target = os.environ.get('AF_GATE_NEXTEST_TARGET')
    if is_nested_gate():
        # Nested synthetic fixture invocation inside an outer gate/class run: keep every
        # JUnit artifact strictly inside `AF_NESTED_FIXTURE_JUNIT_DIR` (or a private fallback
        # temp directory when unset) and never touch the outer workspace's shared
        # `target/nextest/<profile>/junit.xml`, inherited gate target, or outer gate
        # report/summary/focused-evidence streams.
        # Remove passing nested run directories immediately so they do not accumulate; retain
        # failing nested runs for inspection until the next `run_class` cleans `out/nested-fixtures/`.
        ephemeral_nested = not os.environ.get(NESTED_FIXTURES_DIR_ENV, '').strip()
        nested_dir = nested_fixture_reports_dir()
        try:
            if repeat:
                code, run, _ = repeat_runs(repeat, command, nested_dir, None, junit, False, nested=True)
                if code == 0:
                    shutil.rmtree(run, ignore_errors=True)
                return code
            code, run, junit = run_nextest(command, nested_dir, None, junit, announce=False,
                                           nested=True)
            code = settle_failures(code, arguments, run, junit,
                                   strict_flakes=strict_flakes,
                                   diagnostics_dir=run / 'diagnostics' / 'first-failure',
                                   offline=offline,
                                   nested=True)
            if code == 0:
                shutil.rmtree(run, ignore_errors=True)
            return code
        finally:
            if ephemeral_nested and nested_dir is not None and nested_dir.exists() and not any(nested_dir.iterdir()):
                shutil.rmtree(nested_dir, ignore_errors=True)
    if not target:
        # The default paths are workspace-relative; make runs from the workspace root. The run
        # reports its own JUnit from a private store, then publishes it to nextest's default
        # path, which CI uploads and contributors copy. That path is cleared first, and a run
        # that writes no JUnit clears it again when it ends, so it never holds another run's.
        reports = Path('target/nextest-reports').resolve()
        shared = Path('target/nextest') / junit
        lock = reports / f'{junit.parent}.lock'
        try:
            with locked(lock):
                cleared = clear(shared)
        except Exception as error:
            cleared = f'cannot clear {shared}: {error}'
        if cleared:
            warn(cleared)
        if repeat:
            code, run, junit = repeat_runs(repeat, command, reports, None, junit, False)
        else:
            code, run, junit = run_nextest(command, reports, None, junit, announce=False)
            code = settle_failures(code, arguments, run, junit, strict_flakes=strict_flakes,
                                   diagnostics_dir=diagnostics_dir or reports, offline=offline)
        if settle(junit, shared, lock):
            shutil.rmtree(run, ignore_errors=True)
        return code
    # A unique private directory avoids concurrent report/config collisions; verify.sh names
    # one per gate so its step timings sit beside the store. Reports survive failure for
    # diagnosis; only the temporary tool configuration is removed.
    reports = Path(target).resolve() / 'nextest-reports'
    if repeat:
        code, _, _ = repeat_runs(repeat, command, reports, os.environ.get('AF_GATE_NEXTEST_RUN'),
                                 junit, True)
        return code
    code, run, junit = run_nextest(command, reports, os.environ.get('AF_GATE_NEXTEST_RUN'), junit,
                                   announce=True)
    return settle_failures(code, arguments, run, junit, strict_flakes=strict_flakes,
                           diagnostics_dir=diagnostics_dir, offline=offline)


if __name__ == '__main__':
    code = main()
    sys.exit(code if code >= 0 else 128 - code)
