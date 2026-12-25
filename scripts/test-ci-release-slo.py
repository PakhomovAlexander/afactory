#!/usr/bin/env python3
"""Unit and contract tests for scripts/ci-release-slo.py."""

from collections import Counter
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parent.parent
TOOL = ROOT / 'scripts/ci-release-slo.py'
SPEC = importlib.util.spec_from_file_location('ci_release_slo', TOOL)
slo = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(slo)


def sample_raw():
    """Synthetic multi-channel corpus exercising RC, Stable, Pin, ordinary PR, retries, and anomalies."""
    return {
        'schema': slo.RAW_SCHEMA,
        'repository': 'PakhomovAlexander/afactory',
        'collected_at': '2026-12-23T08:00:00Z',
        'pull_requests': [
            # Completed RC intent: v0.16.0-rc.8 (took retries, eventually published + pinned)
            {
                'number': 1461,
                'title': 'release: v0.16.0-rc.8',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-21T09:45:00Z',
                'merged_at': '2026-12-21T10:48:40Z',
                'closed_at': '2026-12-21T10:48:40Z',
                'head': {'ref': 'release/v0.16.0-rc.8', 'sha': 'a' * 40},
                'merge_commit_sha': 'b' * 40,
                'labels': [],
            },
            {
                'number': 1462,
                'title': 'Pin af 0.16.0-rc.8 in .af/af.lock',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-21T13:41:30Z',
                'merged_at': '2026-12-21T15:00:00Z',
                'closed_at': '2026-12-21T15:00:00Z',
                'head': {'ref': 'release/pin-v0.16.0-rc.8', 'sha': 'c' * 40},
                'merge_commit_sha': 'd' * 40,
                'labels': [],
            },
            # Incomplete RC intent: v0.16.0-rc.10 published, Pin PR still open/failing (censored!)
            {
                'number': 1475,
                'title': 'release: v0.16.0-rc.10',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-22T09:49:00Z',
                'merged_at': '2026-12-22T13:57:00Z',
                'closed_at': '2026-12-22T13:57:00Z',
                'head': {'ref': 'release/v0.16.0-rc.10', 'sha': 'e' * 40},
                'merge_commit_sha': 'f' * 40,
                'labels': [],
            },
            {
                'number': 1478,
                'title': 'Pin af 0.16.0-rc.10 in .af/af.lock',
                'state': 'open',
                'draft': False,
                'created_at': '2026-12-23T06:08:48Z',
                'merged_at': None,
                'closed_at': None,
                'head': {'ref': 'release/pin-v0.16.0-rc.10', 'sha': '1' * 40},
                'merge_commit_sha': None,
                'labels': [],
            },
            # Clean first-pass Stable intent: v0.15.4
            {
                'number': 1300,
                'title': 'release: v0.15.4',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-09T11:00:00Z',
                'merged_at': '2026-12-09T11:14:00Z',
                'closed_at': '2026-12-09T11:14:00Z',
                'head': {'ref': 'release/v0.15.4', 'sha': '2' * 40},
                'merge_commit_sha': '3' * 40,
                'labels': ['release:full'],
            },
            {
                'number': 1301,
                'title': 'Pin af 0.15.4 in .af/af.lock',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-09T11:25:00Z',
                'merged_at': '2026-12-09T11:28:00Z',
                'closed_at': '2026-12-09T11:28:00Z',
                'head': {'ref': 'release/pin-v0.15.4', 'sha': '4' * 40},
                'merge_commit_sha': '5' * 40,
                'labels': [],
            },
            # Abandoned RC intent (closed without merge, must remain in denominator!)
            {
                'number': 1400,
                'title': 'release: v0.16.0-rc.1',
                'state': 'closed',
                'draft': False,
                'created_at': '2026-12-15T08:00:00Z',
                'merged_at': None,
                'closed_at': '2026-12-15T09:00:00Z',
                'head': {'ref': 'release/v0.16.0-rc.1', 'sha': '6' * 40},
                'merge_commit_sha': None,
                'labels': [],
            },
        ],
        'releases': [
            {
                'tag_name': 'v0.16.0-rc.8',
                'prerelease': True,
                'draft': False,
                'created_at': '2026-12-21T10:49:12Z',
                'published_at': '2026-12-21T13:40:49Z',
                'target_commitish': 'b' * 40,
            },
            {
                'tag_name': 'v0.16.0-rc.10',
                'prerelease': True,
                'draft': False,
                'created_at': '2026-12-22T13:57:24Z',
                'published_at': '2026-12-23T06:07:42Z',
                'target_commitish': 'f' * 40,
            },
            {
                'tag_name': 'v0.15.4',
                'prerelease': False,
                'draft': False,
                'created_at': '2026-12-09T11:14:10Z',
                'published_at': '2026-12-09T11:24:00Z',
                'target_commitish': '3' * 40,
            },
        ],
        'workflow_runs': [
            # rc.8 PR CI (failed attempt 1)
            {
                'id': 1001,
                'name': 'CI',
                'path': '.github/workflows/ci.yml',
                'event': 'pull_request',
                'head_branch': 'release/v0.16.0-rc.8',
                'head_sha': 'a' * 40,
                'display_title': 'release: v0.16.0-rc.8',
                'status': 'completed',
                'conclusion': 'failure',
                'run_attempt': 1,
                'created_at': '2026-12-21T09:45:03Z',
                'updated_at': '2026-12-21T10:46:53Z',
            },
            # rc.8 Release (5 attempts, eventual success)
            {
                'id': 1002,
                'name': 'Release',
                'path': '.github/workflows/release.yml',
                'event': 'push',
                'head_branch': 'main',
                'head_sha': 'b' * 40,
                'display_title': 'Merge pull request #1461 from PakhomovAlexander/release/v0.16.0-rc.8',
                'status': 'completed',
                'conclusion': 'success',
                'run_attempt': 5,
                'created_at': '2026-12-21T10:48:41Z',
                'updated_at': '2026-12-21T13:41:31Z',
            },
            # rc.8 Pin CI (failed)
            {
                'id': 1003,
                'name': 'CI',
                'path': '.github/workflows/ci.yml',
                'event': 'pull_request',
                'head_branch': 'release/pin-v0.16.0-rc.8',
                'head_sha': 'c' * 40,
                'display_title': 'Pin af 0.16.0-rc.8 in .af/af.lock',
                'status': 'completed',
                'conclusion': 'failure',
                'run_attempt': 1,
                'created_at': '2026-12-21T13:41:35Z',
                'updated_at': '2026-12-21T14:45:00Z',
            },
            # Stable v0.15.4: clean first-pass PR CI, Release, and Pin CI
            {
                'id': 2001,
                'name': 'CI',
                'path': '.github/workflows/ci.yml',
                'event': 'pull_request',
                'head_branch': 'release/v0.15.4',
                'head_sha': '2' * 40,
                'display_title': 'release: v0.15.4',
                'status': 'completed',
                'conclusion': 'success',
                'run_attempt': 1,
                'created_at': '2026-12-09T11:00:05Z',
                'updated_at': '2026-12-09T11:13:00Z',
            },
            {
                'id': 2002,
                'name': 'Release',
                'path': '.github/workflows/release.yml',
                'event': 'push',
                'head_branch': 'main',
                'head_sha': '3' * 40,
                'display_title': 'Merge pull request #1300 from PakhomovAlexander/release/v0.15.4',
                'status': 'completed',
                'conclusion': 'success',
                'run_attempt': 1,
                'created_at': '2026-12-09T11:14:02Z',
                'updated_at': '2026-12-09T11:24:10Z',
            },
            {
                'id': 2003,
                'name': 'CI',
                'path': '.github/workflows/ci.yml',
                'event': 'pull_request',
                'head_branch': 'release/pin-v0.15.4',
                'head_sha': '4' * 40,
                'display_title': 'Pin af 0.15.4 in .af/af.lock',
                'status': 'completed',
                'conclusion': 'success',
                'run_attempt': 1,
                'created_at': '2026-12-09T11:25:05Z',
                'updated_at': '2026-12-09T11:27:30Z',
            },
            # Ordinary PR run
            {
                'id': 3001,
                'name': 'CI',
                'path': '.github/workflows/ci.yml',
                'event': 'pull_request',
                'head_branch': 'feat/example',
                'head_sha': '9' * 40,
                'display_title': 'feat: example change',
                'status': 'completed',
                'conclusion': 'success',
                'run_attempt': 1,
                'created_at': '2026-12-22T01:00:00Z',
                'updated_at': '2026-12-22T01:20:00Z',
            },
        ],
        'jobs_by_run': {
            '1001': [
                {
                    'id': 11,
                    'run_id': 1001,
                    'run_attempt': 1,
                    'name': 'validation / base (macos-latest)',
                    'labels': ['macos-latest'],
                    'status': 'completed',
                    'conclusion': 'success',
                    'created_at': '2026-12-21T09:45:05Z',
                    'started_at': '2026-12-21T09:46:05Z',
                    'completed_at': '2026-12-21T10:36:05Z',
                    'steps': [
                        {
                            'name': 'Install pinned Rust toolchain',
                            'conclusion': 'success',
                            'started_at': '2026-12-21T09:46:10Z',
                            'completed_at': '2026-12-21T09:48:10Z',
                        },
                        {
                            'name': 'Probe optional compiler cache',
                            'conclusion': 'failure',
                            'started_at': '2026-12-21T09:48:10Z',
                            'completed_at': '2026-12-21T09:48:15Z',
                        },
                        {
                            'name': 'Always-on format, lint, policy and binary smoke',
                            'conclusion': 'success',
                            'started_at': '2026-12-21T09:48:15Z',
                            'completed_at': '2026-12-21T10:33:15Z',
                        },
                    ],
                },
                # Skipped job with bogus negative GitHub timestamp (-51m57s)
                {
                    'id': 12,
                    'run_id': 1001,
                    'run_attempt': 1,
                    'name': 'validation / telemetry-runtime-smoke',
                    'labels': ['ubuntu-latest'],
                    'status': 'completed',
                    'conclusion': 'skipped',
                    'created_at': '2026-12-21T10:40:00Z',
                    'started_at': '2026-12-21T10:40:00Z',
                    'completed_at': '2026-12-21T09:48:03Z',
                    'steps': [],
                },
                # Non-skipped job with corrupted negative timestamp (-1m59s)
                {
                    'id': 13,
                    'run_id': 1001,
                    'run_attempt': 1,
                    'name': 'afl-native-reference / Qualify AFL native targets',
                    'labels': ['ubuntu-latest'],
                    'status': 'completed',
                    'conclusion': 'failure',
                    'created_at': '2026-12-21T09:53:00Z',
                    'started_at': '2026-12-21T09:53:05Z',
                    'completed_at': '2026-12-21T09:51:06Z',
                    'steps': [],
                },
            ],
            '2002': [
                {
                    'id': 21,
                    'run_id': 2002,
                    'run_attempt': 1,
                    'name': 'build aarch64-apple-darwin',
                    'labels': ['macos-release'],
                    'cache_state': 'warm',
                    'status': 'completed',
                    'conclusion': 'success',
                    'created_at': '2026-12-09T11:14:05Z',
                    'started_at': '2026-12-09T11:14:20Z',
                    'completed_at': '2026-12-09T11:21:20Z',
                    'steps': [
                        {
                            'name': 'Build',
                            'conclusion': 'success',
                            'started_at': '2026-12-09T11:14:30Z',
                            'completed_at': '2026-12-09T11:19:30Z',
                        },
                        {
                            'name': 'Prove, plan, and package',
                            'conclusion': 'success',
                            'started_at': '2026-12-09T11:19:30Z',
                            'completed_at': '2026-12-09T11:21:00Z',
                        },
                    ],
                },
                {
                    'id': 22,
                    'run_id': 2002,
                    'run_attempt': 1,
                    'name': 'sign and publish',
                    'labels': ['ubuntu-latest'],
                    'status': 'completed',
                    'conclusion': 'success',
                    'created_at': '2026-12-09T11:21:25Z',
                    'started_at': '2026-12-09T11:21:30Z',
                    'completed_at': '2026-12-09T11:24:00Z',
                    'steps': [
                        {
                            'name': 'Checksum and sign',
                            'conclusion': 'success',
                            'started_at': '2026-12-09T11:21:40Z',
                            'completed_at': '2026-12-09T11:22:10Z',
                        },
                    ],
                },
            ],
            '3001': [
                {
                    'id': 31,
                    'run_id': 3001,
                    'run_attempt': 1,
                    'name': 'validation / class functional (ubuntu-latest)',
                    'labels': ['ubuntu-latest'],
                    'status': 'completed',
                    'conclusion': 'success',
                    'created_at': '2026-12-22T01:00:05Z',
                    'started_at': '2026-12-22T01:00:15Z',
                    'completed_at': '2026-12-22T01:15:15Z',
                    'steps': [
                        {
                            'name': 'Run nextest class functional',
                            'conclusion': 'success',
                            'started_at': '2026-12-22T01:02:00Z',
                            'completed_at': '2026-12-22T01:14:00Z',
                        },
                    ],
                },
            ],
        },
    }


