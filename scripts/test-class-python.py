#!/usr/bin/env python3
"""Run an existing script unchanged, recording real unittest cases when it uses unittest.
Scripts without unittest retain only ci-step evidence; no synthetic passed test is invented.
"""
import argparse
import importlib.util
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import time
import unittest
import xml.etree.ElementTree as ET

sys.dont_write_bytecode = True

OUTER_GATE_SCRUB_ENV = (
    'AF_GATE_NEXTEST_TARGET',
    'AF_GATE_NEXTEST_RUN',
    'AF_GATE_DIAGNOSTICS_DIR',
    'AF_FOCUSED_TEST_EVIDENCE',
    'AF_GATE_TEST_REPORT',
    'AF_CHECK_REPORT',
    'GITHUB_STEP_SUMMARY',
)


def scrub_outer_gate_env():
    """Remove outer gate/CI reporting and target variables from Python test children so
    unit tests cannot inherit or mutate the live CI job's summary or report targets."""
    for key in OUTER_GATE_SCRUB_ENV:
        os.environ.pop(key, None)


def collect_test_ids(suite):
    ids = []
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            ids.extend(collect_test_ids(item))
        else:
            ids.append(item.id())
    return ids


def load_module(script_path):
    spec = importlib.util.spec_from_file_location('_class_python_target', str(script_path))
    module = importlib.util.module_from_spec(spec)
    sys.modules[module.__name__] = module
    spec.loader.exec_module(module)
    return module


def run_single(script, output, names=None):
    Path(output).parent.mkdir(parents=True, exist_ok=True)
    Path(output).unlink(missing_ok=True)
    records = []
    started = time.monotonic()
    original = unittest.TextTestRunner

    class Result(unittest.TextTestResult):
        def startTest(self, test):
            self.clock = time.monotonic()
            self.record = {'name': test.id(), 'classname': script}
            self.outcome = None
            super().startTest(test)

        def addFailure(self, test, err):
            self.outcome = 'failure'
            super().addFailure(test, err)

        def addSuccess(self, test):
            self.outcome = 'passed'
            super().addSuccess(test)

        def addError(self, test, err):
            self.outcome = 'error'
            super().addError(test, err)

        def addSkip(self, test, reason):
            self.outcome = 'skipped'
            super().addSkip(test, reason)

        def addExpectedFailure(self, test, err):
            self.outcome = 'skipped'
            super().addExpectedFailure(test, err)

        def addUnexpectedSuccess(self, test):
            self.outcome = 'failure'
            super().addUnexpectedSuccess(test)

        def addSubTest(self, test, subtest, err):
            if err is not None:
                self.outcome = 'failure'
            super().addSubTest(test, subtest, err)

        def stopTest(self, test):
            self.record['time'] = str(time.monotonic() - self.clock)
            if self.outcome is not None:
                records.append((self.record, self.outcome))
            super().stopTest(test)

    class Runner(original):
        resultclass = Result

    unittest.TextTestRunner = Runner
    unittest.runner.TextTestRunner = Runner
    script_path = Path(__file__).with_name(script)
    try:
        if names is not None:
            module = load_module(script_path)
            suite = unittest.defaultTestLoader.loadTestsFromNames(names, module)
            result = Runner(verbosity=1).run(suite)
            if not result.wasSuccessful():
                sys.exit(1)
        else:
            sys.argv = [str(script_path)]
            runpy.run_path(sys.argv[0], run_name='__main__')
    finally:
        if records:
            root = ET.Element('testsuites', time=str(time.monotonic() - started), tests=str(len(records)))
            suite = ET.SubElement(root, 'testsuite', name=script)
            for attributes, outcome in records:
                case = ET.SubElement(suite, 'testcase', attributes)
                if outcome != 'passed':
                    ET.SubElement(case, outcome)
            ET.ElementTree(root).write(output, encoding='unicode')


