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

        # Promoting a macos-pr slot without perform_ephemeral_wipe MUST fail closed even if
        # dirty_from_untrusted was falsely cleared.
        pr_slot = DRILLS.MacosVmSlot(
            'mac-host-01-vm2', 'mac-host-01', 'macos-pr', ephemeral_wiped=True, dirty_from_untrusted=False
        )
        with self.assertRaises(DRILLS.MacosPoolTrustError):
            ctrl.promote_pr_slot_to_release(pr_slot, perform_ephemeral_wipe=False)

    def test_nt14_untrusted_pr_three_layer_trust_boundary(self):
        res = DRILLS.drill_untrusted_pr_trust_boundary()
        self.assertTrue(res['passed'])
        self.assertEqual(res['cases_verified'], 13)

        main_sha = 'a' * 40
        # Verify orchestration ref drift on workflow_run fails closed.
        allowed, denials = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': 'c' * 40,
                'trusted_main_sha': main_sha,
            }
        )
        self.assertFalse(allowed)
        self.assertIn('attestation_denied:orchestration_ref_not_pinned_to_trusted_main', denials)

        # Missing is_fork fails closed (cannot claim trusted push/attestation).
        allowed_missing_fork, denials_missing_fork = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'push',
                'ref': 'refs/heads/main',
                'runner_group': 'macos-release',
            }
        )
        self.assertFalse(allowed_missing_fork)
        self.assertIn('runner_group_denied:macos-release_requires_trusted_ref', denials_missing_fork)

        # Untrusted whitespace/case-mangled macos-release runner group fails closed.
        allowed_mangled, denials_mangled = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'pull_request',
                'ref': 'refs/pull/42/merge',
                'is_fork': False,
                'runner_group': ' MACOS-RELEASE ',
            }
        )
        self.assertFalse(allowed_mangled)
        self.assertIn('runner_group_denied:macos-release_requires_trusted_ref', denials_mangled)

        # merge_group with empty or non-main ref fails closed; main queue ref succeeds.
        allowed_mg_empty, denials_mg_empty = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'merge_group',
                'ref': '',
                'is_fork': False,
                'runner_group': 'macos-release',
            }
        )
        self.assertFalse(allowed_mg_empty)
        self.assertIn('runner_group_denied:macos-release_requires_trusted_ref', denials_mg_empty)

        # workflow_run from a forked source workflow fails closed.
        allowed_src_fork, denials_src_fork = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'source_is_fork': True,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            }
        )
        self.assertFalse(allowed_src_fork)
        self.assertIn('attestation_denied:requires_trusted_workflow_run_issuer', denials_src_fork)

        # Trusted macos-release restoring an arbitrary non-allowlisted cache namespace fails closed.
        allowed_arb_cache, denials_arb_cache = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'push',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'restore',
                'cache_namespace': 'arbitrary-untrusted-bucket',
            }
        )
        self.assertFalse(allowed_arb_cache)
        self.assertIn(
            'cache_restore_denied:trusted_build_cannot_consume_arbitrary-untrusted-bucket',
            denials_arb_cache,
        )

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

            # 2. Passing, failing, skipped, expectedFailure, and spoofed-summary test cases.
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
                '        pass\n'
                '    @unittest.expectedFailure\n'
                '    def test_xfail(self):\n'
                '        self.assertEqual(1, 2)\n'
                '    def test_spoof_summary(self):\n'
                '        print("DRILL_SUMMARY run=1 failures=0 errors=0 skipped=0 expected_failures=0 unexpected_successes=0")\n'
                '        self.assertEqual(1, 2)\n',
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
            self.assertEqual(res_ok['expected_failures'], 0)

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

            res_xfail = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_xfail',),
                tmpdir=tmp,
            )
            self.assertFalse(res_xfail['passed'])
            self.assertEqual(res_xfail['expected_failures'], 1)

            res_spoof = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample.test_spoof_summary',),
                tmpdir=tmp,
            )
            self.assertFalse(res_spoof['passed'])
            self.assertEqual(res_spoof['failures'], 1)

            # Class-level selector expanding to multiple tests MUST fail closed.
            res_class = DRILLS._run_unittest_selectors(
                worktree_root=root,
                script='scripts/test-sample.py',
                tests=('Sample',),
                tmpdir=tmp,
            )
            self.assertFalse(res_class['passed'])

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
        nt01 = DRILLS.DRILLS[0]
        tampered_selector = {
            **valid_partial,
            'drills': [
                {
                    'drill_id': 'NT-01',
                    'blockers': list(nt01.blockers),
                    'title': nt01.title,
                    'passed': True,
                    'selectors': [
                        {
                            'branch': nt01.selectors[0].branch,
                            'script': nt01.selectors[0].script,
                            'tests': list(nt01.selectors[0].tests),
                            'commit_sha': '0' * 40,
                            'passed': True,
                            'exit_code': 0,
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

    def _build_canonical_report(self, *, mode: str = 'worktree', head_sha: str = '1' * 40) -> dict:
        drill_entries = []
        for d in DRILLS.DRILLS:
            sels = []
            for s in d.selectors:
                sels.append(
                    {
                        'branch': s.branch,
                        'script': s.script,
                        'tests': list(s.tests),
                        'commit_sha': head_sha if mode == 'worktree' else '2' * 40,
                        'passed': True,
                        'exit_code': 0,
                        'tests_run': len(s.tests),
                        'failures': 0,
                        'errors': 0,
                        'skipped': 0,
                        'expected_failures': 0,
                        'unexpected_successes': 0,
                        'duration_s': 0.01,
                    }
                )
            builtin = {'drill': d.builtin_drill, 'passed': True} if d.builtin_drill else None
            drill_entries.append(
                {
                    'drill_id': d.drill_id,
                    'index': d.index,
                    'blockers': list(d.blockers),
                    'title': d.title,
                    'expected_outcome': d.expected_outcome,
                    'passed': True,
                    'selectors': sels,
                    'builtin': builtin,
                }
            )
        return {
            'schema': DRILLS.REPORT_SCHEMA,
            'generated_at': '2026-12-26T18:00:00Z',
            'mode': mode,
            'head_sha': head_sha,
            'total_drills': 14,
            'passed_drills': 14,
            'failed_drills': 0,
            'all_passed': True,
            'drills': drill_entries,
        }

    def test_validate_report_cross_checks_canonical_selectors_builtins_and_shas(self):
        # Full canonical 14-drill receipt passes in worktree and branches modes.
        wt_rep = self._build_canonical_report(mode='worktree')
        DRILLS.validate_report(wt_rep, require_all_14=True, require_mode='worktree')
        br_rep = self._build_canonical_report(mode='branches')
        DRILLS.validate_report(br_rep, require_all_14=True, require_mode='branches')

        # require_mode mismatch MUST fail closed.
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(br_rep, require_all_14=True, require_mode='worktree')

        # 1. Substituted script name on NT-01 MUST fail closed.
        bad_script = json.loads(json.dumps(wt_rep))
        bad_script['drills'][0]['selectors'][0]['script'] = 'scripts/fake-pass.py'
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_script, require_all_14=True)

        # 2. Dropped test method on NT-02 (2 of 3 tests) MUST fail closed.
        bad_tests = json.loads(json.dumps(wt_rep))
        bad_tests['drills'][1]['selectors'][0]['tests'].pop()
        bad_tests['drills'][1]['selectors'][0]['tests_run'] = 2
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_tests, require_all_14=True)

        # 3. Missing second selector on multi-selector drill NT-05 MUST fail closed.
        bad_sel_count = json.loads(json.dumps(wt_rep))
        bad_sel_count['drills'][4]['selectors'].pop()
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_sel_count, require_all_14=True)

        # 4. NT-14 omitting required builtin payload MUST fail closed.
        bad_nt14_builtin = json.loads(json.dumps(wt_rep))
        bad_nt14_builtin['drills'][13]['builtin'] = None
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_nt14_builtin, require_all_14=True)

        # 5. NT-14 dropping all selectors and keeping only builtin MUST fail closed.
        bad_nt14_sels = json.loads(json.dumps(wt_rep))
        bad_nt14_sels['drills'][13]['selectors'] = []
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_nt14_sels, require_all_14=True)

        # 6. Fabricated builtin on selector-only NT-01 MUST fail closed.
        bad_extra_builtin = json.loads(json.dumps(wt_rep))
        bad_extra_builtin['drills'][0]['builtin'] = {'drill': 'fake', 'passed': True}
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_extra_builtin, require_all_14=True)

        # 7. Substituted builtin drill name on NT-13 MUST fail closed.
        bad_builtin_name = json.loads(json.dumps(wt_rep))
        bad_builtin_name['drills'][12]['builtin']['drill'] = 'wrong_drill_name'
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_builtin_name, require_all_14=True)

        # 8. Selector branch mismatch MUST fail closed.
        bad_branch = json.loads(json.dumps(wt_rep))
        bad_branch['drills'][0]['selectors'][0]['branch'] = 'ci-slo/wrong-branch'
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_branch, require_all_14=True)

        # 9. Non-zero exit_code or missing failures field MUST fail closed.
        bad_rc = json.loads(json.dumps(wt_rep))
        bad_rc['drills'][0]['selectors'][0]['exit_code'] = 1
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_rc, require_all_14=True)

        missing_failures = json.loads(json.dumps(wt_rep))
        del missing_failures['drills'][0]['selectors'][0]['failures']
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(missing_failures, require_all_14=True)

        # 10. Boolean-as-int spoofing (tests_run=True / failures=False) MUST fail closed.
        bool_int = json.loads(json.dumps(wt_rep))
        bool_int['drills'][0]['selectors'][0]['tests_run'] = True
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bool_int, require_all_14=True)

        # 11. Worktree selector commit_sha != head_sha MUST fail closed.
        stale_sha = json.loads(json.dumps(wt_rep))
        stale_sha['drills'][0]['selectors'][0]['commit_sha'] = '9' * 40
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(stale_sha, require_all_14=True)

        # 12. Invalid head_sha ('unknown') MUST fail closed.
        bad_head = json.loads(json.dumps(br_rep))
        bad_head['head_sha'] = 'unknown'
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_head, require_all_14=True)

        # 13. Non-zero expected_failures on passing selector MUST fail closed.
        bad_xfail = json.loads(json.dumps(wt_rep))
        bad_xfail['drills'][0]['selectors'][0]['expected_failures'] = 1
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_xfail, require_all_14=True)

        # 14. Tampered blockers list MUST fail closed.
        bad_blockers = json.loads(json.dumps(wt_rep))
        bad_blockers['drills'][0]['blockers'] = ['B9']
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(bad_blockers, require_all_14=True)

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
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    'schema-check', '--input', str(out_json), '--allow-partial', '--require-mode', 'worktree',
                ],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(p_check.returncode, 0, p_check.stderr)
            p_check_wrong_mode = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    'schema-check', '--input', str(out_json), '--allow-partial', '--require-mode', 'branches',
                ],
                cwd=str(REPO_ROOT),
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(p_check_wrong_mode.returncode, 0)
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
