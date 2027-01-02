#!/usr/bin/env python3
"""Unit and negative-control tests for scripts/qualify-release-local.py (GA 25)."""
from __future__ import annotations

import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True

SCRIPT_PATH = Path(__file__).resolve().with_name('qualify-release-local.py')
_SPEC = importlib.util.spec_from_file_location('qualify_release_local', str(SCRIPT_PATH))
QRL = importlib.util.module_from_spec(_SPEC)
assert _SPEC and _SPEC.loader
_SPEC.loader.exec_module(QRL)


def make_valid_manifest(*, version: str = '0.16.1', prior_version: str = '0.16.0', signature_status: str = 'signed') -> dict:
    source_sha = 'a35bcf99af575034d654c6fa2f58601a31b39ffd'
    manifest = {
        'schema': QRL.MANIFEST_SCHEMA,
        'repository': 'PakhomovAlexander/afactory',
        'version': version,
        'source_sha': source_sha,
        'lock_digest': 'sha256:' + '2' * 64,
        'signature_status': signature_status,
        'reservation_id': 'res-v0.16.1-ga25-001',
        'install_snippet': (
            f'curl --proto \'=https\' --tlsv1.2 -fsSL '
            f'https://github.com/PakhomovAlexander/afactory/releases/download/v{version}/install.sh '
            f'| AF_INSTALL_VERSION={version} sh'
        ),
        'targets': {
            'x86_64-unknown-linux-musl': {
                'os_arch': 'x86_64-unknown-linux-musl',
                'asset': f'af-v{version}-x86_64-unknown-linux-musl.tar.gz',
                'archive_sha256': 'a' * 64,
                'binary_sha256': 'b' * 64,
                'signature_status': signature_status,
            },
            'aarch64-unknown-linux-musl': {
                'os_arch': 'aarch64-unknown-linux-musl',
                'asset': f'af-v{version}-aarch64-unknown-linux-musl.tar.gz',
                'archive_sha256': 'c' * 64,
                'binary_sha256': 'd' * 64,
                'signature_status': signature_status,
            },
            'aarch64-apple-darwin': {
                'os_arch': 'aarch64-apple-darwin',
                'asset': f'af-v{version}-aarch64-apple-darwin.tar.gz',
                'archive_sha256': 'e' * 64,
                'binary_sha256': 'f' * 64,
                'signature_status': signature_status,
            },
        },
        'prior_stable': {
            'version': prior_version,
            'signature_status': 'signed',
            'targets': {
                'x86_64-unknown-linux-musl': {
                    'os_arch': 'x86_64-unknown-linux-musl',
                    'asset': f'af-v{prior_version}-x86_64-unknown-linux-musl.tar.gz',
                    'archive_sha256': '3' * 64,
                    'binary_sha256': '4' * 64,
                },
                'aarch64-unknown-linux-musl': {
                    'os_arch': 'aarch64-unknown-linux-musl',
                    'asset': f'af-v{prior_version}-aarch64-unknown-linux-musl.tar.gz',
                    'archive_sha256': '5' * 64,
                    'binary_sha256': '6' * 64,
                },
                'aarch64-apple-darwin': {
                    'os_arch': 'aarch64-apple-darwin',
                    'asset': f'af-v{prior_version}-aarch64-apple-darwin.tar.gz',
                    'archive_sha256': '7' * 64,
                    'binary_sha256': '8' * 64,
                },
            },
        },
        'limits': {
            'spend_cap_usd': '2.00',
            'max_tokens': 500000,
            'max_wall_seconds': 900,
            'allowed_permissions': ['local_workspace_write', 'provider_inference_bounded'],
            'allowed_providers': ['codex-personal', 'claude-subscription', 'antigravity'],
        },
    }
    manifest['manifest_sha256'] = QRL.canonical_manifest_digest(manifest)
    return manifest


IMAGE_SHA = 'sha256:' + '9' * 64