def run_sharded(script, output, workers):
    script_path = Path(__file__).with_name(script)
    saved_argv = sys.argv
    saved_main = unittest.main
    sys.argv = [str(script_path)]
    unittest.main = lambda *a, **kw: None
    try:
        module = load_module(script_path)
    finally:
        unittest.main = saved_main
        sys.argv = saved_argv
    prefix = module.__name__ + '.'
    test_ids = [
        tid[len(prefix):] if tid.startswith(prefix) else tid
        for tid in collect_test_ids(unittest.defaultTestLoader.loadTestsFromModule(module))
    ]
    if len(test_ids) <= 4 or workers <= 1:
        return run_single(script, output)

    slow_order = (
        'ReleaseCLI.test_two_next_patch_rcs_and_explicit_stable_have_separate_runs',
        'ReleaseCLI.test_ambiguous_effects_reconcile_without_duplicate_prs',
        'ReleaseCLI.test_complete_roster_and_exact_plan_fail_closed',
        'ReleaseCLI.test_exact_ci_evidence_and_additional_formal_checks',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_0',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_1',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_2',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_3',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_4',
        'ReleaseCLI.test_declared_schema_identity_is_required_with_rebound_capabilities_5',
        'ReleaseCLI.test_current_contracts_and_captured_authority_are_required_0',
        'ReleaseCLI.test_current_contracts_and_captured_authority_are_required_1',
        'ReleaseCLI.test_current_contracts_and_captured_authority_are_required_2',
        'ReleaseCLI.test_current_contracts_and_captured_authority_are_required_3',
        'ReleaseCLI.test_draft_incomplete_wrong_source_and_signature_refusals',
        'ReleaseCLI.test_one_full_invocation_waits_for_labeled_plan_after_opened_fast',
        'ReleaseCLI.test_one_real_invocation_drives_checks_merge_and_signed_publication',
        'ReleaseCLI.test_release_observation_refuses_partial_missing_duplicate_and_over_budget',
    )
    id_set = set(test_ids)
    slow_set = set(slow_order)
    ordered = [tid for tid in slow_order if tid in id_set] + [
        tid for tid in sorted(test_ids) if tid not in slow_set
    ]
    shards = [[] for _ in range(min(workers, len(ordered)))]
    for index, tid in enumerate(ordered):
        shards[index % len(shards)].append(tid)

    Path(output).parent.mkdir(parents=True, exist_ok=True)
    Path(output).unlink(missing_ok=True)
    started = time.monotonic()
    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        procs = []
        for idx, shard in enumerate(shards):
            shard_file = tmp_dir / f'shard-{idx}.txt'
            shard_xml = tmp_dir / f'shard-{idx}.xml'
            shard_file.write_text('\n'.join(shard) + '\n')
            proc = subprocess.Popen(
                [sys.executable, __file__, '--tests-file', str(shard_file), script, str(shard_xml)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            procs.append((proc, shard_xml))

        failed = False
        all_cases = []
        for proc, shard_xml in procs:
            stdout, stderr = proc.communicate()
            if proc.returncode != 0:
                failed = True
                if stdout:
                    sys.stdout.write(stdout)
                if stderr:
                    sys.stderr.write(stderr)
            if shard_xml.is_file():
                tree = ET.parse(shard_xml)
                all_cases.extend(tree.findall('.//testcase'))

        if all_cases:
            root = ET.Element('testsuites', time=str(time.monotonic() - started), tests=str(len(all_cases)))
            suite = ET.SubElement(root, 'testsuite', name=script)
            for case in all_cases:
                suite.append(case)
            ET.ElementTree(root).write(output, encoding='unicode')

        if failed:
            sys.exit(1)


def main():
    scrub_outer_gate_env()
    parser = argparse.ArgumentParser(add_help=False)
    selectors = parser.add_mutually_exclusive_group()
    selectors.add_argument('--tests-file')
    selectors.add_argument('--test', action='append')
    args, rest = parser.parse_known_args()
    if len(rest) != 2:
        raise SystemExit(f'usage: {sys.argv[0]} [--tests-file PATH | --test NAME ...] SCRIPT OUTPUT')
    script, output = rest
    sharded_scripts = {
        'test-dev-release.py',
        'test-test-classes.py',
        'test-release-contract.py',
        'test-af-pin.py',
    }
    if args.tests_file is None and args.test is None and Path(script).name in sharded_scripts:
        workers = min(4, os.cpu_count() or 1)
        if workers > 1:
            run_sharded(script, output, workers)
            return
    names = args.test
    if args.tests_file is not None:
        names = [line.strip() for line in Path(args.tests_file).read_text().splitlines() if line.strip()]
    if names == []:
        raise SystemExit('empty unittest selection')
    run_single(script, output, names)


if __name__ == '__main__':
    main()
