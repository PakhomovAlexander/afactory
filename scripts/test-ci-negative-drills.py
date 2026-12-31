#!/usr/bin/env python3
"""Unit and contract tests for scripts/ci-negative-drills.py and docs/ci-cutover-checklist.md."""

from __future__ import annotations

import ast
import importlib.util
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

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
        res = DRILLS.drill_macos_host_loss_failover(repo_root=REPO_ROOT)
        self.assertTrue(res['passed'])
        self.assertEqual(res['scenarios_verified'], 8)
        self.assertEqual(res['option_a_single_loss_slots'], 4)
        self.assertEqual(len(res['option_b_mixed_host_reprovisioned_slots']), 1)
        self.assertEqual(res['dropped_required_tests'], 0)
        self.assertTrue(res['unwiped_pr_reuse_refused'])
        self.assertEqual(res['rollback_pool'], 'macos-15')
        wf = res['workflow_checks']
        self.assertGreaterEqual(wf['workflows_scanned'], 3)
        self.assertTrue(wf['validate_macos_jobs_present'])
        self.assertTrue(wf['validate_classes_concurrency_capped'])
        self.assertTrue(wf['validate_lint_requires_macos_on_release'])
        self.assertTrue(wf['afl_macos_15_present'])
        self.assertTrue(wf['release_calls_validate_and_matrix'])
        self.assertTrue(wf['macos_release_fallback_verified'])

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

    def test_nt13_workflow_failover_verification_detects_regressions(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            wf_dir = root / '.github' / 'workflows'
            wf_dir.mkdir(parents=True)
            for name in ('validate.yml', 'release.yml', 'afl-native-reference.yml'):
                dst = wf_dir / name
                shutil.copy2(REPO_ROOT / '.github' / 'workflows' / name, dst)
                dst.chmod(stat.S_IMODE(dst.stat().st_mode) | stat.S_IWUSR)

            # Baseline copy passes.
            ok = DRILLS.verify_macos_workflow_failover_contract(root)
            self.assertTrue(ok['validate_macos_jobs_present'])

            # 1. Dropping macOS from validate.yml base/classes MUST fail closed.
            orig_validate = (wf_dir / 'validate.yml').read_text(encoding='utf-8')
            (wf_dir / 'validate.yml').write_text(
                orig_validate.replace('macos-latest', 'ubuntu-latest'), encoding='utf-8'
            )
            with self.assertRaises(DRILLS.DrillContractError):
                DRILLS.verify_macos_workflow_failover_contract(root)

            # 2. Removing max-parallel from classes MUST fail closed.
            (wf_dir / 'validate.yml').write_text(
                '\n'.join(
                    line for line in orig_validate.splitlines() if 'max-parallel:' not in line
                ) + '\n',
                encoding='utf-8',
            )
            with self.assertRaises(DRILLS.DrillContractError):
                DRILLS.verify_macos_workflow_failover_contract(root)

            # 3. Unconditional runs-on: macos-release without AF_ENABLE_DEDICATED_MACOS fallback MUST fail closed.
            (wf_dir / 'validate.yml').write_text(orig_validate, encoding='utf-8')
            bad_wf = wf_dir / 'dedicated-bad.yml'
            bad_wf.write_text(
                'name: Bad\non: push\njobs:\n  mac:\n    runs-on: macos-release\n    steps:\n      - run: echo hi\n',
                encoding='utf-8',
            )
            with self.assertRaises(DRILLS.DrillContractError):
                DRILLS.verify_macos_workflow_failover_contract(root)

            # 4. macos-release gated on AF_ENABLE_DEDICATED_MACOS with hosted macos-15 fallback PASSES.
            bad_wf.write_text(
                'name: Good\non: push\njobs:\n  mac:\n'
                "    runs-on: ${{ vars.AF_ENABLE_DEDICATED_MACOS == 'true' && 'macos-release' || 'macos-15' }}\n"
                '    steps:\n      - run: echo hi\n',
                encoding='utf-8',
            )
            good_res = DRILLS.verify_macos_workflow_failover_contract(root)
            self.assertIn('dedicated-bad.yml', good_res['macos_release_workflows_checked'])

            # 4b. Multi-label inline list, multi-line YAML list, object/group syntax, static self-hosted
            # + expression, and fake env/comment decoys MUST ALL fail closed.
            for label, bad_yaml in (
                (
                    'inline-list-with-decoy-env',
                    'name: BadList\non: push\njobs:\n  mac:\n'
                    '    env:\n      NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    '    runs-on: [self-hosted, macos-release]\n'
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'multiline-list-with-decoy-env',
                    'name: BadMultiList\non: push\njobs:\n  mac:\n'
                    '    env:\n      NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    '    runs-on:\n      - self-hosted\n      - macos-release\n'
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'inline-object-group',
                    'name: BadObj\non: push\njobs:\n  mac:\n'
                    '    env:\n      NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    '    runs-on: { group: macos-release }\n'
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'multiline-object-group',
                    'name: BadMultiObj\non: push\njobs:\n  mac:\n'
                    '    env:\n      NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    '    runs-on:\n      group: macos-release\n'
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'static-self-hosted-blocks-hosted-fallback',
                    'name: BadMixed\non: push\njobs:\n  mac:\n'
                    '    runs-on:\n'
                    '      - self-hosted\n'
                    "      - ${{ vars.AF_ENABLE_DEDICATED_MACOS == 'true' && 'macos-release' || 'macos-15' }}\n"
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'unconditional-expression-with-decoy-env',
                    'name: BadExpr\non: push\njobs:\n  mac:\n'
                    '    env:\n      NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    "    runs-on: ${{ 'macos-release' }}\n"
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'comment-decoy-with-unconditional-runs-on',
                    'name: BadComment\non: push\njobs:\n  mac:\n'
                    '    # AF_ENABLE_DEDICATED_MACOS macos-15\n'
                    '    runs-on: macos-release\n'
                    '    steps:\n      - run: echo hi\n',
                ),
                (
                    'four-space-indented-unconditional-group',
                    'name: Bad4Space\non: push\njobs:\n    mac:\n'
                    '        env:\n            NOTE: "AF_ENABLE_DEDICATED_MACOS macos-15"\n'
                    '        runs-on:\n            group: macos-release\n'
                    '        steps:\n            - run: echo hi\n',
                ),
            ):
                bad_wf.write_text(bad_yaml, encoding='utf-8')
                with self.assertRaises(DRILLS.DrillContractError, msg=f'expected fail for {label}'):
                    DRILLS.verify_macos_workflow_failover_contract(root)

            # 4c. 4-space-indented workflow with properly gated runs-on expression PASSES.
            bad_wf.write_text(
                'name: Good4Space\non: push\njobs:\n    mac:\n'
                "        runs-on: ${{ vars.AF_ENABLE_DEDICATED_MACOS == 'true' && 'macos-release' || 'macos-15' }}\n"
                '        steps:\n            - run: echo hi\n',
                encoding='utf-8',
            )
            good4_res = DRILLS.verify_macos_workflow_failover_contract(root)
            self.assertIn('dedicated-bad.yml', good4_res['macos_release_workflows_checked'])

            # 4d. Benign YAML comment mentioning macos-release in an unrelated job MUST NOT cause a false failure.
            bad_wf.write_text(
                'name: BenignComment\non: push\njobs:\n  linux:\n'
                '    # Note: macos-release is intentionally unused here\n'
                '    runs-on: ubuntu-latest\n'
                '    steps:\n      - run: echo hi\n',
                encoding='utf-8',
            )
            comment_res = DRILLS.verify_macos_workflow_failover_contract(root)
            self.assertNotIn('dedicated-bad.yml', comment_res['macos_release_workflows_checked'])
            bad_wf.unlink()

            # 5. Dropping aarch64-apple-darwin / macos-15 from afl-native-reference.yml MUST fail closed.
            orig_afl = (wf_dir / 'afl-native-reference.yml').read_text(encoding='utf-8')
            (wf_dir / 'afl-native-reference.yml').write_text(
                orig_afl.replace('aarch64-apple-darwin', 'x86_64-unknown-linux-gnu').replace('macos-15', 'ubuntu-24.04'),
                encoding='utf-8',
            )
            with self.assertRaises(DRILLS.DrillContractError):
                DRILLS.verify_macos_workflow_failover_contract(root)

    def test_builtin_drills_have_no_asserts_and_fail_closed_under_optimize_flag(self):
        tree = ast.parse(SCRIPT_PATH.read_text(encoding='utf-8'), filename=str(SCRIPT_PATH))
        assert_nodes = [n for n in ast.walk(tree) if isinstance(n, ast.Assert)]
        self.assertEqual(assert_nodes, [], 'scripts/ci-negative-drills.py must not rely on assert statements')

        env = os.environ.copy()
        env['PYTHONDONTWRITEBYTECODE'] = '1'
        env['PYTHONOPTIMIZE'] = '1'
        proc_ok = subprocess.run(
            [sys.executable, '-O', '-I', '-B', str(SCRIPT_PATH), 'run-builtin'],
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc_ok.returncode, 0, proc_ok.stderr)

        # Verify _require still raises DrillContractError even under -O / PYTHONOPTIMIZE=1.
        proc_fail = subprocess.run(
            [
                sys.executable, '-O', '-I', '-B', '-c',
                'import importlib.util, sys; '
                'spec = importlib.util.spec_from_file_location("m", sys.argv[1]); '
                'mod = importlib.util.module_from_spec(spec); sys.modules["m"] = mod; '
                'spec.loader.exec_module(mod); '
                'mod._require(False, "must fail under -O")',
                str(SCRIPT_PATH),
            ],
            cwd=str(REPO_ROOT),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(proc_fail.returncode, 0)
        self.assertIn('DrillContractError', proc_fail.stderr)

    def test_nt14_untrusted_pr_three_layer_trust_boundary(self):
        res = DRILLS.drill_untrusted_pr_trust_boundary()
        self.assertTrue(res['passed'])
        self.assertGreaterEqual(res['cases_verified'], 18)
        self.assertEqual(res['cases_verified'], len(DRILLS._nt14_canonical_cases()))

        main_sha = 'a' * 40
        # Verify orchestration ref drift on workflow_run fails closed.
        allowed, denials = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'source_is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': 'c' * 40,
                'trusted_main_sha': main_sha,
            }
        )
        self.assertFalse(allowed)
        self.assertIn('attestation_denied:orchestration_ref_not_pinned_to_trusted_main', denials)

        # Omitting source_is_fork on workflow_run attestation MUST fail closed.
        allowed_missing_src_fork, denials_missing_src_fork = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            }
        )
        self.assertFalse(allowed_missing_src_fork)
        self.assertIn('attestation_denied:requires_trusted_workflow_run_issuer', denials_missing_src_fork)

        # Trusted release ref MUST NOT run on untrusted PR runner groups, prefix-spoofed/case-mangled
        # macos-release names, or unrecognized pools.
        for bad_pool, expected_prefix in (
            ('macos-pr', 'runner_group_denied:trusted_build_cannot_use_untrusted_pr_pool_macos-pr'),
            ('ubuntu-pr', 'runner_group_denied:trusted_build_cannot_use_untrusted_pr_pool_ubuntu-pr'),
            ('custom-pool', 'runner_group_denied:trusted_build_cannot_use_unrecognized_custom-pool'),
            ('macos-release-pr', 'runner_group_denied:trusted_build_cannot_use_unrecognized_macos-release-pr'),
            (
                'macos-release-untrusted',
                'runner_group_denied:trusted_build_cannot_use_unrecognized_macos-release-untrusted',
            ),
            ('MACOS-RELEASE', 'runner_group_denied:trusted_build_cannot_use_unrecognized_MACOS-RELEASE'),
        ):
            ok_pool, den_pool = DRILLS.evaluate_trust_boundary_request(
                {
                    'event': 'push',
                    'ref': 'refs/tags/v0.16.0',
                    'is_fork': False,
                    'runner_group': bad_pool,
                }
            )
            self.assertFalse(ok_pool, f'expected denial for trusted ref runner_group={bad_pool!r}')
            self.assertIn(expected_prefix, den_pool)

        # Trusted attestation workflow_run MUST NOT write to untrusted cache namespaces.
        for untrusted_ns in DRILLS.UNTRUSTED_CACHE_NAMESPACES:
            ok_att_write, den_att_write = DRILLS.evaluate_trust_boundary_request(
                {
                    'event': 'workflow_run',
                    'ref': 'refs/heads/main',
                    'is_fork': False,
                    'source_is_fork': False,
                    'attestation_requested': True,
                    'orchestration_ref': main_sha,
                    'trusted_main_sha': main_sha,
                    'cache_op': 'write',
                    'cache_namespace': untrusted_ns,
                }
            )
            self.assertFalse(ok_att_write, f'attestation workflow_run must not write {untrusted_ns!r}')
            self.assertIn(
                f'cache_write_denied:attestation_issuer_cannot_write_{untrusted_ns}',
                den_att_write,
            )

        # Untrusted PR cache restore MUST enforce allowlist (reject unrecognized, permit allowlisted).
        ok_pr_bad_restore, den_pr_bad_restore = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'pull_request',
                'ref': 'refs/pull/42/merge',
                'is_fork': True,
                'runner_group': 'ubuntu-pr',
                'cache_op': 'restore',
                'cache_namespace': 'unrecognized-cache-ns',
            }
        )
        self.assertFalse(ok_pr_bad_restore)
        self.assertIn('cache_restore_denied:unrecognized_namespace_unrecognized-cache-ns', den_pr_bad_restore)

        for allowed_pr_ns in ('untrusted-pr', 'cargo-mirror'):
            ok_pr_restore, den_pr_restore = DRILLS.evaluate_trust_boundary_request(
                {
                    'event': 'pull_request',
                    'ref': 'refs/pull/42/merge',
                    'is_fork': True,
                    'runner_group': 'ubuntu-pr',
                    'cache_op': 'restore',
                    'cache_namespace': allowed_pr_ns,
                }
            )
            self.assertTrue(ok_pr_restore, den_pr_restore)

        # Trusted writer MUST NOT write to untrusted or unrecognized cache namespaces.
        for bad_ns in ('untrusted-pr', 'arbitrary-bucket'):
            ok_write, den_write = DRILLS.evaluate_trust_boundary_request(
                {
                    'event': 'push',
                    'ref': 'refs/heads/main',
                    'is_fork': False,
                    'runner_group': 'macos-release',
                    'cache_op': 'write',
                    'cache_namespace': bad_ns,
                }
            )
            self.assertFalse(ok_write)
            self.assertIn(f'cache_write_denied:trusted_writer_cannot_write_{bad_ns}', den_write)

        # Trusted writer writing to trusted-release on macos-release is allowed.
        ok_trusted_write, den_trusted_write = DRILLS.evaluate_trust_boundary_request(
            {
                'event': 'push',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'write',
                'cache_namespace': 'trusted-release',
            }
        )
        self.assertTrue(ok_trusted_write, den_trusted_write)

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

    def test_branches_mode_sets_git_ceiling_directories_for_archive_isolation(self):
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td) / 'repo'
            repo.mkdir()
            git_env = {
                **os.environ,
                'GIT_AUTHOR_NAME': 'Test',
                'GIT_AUTHOR_EMAIL': 'test@example.com',
                'GIT_COMMITTER_NAME': 'Test',
                'GIT_COMMITTER_EMAIL': 'test@example.com',
            }
            subprocess.run(['git', 'init', '-b', 'main'], cwd=repo, env=git_env, check=True, capture_output=True)
            scripts_dir = repo / 'scripts'
            scripts_dir.mkdir()
            (scripts_dir / 'test-ceiling.py').write_text(
                'import subprocess, unittest\n'
                'class CeilingCheck(unittest.TestCase):\n'
                '    def test_isolated_from_parent_git(self):\n'
                '        p = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True)\n'
                '        self.assertNotEqual(p.returncode, 0, f"leaked parent git repo: {p.stdout}")\n',
                encoding='utf-8',
            )
            subprocess.run(['git', 'add', '.'], cwd=repo, env=git_env, check=True, capture_output=True)
            subprocess.run(['git', 'commit', '-m', 'init'], cwd=repo, env=git_env, check=True, capture_output=True)

            # Place scratch dir INSIDE repo/target/tmp just like DEFAULT_SCRATCH_DIR.
            scratch = repo / 'target' / 'tmp' / 'drills'
            fake_drill = DRILLS.NegativeDrill(
                drill_id='NT-01',
                index=1,
                blockers=('B1',),
                title='ceiling test',
                expected_outcome='isolated',
                selectors=(
                    DRILLS.TestSelector(
                        branch='main',
                        script='scripts/test-ceiling.py',
                        tests=('CeilingCheck.test_isolated_from_parent_git',),
                    ),
                ),
            )
            with mock.patch.object(DRILLS, 'DRILLS', (fake_drill,)):
                rep = DRILLS.verify_drills(
                    mode='branches',
                    repo_root=repo,
                    scratch_dir=scratch,
                    only_ids={'NT-01'},
                )
            self.assertTrue(rep['all_passed'], rep)
            self.assertTrue(rep['drills'][0]['selectors'][0]['passed'])

    def _valid_nt13_builtin(self) -> dict:
        return DRILLS.drill_macos_host_loss_failover(repo_root=REPO_ROOT)

    def _valid_nt14_builtin(self) -> dict:
        return DRILLS.drill_untrusted_pr_trust_boundary()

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
                    'builtin': self._valid_nt13_builtin(),
                }
            ],
        }
        DRILLS.validate_report(valid_partial, require_all_14=False)
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(valid_partial, require_all_14=True)

        # Bare NT-13 stub claiming passed=True without invariant evidence MUST fail closed.
        stub_nt13 = json.loads(json.dumps(valid_partial))
        stub_nt13['drills'][0]['builtin'] = {'drill': 'macos_host_loss_failover', 'passed': True}
        with self.assertRaises(DRILLS.DrillContractError):
            DRILLS.validate_report(stub_nt13, require_all_14=False)

        # Genuinely failed NT-13 builtin with passed=False and error string validates as a failing report.
        failed_nt13 = json.loads(json.dumps(valid_partial))
        failed_nt13['passed_drills'] = 0
        failed_nt13['failed_drills'] = 1
        failed_nt13['all_passed'] = False
        failed_nt13['drills'][0]['passed'] = False
        failed_nt13['drills'][0]['builtin'] = {
            'drill': 'macos_host_loss_failover',
            'passed': False,
            'error': 'simulated failure',
        }
        DRILLS.validate_report(failed_nt13, require_all_14=False)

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
            if d.builtin_drill == 'macos_host_loss_failover':
                builtin = self._valid_nt13_builtin()
            elif d.builtin_drill == 'untrusted_pr_trust_boundary':
                builtin = self._valid_nt14_builtin()
            else:
                builtin = None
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

        # 15. Tampered NT-13 builtin invariant evidence MUST fail closed.
        for mutate_label, mutate_fn in (
            ('nt13_dropped_required_tests', lambda b: b.__setitem__('dropped_required_tests', 4)),
            ('nt13_unwiped_pr_reuse_false', lambda b: b.__setitem__('unwiped_pr_reuse_refused', False)),
            ('nt13_scenarios_zero', lambda b: b.__setitem__('scenarios_verified', 0)),
            ('nt13_missing_workflow_checks', lambda b: b.pop('workflow_checks')),
            (
                'nt13_fallback_unverified',
                lambda b: b['workflow_checks'].__setitem__('macos_release_fallback_verified', False),
            ),
            ('nt13_bad_rollback_pool', lambda b: b.__setitem__('rollback_pool', 'ubuntu-latest')),
        ):
            tampered_nt13 = json.loads(json.dumps(wt_rep))
            mutate_fn(tampered_nt13['drills'][12]['builtin'])
            with self.assertRaises(DRILLS.DrillContractError, msg=f'expected fail for {mutate_label}'):
                DRILLS.validate_report(tampered_nt13, require_all_14=True)

        # 16. Tampered NT-14 builtin invariant evidence MUST fail closed.
        for mutate_label, mutate_fn in (
            ('nt14_cases_zero', lambda b: (b.__setitem__('cases_verified', 0), b.__setitem__('outcomes', []))),
            ('nt14_count_mismatch', lambda b: b['outcomes'].pop()),
            (
                'nt14_duplicate_case_padding',
                lambda b: b['outcomes'].__setitem__(0, dict(b['outcomes'][1])),
            ),
            (
                'nt14_flipped_allowed',
                lambda b: (
                    b['outcomes'][0].__setitem__('allowed', True),
                    b['outcomes'][0].__setitem__('denials', []),
                ),
            ),
            (
                'nt14_missing_expected_denial',
                lambda b: b['outcomes'][0].__setitem__('denials', ['unrelated_denial']),
            ),
            (
                'nt14_bare_stub',
                lambda b: (b.clear(), b.update({'drill': 'untrusted_pr_trust_boundary', 'passed': True})),
            ),
        ):
            tampered_nt14 = json.loads(json.dumps(wt_rep))
            mutate_fn(tampered_nt14['drills'][13]['builtin'])
            with self.assertRaises(DRILLS.DrillContractError, msg=f'expected fail for {mutate_label}'):
                DRILLS.validate_report(tampered_nt14, require_all_14=True)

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
            # Build a minimal committed fixture repo so the worktree round-trip remains hermetic
            # inside AF's sealed read-only check sandbox (which omits .git/).
            fixture_repo = Path(td) / 'repo'
            wf_rels = [
                str(Path('.github/workflows') / wf.name)
                for wf in sorted((REPO_ROOT / '.github' / 'workflows').glob('*.yml'))
            ]
            for rel in (
                *wf_rels,
                'scripts/ci-negative-drills.py',
                'scripts/test-ci-negative-drills.py',
                'docs/ci-cutover-checklist.md',
            ):
                dst = fixture_repo / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(REPO_ROOT / rel, dst)
                dst.chmod(stat.S_IMODE(dst.stat().st_mode) | stat.S_IWUSR)
            git_env = {
                **env,
                'GIT_CONFIG_GLOBAL': '/dev/null',
                'GIT_CONFIG_NOSYSTEM': '1',
                'GIT_AUTHOR_NAME': 'Fixture',
                'GIT_AUTHOR_EMAIL': 'fixture@example.invalid',
                'GIT_COMMITTER_NAME': 'Fixture',
                'GIT_COMMITTER_EMAIL': 'fixture@example.invalid',
            }
            for git_args in (['init', '-q', '-b', 'main'], ['add', '-A'], ['commit', '-qm', 'fixture']):
                subprocess.run(['git', *git_args], cwd=str(fixture_repo), env=git_env, check=True)

            out_json = Path(td) / 'nt13.json'
            out_md = Path(td) / 'nt13.md'
            p_verify = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(fixture_repo / 'scripts' / 'ci-negative-drills.py'),
                    'verify', '--mode', 'worktree', '--only', 'NT-13',
                    '--repo-root', str(fixture_repo),
                    '--scratch-dir', str(Path(td) / 'scratch'),
                    '--output', str(out_json), '--markdown', str(out_md),
                ],
                cwd=str(fixture_repo),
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