class QualifyReleaseLocalTests(unittest.TestCase):
    def test_clean_lane_full_mock_pass_and_scorecard_schema(self):
        manifest = make_valid_manifest()
        driver = QRL.FixtureMockDriver()
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=driver,
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_PASS)
        self.assertFalse(entry['release_qualifying'])
        self.assertEqual(entry['evidence_class'], 'fixture_verification_only')
        self.assertEqual(entry['driver_mode'], 'fixture')
        self.assertEqual(entry['key'], {
            'os_arch': 'x86_64-unknown-linux-musl',
            'image_sha256': IMAGE_SHA,
            'lane': QRL.LANE_CLEAN,
            'provider_route': 'codex-personal',
        })
        check_ids = [c['id'] for c in entry['checks']]
        self.assertEqual(tuple(check_ids), QRL.CLEAN_LANE_REQUIRED_CHECKS)
        self.assertTrue(all(c['status'] == QRL.STATUS_PASS for c in entry['checks']))
        self.assertTrue(entry['cost']['within_cap'])
        self.assertEqual(entry['failures'], [])
        self.assertEqual(entry['blockers'], [])

        scorecard = QRL.build_scorecard(manifest, [entry])
        self.assertEqual(scorecard['schema'], QRL.SCORECARD_SCHEMA)
        self.assertEqual(scorecard['revision'], QRL.GA_REVISION)
        self.assertEqual(scorecard['overall_status'], QRL.STATUS_PASS)
        self.assertFalse(scorecard['release_qualifying'])
        self.assertFalse(scorecard['ga19_standalone_provider_campaign'])
        self.assertEqual(scorecard['summary'], {
            'total_entries': 1,
            'passed_entries': 1,
            'blocked_entries': 0,
            'failed_entries': 0,
        })

        md = QRL.render_markdown_summary(scorecard)
        self.assertIn(QRL.SCORECARD_SCHEMA, md)
        self.assertIn('clean_install', md)
        self.assertIn('**GA 19 standalone read-only provider campaign:** excluded', md)
        self.assertEqual(QRL.find_redaction_leaks(md), [])

    def test_upgrade_lane_full_mock_pass_prior_preserved_and_rollback(self):
        manifest = make_valid_manifest()
        driver = QRL.FixtureMockDriver()
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='aarch64-apple-darwin',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=driver,
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_PASS)
        self.assertEqual(entry['prior_stable_version'], '0.16.0')
        check_ids = [c['id'] for c in entry['checks']]
        self.assertEqual(tuple(check_ids), QRL.UPGRADE_LANE_REQUIRED_CHECKS)
        self.assertTrue(all(c['status'] == QRL.STATUS_PASS for c in entry['checks']))
        by_id = {c['id']: c for c in entry['checks']}
        self.assertTrue(by_id['unfinished_work_warning_and_no_implicit_migration']['evidence']['prior_store_digest_unchanged'])
        self.assertEqual(by_id['rollback_and_prior_work_resume']['evidence']['active_version_after_rollback'], '0.16.0')
        self.assertEqual(by_id['rollback_and_prior_work_resume']['evidence']['settlement_count'], 1)

    def test_live_mode_authorized_pass_marks_release_qualifying(self):
        manifest = make_valid_manifest()
        # Simulate a genuine non-mock live VM driver completing all checks cleanly.
        driver = QRL.FixtureMockDriver(disguise_as_live=True)
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=driver,
            require_live=True,
        )
        self.assertEqual(entry['status'], QRL.STATUS_PASS)
        self.assertTrue(entry['release_qualifying'])
        self.assertEqual(entry['evidence_class'], 'live_release_qualifying')
        scorecard = QRL.build_scorecard(manifest, [entry])
        self.assertTrue(scorecard['release_qualifying'])

    def test_dirty_starting_environment_must_fail(self):
        manifest = make_valid_manifest()
        driver = QRL.FixtureMockDriver({
            'clean_env_leaks': [
                'existing af binary at /Users/alice/.local/bin/af',
                'leaked environment variable: OPENAI_API_KEY',
            ],
        })
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=driver,
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_FAIL)
        by_id = {c['id']: c for c in entry['checks']}
        self.assertEqual(by_id['clean_environment_isolation']['status'], QRL.STATUS_FAIL)
        self.assertEqual(by_id['clean_environment_isolation']['reason_code'], 'dirty_starting_environment')
        self.assertEqual(by_id['signed_install_and_idempotence']['status'], QRL.STATUS_BLOCKED)
        self.assertEqual(by_id['fixture_cleanup_and_leak_check']['status'], QRL.STATUS_PASS)
        # Ensure operator username was redacted in failure detail.
        self.assertNotIn('/Users/alice', json.dumps(entry))

    def test_real_filesystem_clean_environment_leak_detector(self):
        with tempfile.TemporaryDirectory(prefix='af-ga25-clean-env-') as tmp:
            root = Path(tmp)
            home = root / 'home'
            xdg = {
                'XDG_BIN_HOME': home / '.local/bin',
                'XDG_DATA_HOME': home / '.local/share',
                'XDG_CONFIG_HOME': home / '.config',
                'XDG_STATE_HOME': home / '.local/state',
                'XDG_CACHE_HOME': home / '.cache',
            }
            home.mkdir(parents=True)
            base_env = {'HOME': str(home), 'PATH': '/usr/bin:/bin'}
            ok, leaks = QRL.check_clean_env_snapshot(home, xdg, base_env)
            self.assertTrue(ok)
            self.assertEqual(leaks, [])

            # Inject leaked ~/.local/bin/af, ~/.config/af, ~/.codex, and credential env var.
            (home / '.local/bin').mkdir(parents=True)
            (home / '.local/bin/af').write_text('#!/bin/sh\n', encoding='utf-8')
            (home / '.config/af').mkdir(parents=True)
            (home / '.codex').mkdir(parents=True)
            dirty_env = {**base_env, 'OPENAI_API_KEY': 'sk-test1234567890abcdef'}
            ok2, leaks2 = QRL.check_clean_env_snapshot(home, xdg, dirty_env)
            self.assertFalse(ok2)
            joined = '\n'.join(leaks2)
            self.assertIn('.local/bin/af', joined)
            self.assertIn('XDG_CONFIG_HOME', joined)
            self.assertIn('.codex', joined)
            self.assertIn('OPENAI_API_KEY', joined)

    def test_tampered_archive_and_signature_must_fail(self):
        manifest = make_valid_manifest()
        for override in ({'tampered_archive_accepted': True}, {'tampered_signature_accepted': True}):
            with self.subTest(override=override):
                entry = QRL.run_lane(
                    manifest,
                    lane=QRL.LANE_CLEAN,
                    os_arch='x86_64-unknown-linux-musl',
                    image_sha256=IMAGE_SHA,
                    provider_route='codex-personal',
                    driver=QRL.FixtureMockDriver(override),
                    require_live=False,
                )
                self.assertEqual(entry['status'], QRL.STATUS_FAIL)
                by_id = {c['id']: c for c in entry['checks']}
                self.assertEqual(by_id['tampered_signature_and_archive_refusal']['status'], QRL.STATUS_FAIL)
                self.assertEqual(by_id['tampered_signature_and_archive_refusal']['reason_code'], 'tampered_artifact_accepted')

        tampered_manifest = make_valid_manifest(signature_status='tampered')
        entry3 = QRL.run_lane(
            tampered_manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
        )
        self.assertEqual(entry3['status'], QRL.STATUS_FAIL)
        self.assertEqual(entry3['checks'][0]['reason_code'], 'tampered_signature_status')

    def test_missing_prerequisite_not_refused_must_fail(self):
        manifest = make_valid_manifest()
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'missing_prereq_exit_code': 0}),
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_FAIL)
        by_id = {c['id']: c for c in entry['checks']}
        self.assertEqual(by_id['missing_prerequisite_refusal']['status'], QRL.STATUS_FAIL)

    def test_unconfigured_refusal_missing_setup_action_must_fail(self):
        manifest = make_valid_manifest()
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'unconfigured_setup_action': 'error: unavailable'}),
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_FAIL)
        by_id = {c['id']: c for c in entry['checks']}
        self.assertEqual(by_id['unconfigured_refusal_and_setup_action']['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            by_id['unconfigured_refusal_and_setup_action']['reason_code'],
            'unconfigured_refusal_missing_setup_action',
        )

    def test_silent_fallback_to_mock_when_live_required_must_fail(self):
        manifest = make_valid_manifest()
        # Case 1: Mock driver passed directly while require_live=True.
        entry1 = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=True,
        )
        self.assertEqual(entry1['status'], QRL.STATUS_FAIL)
        by_id1 = {c['id']: c for c in entry1['checks']}
        self.assertEqual(by_id1['host_and_platform_eligibility']['status'], QRL.STATUS_FAIL)
        self.assertEqual(by_id1['host_and_platform_eligibility']['reason_code'], 'silent_mock_fallback_refused')

        # Case 2: Live-marked driver silently falling back to mock during provider/workflow step.
        entry2 = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'silent_mock_fallback': True}, disguise_as_live=True),
            require_live=True,
        )
        self.assertEqual(entry2['status'], QRL.STATUS_FAIL)
        by_id2 = {c['id']: c for c in entry2['checks']}
        self.assertEqual(by_id2['provider_consent_and_connection']['status'], QRL.STATUS_FAIL)
        self.assertEqual(by_id2['provider_consent_and_connection']['reason_code'], 'silent_mock_fallback_refused')

    def test_missing_live_grant_and_provider_record_blocked_never_pass(self):
        manifest = make_valid_manifest()
        for override, expected_code in (
            ({'missing_live_grant': True}, 'missing_live_provider_grant'),
            ({'live_provider_unavailable': True}, 'live_provider_unavailable'),
        ):
            with self.subTest(expected_code=expected_code):
                entry = QRL.run_lane(
                    manifest,
                    lane=QRL.LANE_CLEAN,
                    os_arch='x86_64-unknown-linux-musl',
                    image_sha256=IMAGE_SHA,
                    provider_route='codex-personal',
                    driver=QRL.FixtureMockDriver(override, disguise_as_live=True),
                    require_live=True,
                )
                self.assertEqual(entry['status'], QRL.STATUS_BLOCKED)
                self.assertNotEqual(entry['status'], QRL.STATUS_PASS)
                self.assertFalse(entry['release_qualifying'])
                by_id = {c['id']: c for c in entry['checks']}
                self.assertEqual(by_id['provider_consent_and_connection']['status'], QRL.STATUS_BLOCKED)
                self.assertEqual(by_id['provider_consent_and_connection']['reason_code'], expected_code)
                self.assertEqual(by_id['bounded_multi_agent_workflow']['status'], QRL.STATUS_BLOCKED)
                self.assertEqual(by_id['fixture_cleanup_and_leak_check']['status'], QRL.STATUS_PASS)

        # Real LocalShellDriver grant validator checks.
        shell = QRL.LocalShellDriver()
        self.assertEqual(
            shell.check_live_provider_authorization(manifest, 'codex-personal', None)['reason_code'],
            'missing_live_provider_grant',
        )
        expired_grant = {
            'grant_id': 'g-1',
            'approved_by': 'owner',
            'expires_utc': '2020-01-01T00:00:00Z',
            'allowed_providers': ['codex-personal'],
            'spend_cap_usd': '5.00',
            'live_provider_ready': True,
        }
        self.assertEqual(
            shell.check_live_provider_authorization(manifest, 'codex-personal', expired_grant)['reason_code'],
            'expired_live_provider_grant',
        )

    def test_missing_real_mac_hardware_and_unsigned_manifest_record_blocked(self):
        manifest = make_valid_manifest()
        mac_entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='aarch64-apple-darwin',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'is_real_mac_hardware': False}, disguise_as_live=True),
            require_live=True,
        )
        self.assertEqual(mac_entry['status'], QRL.STATUS_BLOCKED)
        by_id = {c['id']: c for c in mac_entry['checks']}
        self.assertEqual(by_id['host_and_platform_eligibility']['reason_code'], 'missing_real_mac_hardware')

        provisional = make_valid_manifest(signature_status='provisional')
        prov_entry = QRL.run_lane(
            provisional,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(disguise_as_live=True),
            require_live=True,
        )
        self.assertEqual(prov_entry['status'], QRL.STATUS_BLOCKED)
        self.assertEqual(prov_entry['checks'][0]['reason_code'], 'unsigned_or_provisional_manifest')

    def test_duplicate_settlement_on_resume_must_fail(self):
        manifest = make_valid_manifest()
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'resume_settlement_count': 2}),
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_FAIL)
        by_id = {c['id']: c for c in entry['checks']}
        self.assertEqual(by_id['approval_rejection_and_interrupt_resume']['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            by_id['approval_rejection_and_interrupt_resume']['reason_code'],
            'duplicate_settlement_on_resume',
        )

        # Also check duplicate settlement on upgrade-lane rollback.
        upg_entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'rollback_settlement_count': 2}),
            require_live=False,
        )
        self.assertEqual(upg_entry['status'], QRL.STATUS_FAIL)
        upg_by_id = {c['id']: c for c in upg_entry['checks']}
        self.assertEqual(
            upg_by_id['rollback_and_prior_work_resume']['reason_code'],
            'duplicate_settlement_or_effect_on_rollback',
        )

    def test_stale_manifest_sha_and_snippet_mismatch_must_fail(self):
        manifest = make_valid_manifest()
        # 1. Caller expected manifest SHA mismatch.
        entry1 = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
            expected_manifest_sha256='sha256:' + '0' * 64,
        )
        self.assertEqual(entry1['status'], QRL.STATUS_FAIL)
        self.assertEqual(entry1['checks'][0]['reason_code'], 'stale_manifest_sha_mismatch')

        # 2. Manifest self-declared digest tampered after mutation.
        mutated = copy.deepcopy(manifest)
        mutated['source_sha'] = '1' * 40
        entry2 = QRL.run_lane(
            mutated,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
        )
        self.assertEqual(entry2['status'], QRL.STATUS_FAIL)
        self.assertEqual(entry2['checks'][0]['reason_code'], 'stale_manifest_sha_mismatch')

        # 3. Install snippet pinning rc version for a stable manifest must fail boundary check.
        bad_snippet = make_valid_manifest(version='0.16.1')
        bad_snippet['install_snippet'] = (
            'curl -fsSL https://github.com/PakhomovAlexander/afactory/releases/download/v0.16.1-rc.1/install.sh '
            '| AF_INSTALL_VERSION=0.16.1-rc.1 sh'
        )
        bad_snippet['manifest_sha256'] = QRL.canonical_manifest_digest(bad_snippet)
        entry3 = QRL.run_lane(
            bad_snippet,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
        )
        self.assertEqual(entry3['status'], QRL.STATUS_FAIL)
        self.assertEqual(entry3['checks'][0]['reason_code'], 'install_snippet_version_mismatch')

    def test_local_user_path_and_secret_redaction(self):
        manifest = make_valid_manifest()
        driver = QRL.FixtureMockDriver({
            'resolved_af_path': '/Users/secretuser/.local/bin/af',
            'raw_output_sample': (
                'ran from /Users/secretuser/work and /home/bob/src '
                'temp=/var/folders/ab/cd1234/T/af-ga25-clean_install-xyz/home/.local/bin/af '
                'OPENAI_API_KEY=non_sk_custom_value GH_TOKEN=non_ghp_custom_val '
                'token ghp_0123456789abcdef0123 key sk-secretapikey99887766 '
                'Bearer eyJhbGciOiJIUzI1NiJ9.secretpayload contact alice@private-domain.org'
            ),
            'workflow_output_excerpt': 'edited /Users/secretuser/tmp/repo/src/lib.rs',
        })
        # Verify find_redaction_leaks catches prefixed env secrets and macOS /var/folders before redaction.
        self.assertIn('kv_secret', QRL.find_redaction_leaks('OPENAI_API_KEY=non_sk_custom_value'))
        self.assertIn('kv_secret', QRL.find_redaction_leaks('GH_TOKEN=non_ghp_custom_val'))
        self.assertIn('mac_tmpdir', QRL.find_redaction_leaks('/var/folders/ab/cd1234/T/af-ga25-x/home/.local'))

        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=driver,
            require_live=False,
        )
        scorecard = QRL.build_scorecard(manifest, [entry])
        raw_json = json.dumps(scorecard)
        md = QRL.render_markdown_summary(scorecard)

        for blob in (raw_json, md):
            self.assertNotIn('/Users/secretuser', blob)
            self.assertNotIn('/home/bob', blob)
            self.assertNotIn('/var/folders/ab/cd1234/T', blob)
            self.assertNotIn('non_sk_custom_value', blob)
            self.assertNotIn('non_ghp_custom_val', blob)
            self.assertNotIn('ghp_0123456789abcdef0123', blob)
            self.assertNotIn('sk-secretapikey99887766', blob)
            self.assertNotIn('eyJhbGciOiJIUzI1NiJ9.secretpayload', blob)
            self.assertNotIn('alice@private-domain.org', blob)
            self.assertEqual(QRL.find_redaction_leaks(blob), [])

        self.assertIn('<HOME>/.local/bin/af', raw_json)
        self.assertIn('<TMPDIR>/af-ga25-clean_install-xyz/home/.local/bin/af', raw_json)
        self.assertNotIn('af-ga25-clean_install-xyz<HOME>', raw_json)
        self.assertIn('OPENAI_API_KEY=<REDACTED>', raw_json)
        self.assertIn('GH_TOKEN=<REDACTED>', raw_json)
        self.assertIn('<REDACTED_TOKEN>', raw_json)
        self.assertIn('<REDACTED_SECRET>', raw_json)
        self.assertIn('<REDACTED_EMAIL>', raw_json)

    def test_unsigned_install_snippet_variants_refused(self):
        for flag in ('AF_INSTALL_ALLOW_UNSIGNED=1', 'AF_INSTALL_ALLOW_UNSIGNED=true', '--allow-unsigned'):
            with self.subTest(flag=flag):
                m = make_valid_manifest()
                m['install_snippet'] = (
                    f'curl -fsSL https://github.com/PakhomovAlexander/afactory/releases/download/v0.16.1/install.sh '
                    f'| AF_INSTALL_VERSION=0.16.1 {flag} sh'
                )
                m['manifest_sha256'] = QRL.canonical_manifest_digest(m)
                entry = QRL.run_lane(
                    m,
                    lane=QRL.LANE_CLEAN,
                    os_arch='x86_64-unknown-linux-musl',
                    image_sha256=IMAGE_SHA,
                    provider_route='codex-personal',
                    driver=QRL.FixtureMockDriver(),
                    require_live=False,
                )
                self.assertEqual(entry['status'], QRL.STATUS_FAIL)
                self.assertEqual(entry['checks'][0]['reason_code'], 'unsigned_install_snippet_refused')

    def test_ga19_standalone_campaign_refused(self):
        manifest = make_valid_manifest()
        manifest['ga19_standalone_provider_campaign'] = True
        manifest['manifest_sha256'] = QRL.canonical_manifest_digest(manifest)
        entry = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
        )
        self.assertEqual(entry['status'], QRL.STATUS_FAIL)
        self.assertEqual(entry['checks'][0]['reason_code'], 'ga19_excluded_campaign_refused')

    def test_upgrade_implicit_migration_and_wrong_rollback_runtime_fail(self):
        manifest = make_valid_manifest()
        entry1 = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'implicit_migration_detected': True}),
            require_live=False,
        )
        self.assertEqual(entry1['status'], QRL.STATUS_FAIL)
        by_id1 = {c['id']: c for c in entry1['checks']}
        self.assertEqual(
            by_id1['unfinished_work_warning_and_no_implicit_migration']['reason_code'],
            'implicit_migration_detected',
        )

        entry2 = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'resumed_runtime_version': '0.16.1'}),
            require_live=False,
        )
        self.assertEqual(entry2['status'], QRL.STATUS_FAIL)
        by_id2 = {c['id']: c for c in entry2['checks']}
        self.assertEqual(
            by_id2['rollback_and_prior_work_resume']['reason_code'],
            'rollback_runtime_or_store_mismatch',
        )

    def test_spend_cap_forbidden_permission_and_silent_login_fail(self):
        manifest = make_valid_manifest()
        over_cap = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'workflow_cost_usd': '9.50'}),
            require_live=False,
        )
        self.assertEqual(over_cap['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in over_cap['checks']}['bounded_multi_agent_workflow']['reason_code'],
            'spend_cap_exceeded',
        )

        silent_login = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'silent_login': True}),
            require_live=False,
        )
        self.assertEqual(silent_login['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in silent_login['checks']}['provider_consent_and_connection']['reason_code'],
            'provider_auth_negative_failed',
        )

        paid_probe = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'paid_probe': True}),
            require_live=False,
        )
        self.assertEqual(paid_probe['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in paid_probe['checks']}['provider_consent_and_connection']['reason_code'],
            'provider_auth_negative_failed',
        )

        bad_obs_perm = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'observed_permissions': ['github_push']}),
            require_live=False,
        )
        self.assertEqual(bad_obs_perm['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in bad_obs_perm['checks']}['bounded_multi_agent_workflow']['reason_code'],
            'unauthorized_permission_observed',
        )

        bad_manifest_perm = make_valid_manifest()
        bad_manifest_perm['limits']['allowed_permissions'].append('release_sign')
        bad_manifest_perm['manifest_sha256'] = QRL.canonical_manifest_digest(bad_manifest_perm)
        bad_m_entry = QRL.run_lane(
            bad_manifest_perm,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver(),
            require_live=False,
        )
        self.assertEqual(bad_m_entry['status'], QRL.STATUS_FAIL)
        self.assertEqual(bad_m_entry['checks'][0]['reason_code'], 'forbidden_permission_in_manifest')

        prod_keys = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'signing_keys_present': True}),
            require_live=False,
        )
        self.assertEqual(prod_keys['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in prod_keys['checks']}['host_and_platform_eligibility']['reason_code'],
            'forbidden_prod_assets_on_test_host',
        )

    def test_timeout_resume_reconciliation_and_manifest_drift(self):
        manifest = make_valid_manifest()
        with tempfile.TemporaryDirectory(prefix='af-ga25-resume-') as tmp:
            state_path = Path(tmp) / 'clean.state.json'

            # 1. Ambiguous timeout -> BLOCKED and recorded in resume journal.
            d_timeout = QRL.FixtureMockDriver({'workflow_timeout': True})
            e1 = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_timeout,
                require_live=False,
                resume_state_path=state_path,
            )
            self.assertEqual(e1['status'], QRL.STATUS_BLOCKED)
            self.assertTrue(state_path.is_file())

            # 2. Retry WITHOUT explicit reconciliation -> stays BLOCKED without re-running paid workflow.
            d_retry = QRL.FixtureMockDriver()
            e2 = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_retry,
                require_live=False,
                resume_state_path=state_path,
                reconciled_timeout=False,
            )
            self.assertEqual(e2['status'], QRL.STATUS_BLOCKED)
            self.assertEqual(e2['checks'][0]['reason_code'], 'ambiguous_timeout_requires_receipt_reconciliation')
            self.assertEqual(d_retry.calls, [])

            # 3. Retry WITH explicit reconciliation -> completes PASS and saves completed receipt.
            d_ok = QRL.FixtureMockDriver()
            e3 = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_ok,
                require_live=False,
                resume_state_path=state_path,
                reconciled_timeout=True,
            )
            self.assertEqual(e3['status'], QRL.STATUS_PASS)

            # 4. Duplicate event after PASS -> returns original receipt with zero driver calls.
            d_dup = QRL.FixtureMockDriver()
            e4 = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_dup,
                require_live=False,
                resume_state_path=state_path,
            )
            self.assertEqual(e4['status'], QRL.STATUS_PASS)
            self.assertTrue(e4.get('reused_from_resume_state'))
            self.assertEqual(d_dup.calls, [])

            # 5. Different manifest on same resume state -> FAIL closed (resume_manifest_drift).
            newer = make_valid_manifest(version='0.16.2')
            e5 = QRL.run_lane(
                newer,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=QRL.FixtureMockDriver(),
                require_live=False,
                resume_state_path=state_path,
            )
            self.assertEqual(e5['status'], QRL.STATUS_FAIL)
            self.assertEqual(e5['checks'][0]['reason_code'], 'resume_manifest_drift')

    def test_cli_subprocess_fixture_live_refusal_and_local_blocked(self):
        manifest = make_valid_manifest()
        with tempfile.TemporaryDirectory(prefix='af-ga25-cli-') as tmp:
            root = Path(tmp)
            manifest_path = root / 'manifest.json'
            manifest_path.write_text(json.dumps(manifest, indent=2) + '\n', encoding='utf-8')
            out_json = root / 'scorecard.json'
            out_md = root / 'summary.md'

            # 1. --validate-manifest-only passes.
            v_proc = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'both',
                    '--os-arch', 'x86_64-unknown-linux-musl',
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--validate-manifest-only',
                ],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(v_proc.returncode, 0, v_proc.stderr)
            self.assertTrue(json.loads(v_proc.stdout)['valid'])

            # 2. Fixture driver WITH --allow-fixture-only passes both lanes (exit 0).
            p_pass = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'both',
                    '--os-arch', 'x86_64-unknown-linux-musl',
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'fixture',
                    '--allow-fixture-only',
                    '--output-json', str(out_json),
                    '--output-md', str(out_md),
                ],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_pass.returncode, 0, p_pass.stderr)
            card = json.loads(out_json.read_text(encoding='utf-8'))
            self.assertEqual(card['overall_status'], QRL.STATUS_PASS)
            self.assertEqual(card['summary']['total_entries'], 2)
            self.assertFalse(card['release_qualifying'])
            self.assertTrue(out_md.is_file())
            self.assertEqual(QRL.find_redaction_leaks(out_md.read_text(encoding='utf-8')), [])

            # 3. Fixture driver WITHOUT --allow-fixture-only MUST FAIL (exit 1).
            p_fail = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'clean_install',
                    '--os-arch', 'x86_64-unknown-linux-musl',
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'fixture',
                ],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_fail.returncode, 1)
            fail_card = json.loads(p_fail.stdout)
            self.assertEqual(fail_card['overall_status'], QRL.STATUS_FAIL)

            # 4. Local driver in a clean isolated temp env without live assets/grant MUST record BLOCKED (exit 2), NEVER PASS.
            clean_home = root / 'clean-home'
            clean_home.mkdir()
            clean_env = {
                'HOME': str(clean_home),
                'PATH': '/usr/bin:/bin:/usr/sbin:/sbin',
                'XDG_BIN_HOME': str(clean_home / '.local/bin'),
                'XDG_DATA_HOME': str(clean_home / '.local/share'),
                'XDG_CONFIG_HOME': str(clean_home / '.config'),
                'XDG_STATE_HOME': str(clean_home / '.local/state'),
                'XDG_CACHE_HOME': str(clean_home / '.cache'),
            }
            host_arch = (
                QRL.detect_host_target()
                if QRL.detect_host_target() in QRL.SUPPORTED_TARGETS
                else 'x86_64-unknown-linux-musl'
            )
            p_blocked = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'local',
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_blocked.returncode, 2, p_blocked.stdout + p_blocked.stderr)
            blocked_card = json.loads(p_blocked.stdout)
            self.assertEqual(blocked_card['overall_status'], QRL.STATUS_BLOCKED)
            self.assertFalse(blocked_card['release_qualifying'])
            blocked_checks = {c['id']: c for c in blocked_card['entries'][0]['checks']}
            self.assertEqual(blocked_checks['clean_environment_isolation']['status'], QRL.STATUS_PASS)

            # 5. Local driver with leaked credential env var MUST FAIL (exit 1, dirty_starting_environment).
            dirty_env = {**clean_env, 'OPENAI_API_KEY': 'custom_leaked_key_value'}
            p_dirty_env = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'local',
                ],
                env=dirty_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_dirty_env.returncode, 1, p_dirty_env.stdout + p_dirty_env.stderr)
            dirty_env_card = json.loads(p_dirty_env.stdout)
            self.assertEqual(dirty_env_card['overall_status'], QRL.STATUS_FAIL)
            dirty_env_checks = {c['id']: c for c in dirty_env_card['entries'][0]['checks']}
            self.assertEqual(dirty_env_checks['clean_environment_isolation']['status'], QRL.STATUS_FAIL)
            self.assertEqual(dirty_env_checks['clean_environment_isolation']['reason_code'], 'dirty_starting_environment')

            # 6. Local driver with pre-existing ~/.local/bin/af in HOME MUST FAIL (exit 1, dirty_starting_environment).
            (clean_home / '.local/bin').mkdir(parents=True)
            (clean_home / '.local/bin/af').write_text('#!/bin/sh\n', encoding='utf-8')
            p_dirty_home = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(manifest_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'local',
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(p_dirty_home.returncode, 1, p_dirty_home.stdout + p_dirty_home.stderr)
            dirty_home_card = json.loads(p_dirty_home.stdout)
            self.assertEqual(dirty_home_card['overall_status'], QRL.STATUS_FAIL)
            dirty_home_checks = {c['id']: c for c in dirty_home_card['entries'][0]['checks']}
            self.assertEqual(dirty_home_checks['clean_environment_isolation']['reason_code'], 'dirty_starting_environment')

    def test_cross_mode_resume_state_bypass_refused(self):
        """DEFECT-1 regression: cached fixture PASS must never satisfy live, non-fixture, or provisional live runs."""
        signed_manifest = make_valid_manifest(signature_status='signed')
        provisional_manifest = make_valid_manifest(signature_status='provisional')
        host_arch = (
            QRL.detect_host_target()
            if QRL.detect_host_target() in QRL.SUPPORTED_TARGETS
            else 'x86_64-unknown-linux-musl'
        )
        with tempfile.TemporaryDirectory(prefix='af-ga25-crossmode-') as tmp:
            root = Path(tmp)
            signed_path = root / 'signed.json'
            prov_path = root / 'provisional.json'
            signed_path.write_text(json.dumps(signed_manifest, indent=2) + '\n', encoding='utf-8')
            prov_path.write_text(json.dumps(provisional_manifest, indent=2) + '\n', encoding='utf-8')
            resume_signed = root / 'resume-signed'
            resume_prov = root / 'resume-prov'
            clean_home = root / 'clean-home'
            clean_home.mkdir()
            clean_env = {
                'HOME': str(clean_home),
                'PATH': '/usr/bin:/bin:/usr/sbin:/sbin',
                'XDG_BIN_HOME': str(clean_home / '.local/bin'),
                'XDG_DATA_HOME': str(clean_home / '.local/share'),
                'XDG_CONFIG_HOME': str(clean_home / '.config'),
                'XDG_STATE_HOME': str(clean_home / '.local/state'),
                'XDG_CACHE_HOME': str(clean_home / '.cache'),
            }

            # 1. Seed fixture PASS into resume_signed.
            seed = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(signed_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'fixture',
                    '--allow-fixture-only',
                    '--resume-state-dir', str(resume_signed),
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(seed.returncode, 0, seed.stderr)

            # 2. Bypass attempt A: --driver local (require_live=True) against fixture resume dir -> MUST FAIL (exit 1).
            bypass_local = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(signed_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'local',
                    '--resume-state-dir', str(resume_signed),
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(bypass_local.returncode, 1, bypass_local.stdout + bypass_local.stderr)
            card_a = json.loads(bypass_local.stdout)
            self.assertEqual(card_a['overall_status'], QRL.STATUS_FAIL)
            self.assertFalse(card_a['release_qualifying'])
            self.assertEqual(card_a['entries'][0]['checks'][0]['reason_code'], 'resume_mode_mismatch')

            # 3. Bypass attempt B: --driver fixture WITHOUT --allow-fixture-only -> MUST FAIL (silent_mock_fallback_refused).
            bypass_nomock = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(signed_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'fixture',
                    '--resume-state-dir', str(resume_signed),
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(bypass_nomock.returncode, 1, bypass_nomock.stdout + bypass_nomock.stderr)
            card_b = json.loads(bypass_nomock.stdout)
            self.assertEqual(card_b['overall_status'], QRL.STATUS_FAIL)
            by_id_b = {c['id']: c for c in card_b['entries'][0]['checks']}
            self.assertEqual(by_id_b['host_and_platform_eligibility']['reason_code'], 'silent_mock_fallback_refused')

            # 4. Bypass attempt C: fixture PASS on provisional manifest -> --driver local MUST BLOCK (exit 2), NEVER PASS.
            seed_prov = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(prov_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'fixture',
                    '--allow-fixture-only',
                    '--resume-state-dir', str(resume_prov),
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(seed_prov.returncode, 0, seed_prov.stderr)

            bypass_prov = subprocess.run(
                [
                    sys.executable, '-I', '-B', str(SCRIPT_PATH),
                    '--manifest', str(prov_path),
                    '--lane', 'clean_install',
                    '--os-arch', host_arch,
                    '--image-sha256', IMAGE_SHA,
                    '--provider-route', 'codex-personal',
                    '--driver', 'local',
                    '--resume-state-dir', str(resume_prov),
                ],
                env=clean_env,
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(bypass_prov.returncode, 2, bypass_prov.stdout + bypass_prov.stderr)
            card_c = json.loads(bypass_prov.stdout)
            self.assertEqual(card_c['overall_status'], QRL.STATUS_BLOCKED)
            self.assertEqual(card_c['entries'][0]['checks'][0]['reason_code'], 'unsigned_or_provisional_manifest')

    def test_lifecycle_and_rollback_mock_fallback_and_timeout_guards(self):
        """DEFECT-2 regression: used_mock_fallback, timed_out, and observed_permissions on lifecycle/rollback/rerun."""
        manifest = make_valid_manifest()

        # 1. approval_rejection_and_interrupt_resume silent mock fallback under live mode MUST FAIL.
        e_life_mock = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'resume_used_mock_fallback': True}, disguise_as_live=True),
            require_live=True,
        )
        self.assertEqual(e_life_mock['status'], QRL.STATUS_FAIL)
        self.assertFalse(e_life_mock['release_qualifying'])
        self.assertEqual(
            {c['id']: c for c in e_life_mock['checks']}['approval_rejection_and_interrupt_resume']['reason_code'],
            'silent_mock_fallback_refused',
        )

        # 2. rollback_and_prior_work_resume silent mock fallback under live mode MUST FAIL.
        e_rb_mock = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'rollback_used_mock_fallback': True}, disguise_as_live=True),
            require_live=True,
        )
        self.assertEqual(e_rb_mock['status'], QRL.STATUS_FAIL)
        self.assertFalse(e_rb_mock['release_qualifying'])
        self.assertEqual(
            {c['id']: c for c in e_rb_mock['checks']}['rollback_and_prior_work_resume']['reason_code'],
            'silent_mock_fallback_refused',
        )

        # 3. approval_rejection_and_interrupt_resume timeout -> BLOCKED + persisted ambiguous_timeout_check blocks blind replay.
        with tempfile.TemporaryDirectory(prefix='af-ga25-life-to-') as tmp:
            state_clean = Path(tmp) / 'clean-life.state.json'
            e_life_to = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=QRL.FixtureMockDriver({'resume_timed_out': True}),
                require_live=False,
                resume_state_path=state_clean,
            )
            self.assertEqual(e_life_to['status'], QRL.STATUS_BLOCKED)
            self.assertEqual(
                {c['id']: c for c in e_life_to['checks']}['approval_rejection_and_interrupt_resume']['reason_code'],
                'lifecycle_timeout_reconciliation_required',
            )
            saved_clean = json.loads(state_clean.read_text(encoding='utf-8'))
            self.assertEqual(saved_clean['ambiguous_timeout_check'], 'approval_rejection_and_interrupt_resume')

            d_no_rec = QRL.FixtureMockDriver()
            e_life_retry = QRL.run_lane(
                manifest,
                lane=QRL.LANE_CLEAN,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_no_rec,
                require_live=False,
                resume_state_path=state_clean,
                reconciled_timeout=False,
            )
            self.assertEqual(e_life_retry['status'], QRL.STATUS_BLOCKED)
            self.assertEqual(e_life_retry['checks'][0]['reason_code'], 'ambiguous_timeout_requires_receipt_reconciliation')
            self.assertEqual(d_no_rec.calls, [])

            # 4. rollback_and_prior_work_resume timeout -> BLOCKED + persisted ambiguous_timeout_check blocks blind replay.
            state_upg = Path(tmp) / 'upg-rb.state.json'
            e_rb_to = QRL.run_lane(
                manifest,
                lane=QRL.LANE_UPGRADE,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=QRL.FixtureMockDriver({'rollback_timed_out': True}),
                require_live=False,
                resume_state_path=state_upg,
            )
            self.assertEqual(e_rb_to['status'], QRL.STATUS_BLOCKED)
            self.assertEqual(
                {c['id']: c for c in e_rb_to['checks']}['rollback_and_prior_work_resume']['reason_code'],
                'rollback_timeout_reconciliation_required',
            )
            saved_upg = json.loads(state_upg.read_text(encoding='utf-8'))
            self.assertEqual(saved_upg['ambiguous_timeout_check'], 'rollback_and_prior_work_resume')

            d_rb_no_rec = QRL.FixtureMockDriver()
            e_rb_retry = QRL.run_lane(
                manifest,
                lane=QRL.LANE_UPGRADE,
                os_arch='x86_64-unknown-linux-musl',
                image_sha256=IMAGE_SHA,
                provider_route='codex-personal',
                driver=d_rb_no_rec,
                require_live=False,
                resume_state_path=state_upg,
                reconciled_timeout=False,
            )
            self.assertEqual(e_rb_retry['status'], QRL.STATUS_BLOCKED)
            self.assertEqual(e_rb_retry['checks'][0]['reason_code'], 'ambiguous_timeout_requires_receipt_reconciliation')
            self.assertEqual(d_rb_no_rec.calls, [])

        # 5. Unauthorized observed permissions on fresh_shell_edit_and_rerun and fresh_state_run_on_new_version MUST FAIL.
        e_rerun_perm = QRL.run_lane(
            manifest,
            lane=QRL.LANE_CLEAN,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'rerun_observed_permissions': ['github_push']}),
            require_live=False,
        )
        self.assertEqual(e_rerun_perm['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in e_rerun_perm['checks']}['fresh_shell_edit_and_rerun']['reason_code'],
            'unauthorized_permission_observed',
        )

        e_fresh_perm = QRL.run_lane(
            manifest,
            lane=QRL.LANE_UPGRADE,
            os_arch='x86_64-unknown-linux-musl',
            image_sha256=IMAGE_SHA,
            provider_route='codex-personal',
            driver=QRL.FixtureMockDriver({'upgrade_fresh_observed_permissions': ['prod_deploy']}),
            require_live=False,
        )
        self.assertEqual(e_fresh_perm['status'], QRL.STATUS_FAIL)
        self.assertEqual(
            {c['id']: c for c in e_fresh_perm['checks']}['fresh_state_run_on_new_version']['reason_code'],
            'unauthorized_permission_observed',
        )


if __name__ == '__main__':
    unittest.main()