class CiReleaseSloTests(unittest.TestCase):
    def test_skipped_and_negative_timestamps_never_pollute_measured_durations(self):
        # Skipped job with -51m57s bogus timestamp -> classified as skipped, seconds=None
        iv_skip = slo.measure_interval(
            '2026-12-21T10:40:00Z', '2026-12-21T09:48:03Z', conclusion='skipped', status='completed'
        )
        self.assertEqual(iv_skip, {'seconds': None, 'status': 'skipped'})

        # Non-skipped job with -1m59s timestamp -> invalid_negative_timestamp, seconds=None
        iv_neg = slo.measure_interval(
            '2026-12-21T09:53:05Z', '2026-12-21T09:51:06Z', conclusion='failure', status='completed'
        )
        self.assertEqual(iv_neg['status'], 'invalid_negative_timestamp')
        self.assertIsNone(iv_neg['seconds'])
        self.assertEqual(iv_neg['raw_delta_seconds'], -119.0)

        # In-progress and missing timestamps
        self.assertEqual(
            slo.measure_interval('2026-12-21T09:00:00Z', None, status='in_progress')['status'],
            'in_progress',
        )
        self.assertEqual(
            slo.measure_interval(None, '2026-12-21T09:00:00Z', status='completed')['status'],
            'missing_timestamp',
        )

    def test_binomial_ci_95_matches_exact_clopper_pearson_benchmarks(self):
        # 30/30 pilot evidence -> ~90.5% one-sided 95% LCB (IMPLEMENTATION-PLAN.md §4)
        c30 = slo.binomial_ci_95(30, 30)
        self.assertEqual(c30['rate'], 1.0)
        self.assertAlmostEqual(c30['lcb95_one_sided'], 0.9050, places=3)
        self.assertEqual(c30['ci95_upper'], 1.0)

        # 149/149 clean runs -> 95% one-sided LCB > 0.98
        c149 = slo.binomial_ci_95(149, 149)
        self.assertGreater(c149['lcb95_one_sided'], 0.98)

        # 148/148 clean runs -> 95% one-sided LCB <= 0.98 (proving 149 is tight threshold)
        c148 = slo.binomial_ci_95(148, 148)
        self.assertLess(c148['lcb95_one_sided'], 0.98)

        # Interior & zero cases
        c50 = slo.binomial_ci_95(5, 10)
        self.assertEqual(c50['rate'], 0.5)
        self.assertGreater(c50['ci95_lower'], 0.18)
        self.assertLess(c50['ci95_upper'], 0.82)
        self.assertEqual(slo.binomial_ci_95(0, 0)['rate'], None)
        with self.assertRaises(ValueError):
            slo.binomial_ci_95(11, 10)

    def test_channel_worker_and_phase_classifications(self):
        self.assertEqual(slo.classify_channel({'head_branch': 'release/v0.16.0-rc.8', 'event': 'pull_request'}), 'rc')
        self.assertEqual(slo.classify_channel({'head_branch': 'release/v0.15.4', 'event': 'pull_request'}), 'stable')
        self.assertEqual(slo.classify_channel({'head_branch': 'release/pin-v0.16.0-rc.8', 'event': 'pull_request'}), 'pin_pr')
        self.assertEqual(slo.classify_channel({'head_branch': 'main', 'event': 'push', 'display_title': 'Merge pull request #123 from x/feat'}), 'main_push')
        self.assertEqual(slo.classify_channel({'head_branch': 'feat/foo', 'event': 'pull_request'}), 'ordinary_pr')

        self.assertEqual(slo.classify_worker_type({'labels': ['macos-release']}), 'macos-release')
        self.assertEqual(slo.classify_worker_type({'labels': ['self-hosted'], 'runner_name': 'worker-04-a'}), 'worker-04')
        self.assertEqual(slo.classify_worker_type({'labels': ['macos-15']}), 'github-hosted-macos')
        self.assertEqual(slo.classify_worker_type({'labels': ['windows-2025']}), 'github-hosted-windows')
        self.assertEqual(slo.classify_worker_type({'labels': ['ubuntu-24.04']}), 'github-hosted-linux')

        self.assertEqual(slo.classify_step_phase('Install pinned Rust toolchain'), 'dependency_restore')
        self.assertEqual(slo.classify_step_phase('Link with pinned rust-lld'), 'dependency_restore')
        self.assertEqual(
            slo.classify_step_phase('Install native Linux launch and link prerequisites'),
            'dependency_restore',
        )
        self.assertEqual(slo.classify_step_phase('Checksum and sign'), 'signing')
        self.assertEqual(slo.classify_step_phase('Publish', 'sign and publish'), 'signing')
        self.assertEqual(slo.classify_step_phase('Open the pin-only PR for CI and human merge'), 'merge_and_pin_wait')
        self.assertEqual(slo.classify_step_phase('Qualify AFL native targets'), 'qualification')
        self.assertEqual(slo.classify_step_phase('Always-on format, lint, policy and binary smoke'), 'compilation')
        self.assertEqual(slo.classify_step_phase('Upload artifact'), 'archive_transfer')
        self.assertEqual(slo.classify_step_phase('Fetch selected class receipts'), 'archive_transfer')
        self.assertEqual(slo.classify_step_phase('Run nextest class e2e'), 'shard_execution')
        self.assertEqual(slo.classify_step_phase('Run linker-wrapper'), 'linking')

    def test_intent_join_censored_denominator_and_unobservable_admission(self):
        raw = sample_raw()
        report = slo.analyze(raw)
        self.assertTrue(slo.validate_report(report))

        # Verify anomalies captured safely without negative measured durations
        self.assertEqual(report['timestamp_anomalies']['counts']['skipped'], 1)
        self.assertEqual(report['timestamp_anomalies']['counts']['invalid_negative_timestamp'], 1)

        # Verify all 4 release intents joined (rc.1 abandoned, rc.8 complete, rc.10 pin pending, 0.15.4 stable)
        by_ver = {o['version']: o for o in report['intents']}
        self.assertEqual(set(by_ver.keys()), {'0.15.4', '0.16.0-rc.1', '0.16.0-rc.8', '0.16.0-rc.10'})
        self.assertEqual(by_ver['0.16.0-rc.1']['status'], 'abandoned')
        self.assertEqual(by_ver['0.16.0-rc.8']['status'], 'completed_pinned')
        self.assertEqual(by_ver['0.16.0-rc.10']['status'], 'published_pin_pending')
        self.assertEqual(by_ver['0.15.4']['status'], 'completed_pinned')
        self.assertTrue(by_ver['0.15.4']['first_pass']['end_to_end'])
        self.assertFalse(by_ver['0.16.0-rc.8']['first_pass']['end_to_end'])

        # Pre-Phase-2 intents MUST mark admission_to_pin_merged as unobservable_historical
        self.assertEqual(
            by_ver['0.15.4']['intervals']['admission_to_pin_merged']['status'],
            'unobservable_historical',
        )

        # RC denominator MUST retain abandoned & incomplete intents (zero survivor bias!)
        rc_sum = report['intents_summary_by_channel']['rc']
        self.assertEqual(rc_sum['total_intents'], 3)
        self.assertEqual(rc_sum['completed_pinned_intents'], 1)
        self.assertEqual(rc_sum['incomplete_or_failed_intents'], 2)
        pr2pin = rc_sum['intervals']['pr_created_to_pin_merged']
        self.assertEqual(pr2pin['n_measured'], 1)
        self.assertEqual(pr2pin['n_censored_incomplete'], 2)
        # Within-cap denominator = 1 measured + 2 censored = 3 (not 1!)
        self.assertEqual(pr2pin['within_slo_cap']['trials'], 3)
        self.assertEqual(pr2pin['within_slo_cap']['successes'], 0)

        # Stable v0.15.4 finished PR->Pin in 28m (<= 35m cap)
        st_sum = report['intents_summary_by_channel']['stable']
        self.assertEqual(st_sum['total_intents'], 1)
        self.assertEqual(st_sum['intervals']['pr_created_to_pin_merged']['within_slo_cap']['successes'], 1)
        self.assertEqual(st_sum['intervals']['pr_created_to_pin_merged']['within_slo_cap']['trials'], 1)

        # sccache fallback detected from failed probe step; warm detected from explicit cache_state
        self.assertIn('sccache-fallback', report['segments']['by_cache_state'])
        self.assertIn('warm', report['segments']['by_cache_state'])
        self.assertIn('macos-release', report['segments']['by_worker_type'])

    def test_phase2_admitted_at_enables_measured_admission_interval(self):
        raw = sample_raw()
        raw['intent_admissions'] = [{'version': '0.15.4', 'admitted_at': '2026-12-09T11:13:00Z'}]
        report = slo.analyze(raw)
        st = next(o for o in report['intents'] if o['version'] == '0.15.4')
        self.assertEqual(st['intervals']['admission_to_pin_merged']['status'], 'measured')
        self.assertEqual(st['intervals']['admission_to_pin_merged']['seconds'], 900.0)

    def test_local_ci_step_and_linker_jsonl_parsing(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / 'metrics.jsonl'
            p.write_text('\n'.join([
                json.dumps({'schema': 'af.ci-step/1', 'label': 'lint', 'elapsed_seconds': 42.5, 'exit_code': 0}),
                json.dumps({'schema': 'af.ci-step/1', 'label': 'release-smoke', 'elapsed_seconds': 18.0, 'exit_code': 0}),
                json.dumps({'schema': 'af.ci-step/1', 'label': 'bogus-bool', 'elapsed_seconds': True, 'exit_code': 0}),
                json.dumps({'schema': 'af.linker-metric/1', 'label': 'rust-lld', 'elapsed_seconds': 6.25, 'exit_code': 0}),
            ]) + '\n', encoding='utf-8')
            parsed = slo.parse_ci_step_jsonl([str(p)])
            self.assertEqual(parsed['record_count'], 3)
            self.assertEqual(parsed['phase_totals_seconds']['compilation'], 42.5)
            self.assertEqual(parsed['phase_totals_seconds']['qualification'], 18.0)
            self.assertEqual(parsed['phase_totals_seconds']['linking'], 6.25)

    def test_wasted_runner_minutes_partial_full_and_failed_reruns(self):
        def make_job(jid, run_id, att, name, concl, dur_min, status='completed'):
            start = '2026-12-22T01:00:00Z'
            end = None
            if status == 'completed':
                end_dt = slo.parse_ts(start) + slo.dt.timedelta(minutes=dur_min)
                end = end_dt.isoformat().replace('+00:00', 'Z')
            return {
                'id': jid,
                'run_id': run_id,
                'run_attempt': att,
                'name': name,
                'labels': ['ubuntu-latest'],
                'status': status,
                'conclusion': concl,
                'created_at': start,
                'started_at': start,
                'completed_at': end,
                'steps': [],
            }

        # 1. Partial rerun ("Re-run failed jobs") that ends green:
        #    Att 1: Job A 10m pass, Job B 5m fail; Att 2: Job B 5m pass.
        #    Useful = 15m (Job A att1 + Job B att2); Wasted = 5m (Job B att1 only!).
        partial_run = {
            'id': 501, 'name': 'CI', 'path': '.github/workflows/ci.yml',
            'event': 'pull_request', 'head_branch': 'feat/partial', 'head_sha': 'a' * 40,
            'display_title': 'feat: partial rerun', 'status': 'completed', 'conclusion': 'success',
            'run_attempt': 2, 'created_at': '2026-12-22T01:00:00Z', 'updated_at': '2026-12-22T01:20:00Z',
        }
        partial_summary = slo._run_summary(partial_run, {
            501: [
                make_job(1, 501, 1, 'Job A', 'success', 10),
                make_job(2, 501, 1, 'Job B', 'failure', 5),
                make_job(3, 501, 2, 'Job B', 'success', 5),
            ],
        })
        self.assertEqual(partial_summary['total_runner_minutes'], 20.0)
        self.assertEqual(partial_summary['wasted_runner_minutes'], 5.0)
        self.assertFalse(partial_summary['first_pass'])
        self.assertTrue(partial_summary['eventual_success'])

        # 2. Full rerun ("Re-run all jobs") that ends green:
        #    Att 1: Job A 10m pass (superseded!), Job B 5m fail; Att 2: Job A 12m pass, Job B 6m pass.
        #    Useful = 18m (att 2); Wasted = 15m (att 1).
        full_run = dict(partial_run, id=502, head_branch='feat/full')
        full_summary = slo._run_summary(full_run, {
            502: [
                make_job(11, 502, 1, 'Job A', 'success', 10),
                make_job(12, 502, 1, 'Job B', 'failure', 5),
                make_job(13, 502, 2, 'Job A', 'success', 12),
                make_job(14, 502, 2, 'Job B', 'success', 6),
            ],
        })
        self.assertEqual(full_summary['total_runner_minutes'], 33.0)
        self.assertEqual(full_summary['wasted_runner_minutes'], 15.0)

        # 3. Failed run: all measured jobs are wasted.
        failed_run = dict(partial_run, id=503, conclusion='failure', run_attempt=1)
        failed_summary = slo._run_summary(failed_run, {
            503: [
                make_job(21, 503, 1, 'Job A', 'success', 10),
                make_job(22, 503, 1, 'Job B', 'failure', 5),
            ],
        })
        self.assertEqual(failed_summary['total_runner_minutes'], 15.0)
        self.assertEqual(failed_summary['wasted_runner_minutes'], 15.0)

        # 4. In-progress attempt 2: untouched passing Job A from att 1 is NOT wasted yet.
        inprog_run = dict(partial_run, id=504, status='in_progress', conclusion=None, run_attempt=2)
        inprog_summary = slo._run_summary(inprog_run, {
            504: [
                make_job(31, 504, 1, 'Job A', 'success', 10),
                make_job(32, 504, 1, 'Job B', 'failure', 5),
                make_job(33, 504, 2, 'Job B', None, 0, status='in_progress'),
            ],
        })
        self.assertEqual(inprog_summary['total_runner_minutes'], 15.0)
        self.assertEqual(inprog_summary['wasted_runner_minutes'], 5.0)

        # 5. Skipped workflow run is neither first_pass failure nor eventual failure.
        skipped_run = dict(partial_run, id=505, conclusion='skipped', run_attempt=1)
        skipped_summary = slo._run_summary(skipped_run, {505: []})
        self.assertIsNone(skipped_summary['first_pass'])
        self.assertIsNone(skipped_summary['eventual_success'])

    def test_main_push_pin_merge_and_ordinary_pr_titles_not_misclassified(self):
        raw = sample_raw()
        # Add a post-merge main push for Pin PR v0.15.4 — MUST stay main_push, NOT pin_ci_runs!
        raw['workflow_runs'].append({
            'id': 4001,
            'name': 'Release',
            'path': '.github/workflows/release.yml',
            'event': 'push',
            'head_branch': 'main',
            'head_sha': '5' * 40,
            'display_title': 'Pin af 0.15.4 in .af/af.lock (#1301)',
            'status': 'completed',
            'conclusion': 'success',
            'run_attempt': 1,
            'created_at': '2026-12-09T11:28:05Z',
            'updated_at': '2026-12-09T11:29:00Z',
        })
        # Add an ordinary PR whose title mentions Pin af 0.15.4 — MUST NOT overwrite v0.15.4 pin_pr!
        raw['pull_requests'].append({
            'number': 1500,
            'title': 'fix: Pin af 0.15.4 check edge case',
            'state': 'open',
            'draft': False,
            'created_at': '2026-12-10T01:00:00Z',
            'merged_at': None,
            'closed_at': None,
            'head': {'ref': 'fix/pin-edge-case', 'sha': '7' * 40},
            'merge_commit_sha': None,
            'labels': [],
        })
        # Add an earlier abandoned release PR for v0.15.4 AFTER the merged one to verify deterministic rank.
        raw['pull_requests'].append({
            'number': 1299,
            'title': 'release: v0.15.4',
            'state': 'closed',
            'draft': False,
            'created_at': '2026-12-09T10:00:00Z',
            'merged_at': None,
            'closed_at': '2026-12-09T10:30:00Z',
            'head': {'ref': 'release/v0.15.4', 'sha': '8' * 40},
            'merge_commit_sha': None,
            'labels': [],
        })

        self.assertEqual(slo.classify_channel(raw['workflow_runs'][-1]), 'main_push')
        report = slo.analyze(raw)
        st = next(o for o in report['intents'] if o['version'] == '0.15.4')
        self.assertEqual(st['release_pr']['number'], 1300)
        self.assertEqual(st['pin_pr']['number'], 1301)
        self.assertEqual(len(st['runs']['pin_ci']), 1)
        self.assertTrue(st['first_pass']['pin_ci'])
        self.assertTrue(st['first_pass']['end_to_end'])

    def test_collect_fails_closed_on_fetch_error_and_paginates(self):
        # 1. Default fail-closed behavior when a job-attempt fetch fails (NEVER silently skips!).
        def fake_api_failing(endpoint, **_kw):
            if 'workflows/ci.yml/runs' in endpoint:
                return {'workflow_runs': [{'id': 9001, 'run_attempt': 2}]}
            if 'workflows/release.yml/runs' in endpoint:
                return {'workflow_runs': []}
            if '/attempts/2/jobs' in endpoint:
                raise RuntimeError('HTTP 502 Bad Gateway')
            if '/attempts/1/jobs' in endpoint:
                return {'jobs': [{'id': 1, 'run_attempt': 1}]}
            return []

        with mock.patch.object(slo, '_gh_api_json', side_effect=fake_api_failing):
            with self.assertRaisesRegex(RuntimeError, 'failed to fetch jobs for run 9001 attempt 2'):
                slo.collect_github('owner/repo', ci_limit=1, release_limit=0, workers=1)

            # With opt-in allow_partial=True, the failure is explicitly recorded (never silent).
            partial = slo.collect_github(
                'owner/repo', ci_limit=1, release_limit=0, workers=1, allow_partial=True
            )
            meta = partial['collection_metadata']
            self.assertFalse(meta['complete'])
            self.assertEqual(len(meta['fetch_errors']), 1)
            self.assertEqual(meta['fetch_errors'][0]['run_id'], 9001)
            self.assertEqual(meta['fetch_errors'][0]['attempt'], 2)
            analyzed = slo.analyze(partial)
            self.assertFalse(analyzed['collection_completeness']['is_complete'])
            self.assertEqual(analyzed['collection_completeness']['fetch_error_count'], 1)

        # 2. Pagination (>100 jobs across 2 pages) and omitted-attempts tracking.
        page1_jobs = [{'id': i, 'run_attempt': 1} for i in range(1, 101)]
        page2_jobs = [{'id': 101, 'run_attempt': 1}, {'id': 102, 'run_attempt': 1}]

        def fake_api_paginated(endpoint, **_kw):
            if 'workflows/ci.yml/runs' in endpoint:
                return {'workflow_runs': [{'id': 9002, 'run_attempt': 5}]}
            if 'workflows/release.yml/runs' in endpoint:
                return {'workflow_runs': []}
            if '/attempts/1/jobs' in endpoint and '&page=1' in endpoint:
                return {'jobs': page1_jobs}
            if '/attempts/1/jobs' in endpoint and '&page=2' in endpoint:
                return {'jobs': page2_jobs}
            if '/attempts/5/jobs' in endpoint:
                return {'jobs': [{'id': 200, 'run_attempt': 5}]}
            if '/attempts/' in endpoint:
                att = int(endpoint.split('/attempts/')[1].split('/')[0])
                return {'jobs': [{'id': 200 + att, 'run_attempt': att}]}
            return []

        with mock.patch.object(slo, '_gh_api_json', side_effect=fake_api_paginated):
            sampled = slo.collect_github(
                'owner/repo', ci_limit=1, release_limit=0, max_job_attempts_per_run=1, workers=1
            )
            self.assertEqual(len(sampled['jobs_by_run']['9002']), 103)
            self.assertEqual(sampled['collection_metadata']['omitted_attempts_by_run'], {'9002': [2, 3, 4]})
            self.assertFalse(sampled['collection_metadata']['complete'])

            complete = slo.collect_github(
                'owner/repo', ci_limit=1, release_limit=0, max_job_attempts_per_run=0, workers=1
            )
            self.assertEqual(complete['collection_metadata']['omitted_attempts_by_run'], {})
            self.assertTrue(complete['collection_metadata']['complete'])

    def test_validate_report_fails_closed_on_contract_violations(self):
        report = slo.analyze(sample_raw())
        bad_schema = dict(report, schema='wrong/1')
        with self.assertRaisesRegex(ValueError, 'unexpected schema'):
            slo.validate_report(bad_schema)

        bad_neg = json.loads(json.dumps(report))
        bad_neg['phases_seconds']['compilation']['min'] = -5.0
        with self.assertRaisesRegex(ValueError, 'negative duration'):
            slo.validate_report(bad_neg)

        bad_denom = json.loads(json.dumps(report))
        bad_denom['intents'][0]['denominator_included'] = False
        with self.assertRaisesRegex(ValueError, 'omitted from denominator'):
            slo.validate_report(bad_denom)

        bad_wasted = json.loads(json.dumps(report))
        first_ch = next(iter(bad_wasted['segments']['by_channel']))
        bad_wasted['segments']['by_channel'][first_ch]['wasted_runner_minutes'] = (
            bad_wasted['segments']['by_channel'][first_ch]['total_runner_minutes'] + 10.0
        )
        with self.assertRaisesRegex(ValueError, 'invalid runner minutes'):
            slo.validate_report(bad_wasted)

    def test_cli_analyze_report_and_schema_check_roundtrip(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            raw_path = root / 'raw.json'
            out_json = root / 'slo.json'
            out_md = root / 'slo.md'
            raw_path.write_text(json.dumps(sample_raw()), encoding='utf-8')

            res = subprocess.run(
                [sys.executable, '-I', str(TOOL), 'analyze',
                 '--input', str(raw_path), '--output', str(out_json), '--markdown', str(out_md)],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue(out_json.exists())
            md_text = out_md.read_text(encoding='utf-8')
            self.assertIn('# CI & Release SLO Telemetry Summary', md_text)
            self.assertIn('Release Intents by Channel', md_text)

            chk = subprocess.run(
                [sys.executable, '-I', str(TOOL), 'schema-check', '--input', str(out_json)],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(chk.returncode, 0, chk.stderr)
            self.assertIn('OK:', chk.stdout)

    def test_collect_rejects_malformed_repo_selector(self):
        with self.assertRaisesRegex(ValueError, 'invalid repository selector'):
            slo.collect_github('../bad/repo')

    def test_phase0_issue_register_contract(self):
        register_path = ROOT / 'docs/ci-issue-register.json'
        self.assertTrue(register_path.exists(), 'docs/ci-issue-register.json must exist')
        doc = json.loads(register_path.read_text(encoding='utf-8'))
        self.assertEqual(doc['schema'], 'af.ci-issue-register/1')
        summary = doc['scan_summary']
        issues = doc['issues']
        self.assertEqual(summary['included_ci_release_issues'], len(issues))
        self.assertGreaterEqual(len(issues), 414)
        self.assertGreater(summary['range_1_to_581_included'], 0)
        seen = set()
        required_keys = {
            'issue', 'title', 'state', 'url', 'labels', 'range_bucket',
            'blocker_id', 'environment', 'root_cause', 'current_status', 'regression_test_id',
        }
        valid_envs = {'gha', 'local-worker', 'macos', 'nightly'}
        valid_blockers = {f'B{i}' for i in range(1, 10)}
        for row in issues:
            self.assertTrue(required_keys <= set(row.keys()))
            self.assertNotIn(row['issue'], seen)
            seen.add(row['issue'])
            self.assertIn(row['environment'], valid_envs)
            self.assertIn(row['blocker_id'], valid_blockers)
            self.assertIn(row['state'], {'open', 'closed'})
        # Verify internal summary counts match issue rows exactly.
        self.assertEqual([r['issue'] for r in issues], sorted(r['issue'] for r in issues))
        self.assertEqual(summary['open_count'], sum(1 for r in issues if r['state'] == 'open'))
        self.assertEqual(summary['closed_count'], sum(1 for r in issues if r['state'] == 'closed'))
        self.assertEqual(summary['range_1_to_581_included'], sum(1 for r in issues if r['range_bucket'] == '1-581'))
        self.assertEqual(summary['range_582_to_1476_included'], sum(1 for r in issues if r['range_bucket'] == '582-1476'))
        self.assertEqual(summary['by_blocker'], dict(sorted(Counter(r['blocker_id'] for r in issues).items())))
        self.assertEqual(
            summary['open_by_blocker'],
            dict(sorted(Counter(r['blocker_id'] for r in issues if r['state'] == 'open').items())),
        )
        self.assertEqual(summary['by_environment'], dict(sorted(Counter(r['environment'] for r in issues).items())))
        # All key plan-cited issues must be present in the register.
        for num in (161, 331, 581, 654, 723, 729, 779, 915, 954, 1006, 1023, 1025,
                    1083, 1094, 1098, 1146, 1149, 1178, 1183, 1186, 1200, 1208, 1339, 1396):
            self.assertIn(num, seen, f'plan-cited issue #{num} missing from register')


if __name__ == '__main__':
    unittest.main()
