#!/usr/bin/env python3
"""Unit and contract tests for scripts/ci-negative-drills.py and docs/ci-cutover-checklist.md."""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / 'scripts' / 'ci-negative-drills.py'
CHECKLIST_PATH = REPO_ROOT / 'docs' / 'ci-cutover-checklist.md'


def _load_module():
    spec = importlib.util.spec_from_file_location('ci_negative_drills', SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


DRILLS = _load_module()


class NegativeDrillsContractTests(unittest.TestCase):
    def test_catalog_contains_exact_14_ordered_mandatory_drills(self):
        DRILLS.validate_catalog()
        cat = DRILLS.export_catalog()
        self.assertEqual(cat['schema'], DRILLS.CATALOG_SCHEMA)
        self.assertEqual(cat['total_drills'], 14)
        ids = [d['drill_id'] for d in cat['drills']]
        self.assertEqual(ids, [f'NT-{i:02d}' for i in range(1, 15)])
        all_blockers = {b for d in cat['drills'] for b in d['blockers']}
        for required_blocker in ('B1', 'B2', 'B4', 'B5', 'B7'):
            self.assertIn(required_blocker, all_blockers)

    def test_nt13_macos_host_loss_failover_option_a_option_b_and_rollback(self):
        res = DRILLS.drill_macos_host_loss_failover()
        self.assertTrue(res['passed'])
        self.assertEqual(res['scenarios_verified'], 8)
        self.assertEqual(res['option_a_single_loss_slots'], 4)
        self.assertEqual(len(res['option_b_mixed_host_reprovisioned_slots']), 1)
        self.assertEqual(res['dropped_required_tests'], 0)
        self.assertTrue(res['unwiped_pr_reuse_refused'])
        self.assertEqual(res['rollback_pool'], 'macos-15')

        # Explicitly verify unwiped slot injection inside macos-release fails closed at schedule time too.
        ctrl = DRILLS.MacosReleasePoolController(mode='option_a_dedicated', host_count=3)
        ctrl.hosts['mac-host-01'][0].dirty_from_untrusted = True
        with self.assertRaises(DRILLS.MacosPoolTrustError):
            ctrl.schedule_release_jobs([('macos-native-shard-0', 60.0)])

    def test_nt14_untrusted_pr_three_layer_trust_boundary(self):
        res = DRILLS.drill_untrusted_pr_trust_boundary()
        self.assertTrue(res['passed'])
        self.assertEqual(res['cases_verified'], 7)

        # Verify orchestration ref drift on workflow_run also fails closed.
        allowed, denials = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': 'c' * 40,
                'trusted_main_sha': 'a' * 40,
            }
        )
        self.assertFalse(allowed)
        self.assertIn('attestation_denied:orchestration_ref_not_pinned_to_trusted_main', denials)

    def test_unittest_selector_runner_fails_closed_on_missing_failing_and_skipped_tests(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            tmp = root / 'tmp'
            scripts = root / 'scripts'
            scripts.mkdir(parents=True)

            # 1. Missing script fails closed.
            res_missing = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/does-not-exist.py',
                tests=('Missing.test_x',),
                tmpdir=tmp,
            )
            self.assertFalse(res_missing['passed'])

            # 2. Passing, failing, and skipped test cases.
            sample = scripts / 'test-sample.py'
            sample.write_text(
                'import unittest\n'
                'class Sample(unittest.TestCase):\n'
                '    def test_ok(self):\n'
                '        self.assertEqual(1 + 1, 2)\n'
                '    def test_fail(self):\n'
                '        self.assertEqual(1, 2)\n'
                '    @unittest.skip("must not pass fail-closed")\n'
                '    def test_skip(self):\n'
                '        pass\n',
                encoding='utf-8',
            )

            res_ok = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_ok',),
                tmpdir=tmp,
            )
            self.assertTrue(res_ok['passed'])
            self.assertEqual(res_ok['tests_run'], 1)
            self.assertEqual(res_ok['skipped'], 0)

            res_fail = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_fail',),
                tmpdir=tmp,
            )
            self.assertFalse(res_fail['passed'])
            self.assertEqual(res_fail['failures'], 1)

            res_skip = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_skip',),
                tmpdir=tmp,
            )
            self.assertFalse(res_skip['passed'])
            self.assertEqual(res_skip['skipped'], 1)

            res_missing_method = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_nonexistent',),
                tmpdir=tmp,
            )
            self.assertFalse(res_missing_method['passed'])

    def test_report_schema_validation_fails_closed_on_tampering(self):
        valid_partial = {
            'schema': DRILLS.REPORT_SCHEMA,
            'generated_at': '2026-12-23T22:00:00Z',
            'mode': 'worktree',
            'head_sha': '0' * 40,
            'total_drills': 1,
            'passed_drills': 1,
            'failed_drills': 0,
            'all_passed': True,
            'drills': [
                {
                    'drill_id': 'NT-13',
                    'blockers': ['B2'],
                    'title': 't',
                    'passed': True,
                    'selectors': [],
                    'builtin': {'drill': 'macos_host_loss_failover', 'passed': True},
                }
            ],
        }
        DRILLS.validate_report(valid_partial, require_all_14=False)
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(valid_partial, require_all_14=True)

        bad_summary = {**valid_partial, 'all_passed': False}
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_summary, require_all_14=False)

        # Duplicate drill_id padding to 14 entries MUST fail closed.
        dup_drills = {
            **valid_partial,
            'total_drills': 14,
            'passed_drills': 14,
            'drills': [valid_partial['drills'][0]] * 14,
        }
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(dup_drills, require_all_14=True)

        # Drill claiming passed=True with failed or skipped selector MUST fail closed.
        tampered_selector = {
            **valid_partial,
            'drills': [
                {
                    'drill_id': 'NT-01',
                    'blockers': ['B1'],
                    'title': 't',
                    'passed': True,
                    'selectors': [
                        {
                            'script': 'scripts/test-release-attestation.py',
                            'tests': ['A.test_1'],
                            'passed': True,
                            'tests_run': 1,
                            'failures': 0,
                            'errors': 0,
                            'skipped': 1,
                        }
                    ],
                    'builtin': None,
                }
            ],
        }
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(tampered_selector, require_all_14=False)

        # Unknown --only drill ID MUST fail closed.
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.verify_drills(mode='worktree', only_ids={'NT-13', 'NT-99'})

    def test_cli_list_run_builtin_and_only_nt13_worktree_roundtrip(self):
        env = os.environ.copy()
        env['PYTHONDONTWRITEBYTECODE'] = '1'

        p_list = subprocess.run(
            [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'list', '--format', 'json'],
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(p_list.returncode, 0, p_list.stderr)
        self.assertEqual(json.loads(p_list.stdout)['total_drills'], 14)

        p_builtin = subprocess.run(
            [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'run-builtin'],
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(p_builtin.returncode, 0, p_builtin.stderr)
        bdata = json.loads(p_builtin.stdout)
        self.assertTrue(bdata['drills']['macos_host_loss_failover']['passed'])
        self.assertTrue(bdata['drills']['untrusted_pr_trust_boundary']['passed'])

        with tempfile.TemporaryDirectory() as td:
            out_json = Path(td) / 'nt13.json'
            out_md = Path(td) / 'nt13.md'
            p_verify = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    'verify', '--mode', 'worktree', '--only', 'NT-13',
                    '--scratch-dir', str(Path(td) / 'scratch'),
                    '--output', str(out_json), '--markdown', str(out_md),
                ],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_verify.returncode, 0, p_verify.stderr)
            p_check = subprocess.run(
                [sys.executable, '-I', '-B', str(SCRIPT_PATH), 'schema-check', '--input', str(out_json), '--allow-partial'],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_check.returncode, 0, p_check.stderr)
            self.assertIn('NT-13', out_md.read_text(encoding='utf-8'))

    def test_cutover_checklist_covers_all_7_switches_14_drills_rulesets_and_human_gate(self):
        text = CHECKLIST_PATH.read_text(encoding='utf-8')
        # Strict human-approval framing
        self.assertIn('PREPARED STRICTLY FOR HUMAN REVIEW AND APPROVAL', text)
        self.assertIn('HOLD', text)

        # Live Phase 0 ruleset IDs & safety order
        self.assertIn('23766499', text)
        self.assertIn('27267583', text)
        self.assertIn('26708866', text)
        self.assertIn('ci / gate-verdict', text)
        self.assertIn('ADD BEFORE REMOVE', text)

        # All 7 plan rollback switches + step-09 durable queue switch documented
        for var in (
            'AF_ENABLE_EXACT_SHA_REUSE',
            'AF_ENABLE_DURABLE_RELEASE_QUEUE',
            'AF_ENABLE_PIN_FAST_PATH',
            'AF_ENABLE_NEXTEST_ARCHIVE',
            'AF_ENABLE_DEDICATED_MACOS',
            'AF_ENABLE_CANONICAL_VERDICT',
            'AF_ENABLE_SCCACHE',
            'AF_ENABLE_OFFLINE_MIRROR',
        ):
            self.assertIn(var, text, f'missing rollback switch {var} in cutover checklist')

        # All 14 mandatory negative tests documented
        for i in range(1, 15):
            self.assertIn(f'NT-{i:02d}', text, f'missing NT-{i:02d} in cutover checklist')

        # Statistical certification discipline (>=149 runs for 95% LCB > 98%)
        self.assertIn('149', text)
        self.assertIn('98%', text)


if __name__ == '__main__':
    unittest.main()
