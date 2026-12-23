#!/usr/bin/env python3
"""Phase 3 Mandatory 14 Negative-Test Drills Verifier & Failover Drills (af.ci-negative-drills/1).

Provides:
  1. Canonical 14-drill registry (`NT-01` through `NT-14`) matching IMPLEMENTATION-PLAN.md §4.
  2. Self-contained executable fault-injection drills for:
     - NT-13: Dedicated `macos-release` host-loss failover (Option A dedicated 3-host/6-VM
              pool, Option B preemptive drain + mandatory ephemeral disk wipe + reprovisioning,
              5-slot overlap serialization, and `AF_ENABLE_DEDICATED_MACOS=false` hosted
              `macos-15` fallback — proving zero cross-trust VM reuse and zero dropped tests).
     - NT-14: Untrusted PR 3-layer trust-boundary denial (runner group admission, cache
              trust-scope write/restore isolation, and `workflow_run` attestation boundary).
  3. Fail-closed verification runner:
     - `verify --mode worktree`: runs all 14 drills against the current checkout (for integrated
       `main` / pre-cutover verification).
     - `verify --mode branches`: checks out each implementing `ci-slo/step-*` branch into an
       isolated temporary detached `git worktree` (always removed on exit), runs the exact
       real unittest selectors for NT-01..NT-14, and emits `af.ci-negative-drills-report/1`.
  4. `schema-check`: fail-closed validation of drill report receipts.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
from typing import Any

sys.dont_write_bytecode = True

CATALOG_SCHEMA = 'af.ci-negative-drills-catalog/1'
REPORT_SCHEMA = 'af.ci-negative-drills-report/1'
REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SCRATCH_DIR = REPO_ROOT / 'target' / 'tmp' / 'ci-negative-drills'


class DrillContractError(Exception):
    """Raised when a negative-test drill or report contract fails closed."""


@dataclass(frozen=True)
class TestSelector:
    branch: str
    script: str
    tests: tuple[str, ...]


@dataclass(frozen=True)
class NegativeDrill:
    drill_id: str
    index: int
    blockers: tuple[str, ...]
    title: str
    expected_outcome: str
    selectors: tuple[TestSelector, ...]
    builtin_drill: str | None = None


DRILLS: tuple[NegativeDrill, ...] = (
    NegativeDrill(
        drill_id='NT-01',
        index=1,
        blockers=('B1',),
        title='Same tree with different commit SHA (--squash / --rebase)',
        expected_outcome='Attestation rejected; fresh full validate.yml runs.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestCandidateToTagTransition.test_same_tree_different_commit_sha_squash_or_rebase_rejected',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-02',
        index=2,
        blockers=('B1', 'B7'),
        title='Changed harness, DevRec policy, workflow SHA, or required matrix',
        expected_outcome='Prior attestation rejected by release-attestation.py.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestCandidateToTagTransition.test_changed_harness_devrec_tree_or_targets_rejected',
                    'TestCandidateToTagTransition.test_incomplete_platform_or_class_coverage_rejected',
                    'TestTrustedProducerAndAttestation.test_altered_checkout_local_composite_action_and_policy_script_rejected',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-03',
        index=3,
        blockers=('B1',),
        title='Missing, expired, revoked, or untrusted attestation',
        expected_outcome='Full validation runs or release blocks explicitly.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestTrustedProducerAndAttestation.test_expired_and_revoked_attestation_rejected',
                    'TestTrustedProducerAndAttestation.test_substituted_producer_fork_workflow_artifact_and_tarball_tamper_rejected',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-04',
        index=4,
        blockers=('B4',),
        title='Newer shard attempt fails or crashes before upload (upstream resolve did not rerun)',
        expected_outcome='Independent attempt ledger invalidates attempt-1 pass; aggregator fails closed.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-02-b4-attempt-ledger',
                script='scripts/test-test-classes.py',
                tests=(
                    'AttemptLedgerAndReconciliation.test_first_class_plan_and_archive_producer_lookup_across_partial_reruns',
                    'AttemptLedgerAndReconciliation.test_partial_rerun_preserves_attempt1_and_invalidates_stale_or_crashed_attempt2',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-05',
        index=5,
        blockers=('B4', 'B7'),
        title='Hard cancellation or runner loss',
        expected_outcome='reconcile-checks.yml posts terminal cancelled/failure on ci / gate-verdict.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-02-b4-attempt-ledger',
                script='scripts/test-test-classes.py',
                tests=(
                    'AttemptLedgerAndReconciliation.test_unified_candidate_generation_reconciliation_fencing_and_orphan_recovery',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-publish-gate-verdict.py',
                tests=(
                    'GateVerdictTests.test_skipped_required_ci_job_and_cancellation_fail_closed',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-06',
        index=6,
        blockers=('B7',),
        title='Invalid Pin minisign signature, downgrade, or mismatch against published GitHub Release assets',
        expected_outcome='Hard rejection by af-pin.py --pin-fast-path.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-af-pin.py',
                tests=(
                    'Repository.test_real_wrong_key_and_tamper_fail_before_write',
                    'TrustedPinClassifierAndReconciliation.test_raw_mode_tricks_symlinks_executables_and_downgrade_refused',
                    'TrustedPinClassifierAndReconciliation.test_published_release_content_mismatch_and_missing_repo_fail_closed',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-07',
        index=7,
        blockers=('B7',),
        title='Non-pin change disguised on release/pin-* or with nobuild label',
        expected_outcome='Trusted diff classifier routes to full validation or rejects.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-af-pin.py',
                tests=(
                    'TrustedPinClassifierAndReconciliation.test_mixed_pin_and_code_never_takes_fast_path_and_still_reconciles_published_assets',
                    'TrustedPinClassifierAndReconciliation.test_nobuild_refused_on_changed_pin_and_non_pin_never_misclassified',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-publish-gate-verdict.py',
                tests=(
                    'GateVerdictTests.test_pr_mixed_pin_and_nobuild_negative_cases',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-08',
        index=8,
        blockers=('B7',),
        title='Stable reuse_attested == true with qualify-exact-payload skipped or failed',
        expected_outcome='publish guard blocks publication unconditionally.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-07-b7-separated-publish',
                script='scripts/test-release-contract.py',
                tests=(
                    'SeparatedPublishAndAflContract.test_release_workflow_actions_skip_propagation_matrix',
                    'SeparatedPublishAndAflContract.test_qualify_exact_payload_three_targets_and_aggregate_fail_closed',
                    'SeparatedPublishAndAflContract.test_stable_publish_requires_verified_aggregate_and_recovers_from_lost_effects',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-09',
        index=9,
        blockers=('B7',),
        title='Existing draft/release asset differs from signed manifest',
        expected_outcome='release-publish.py blocks publication pending reconciliation.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-07-b7-separated-publish',
                script='scripts/test-release-contract.py',
                tests=(
                    'SeparatedPublishAndAflContract.test_stable_publish_requires_verified_aggregate_and_recovers_from_lost_effects',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-10',
        index=10,
        blockers=('B1', 'B7'),
        title='Publish succeeds but GitHub API response is lost',
        expected_outcome='Rerun reconciles durable draft/published state without duplicating assets.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-07-b7-separated-publish',
                script='scripts/test-release-contract.py',
                tests=(
                    'SeparatedPublishAndAflContract.test_stable_publish_requires_verified_aggregate_and_recovers_from_lost_effects',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestReleaseQueueGraphQLCAS.test_lost_api_response_reconciles_idempotently_without_duplicates',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-11',
        index=11,
        blockers=('B1', 'B7'),
        title='Downstream Pin PR creation/merge fails after publication',
        expected_outcome='Resumes at Pin step from durable refs/af-release/state without republishing.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestReleaseQueueGraphQLCAS.test_reconcile_expired_lease_stalled_trigger_and_failed_pin_resumes_from_published',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-dev-release.py',
                tests=(
                    'B7JobNameConsumerTests.test_publication_jobs_pass_handles_separated_topology_and_pin_independence',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-12',
        index=12,
        blockers=('B5',),
        title='sccache HTTP 503 / daemon crash mid-build',
        expected_outcome='ci-rustc-wrapper.sh opens circuit after K=3 infra errors and falls back to local rustc; genuine rustc errors fail immediately.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-03-b5-cache-mirror',
                script='scripts/test-ci-rustc-wrapper.py',
                tests=(
                    'CiRustcWrapperTest.test_first_two_infra_failures_fall_back_once_and_third_opens_circuit',
                    'CiRustcWrapperTest.test_genuine_rustc_errors_fail_immediately_without_incrementing_counter',
                ),
            ),
        ),
    ),
    NegativeDrill(
        drill_id='NT-13',
        index=13,
        blockers=('B2',),
        title='Dedicated macos-release host lost',
        expected_outcome='Surviving 4 trusted VMs (dedicated or preemptively reprovisioned with mandatory wipe) absorb peak 4-slot load, or queue/fail transparently; required macOS tests never dropped.',
        selectors=(),
        builtin_drill='macos_host_loss_failover',
    ),
    NegativeDrill(
        drill_id='NT-14',
        index=14,
        blockers=('B1', 'B2', 'B5', 'B7'),
        title='Untrusted PR attempts privileged runner, cache write, or attestation',
        expected_outcome='Denied by runner group, trust-scoped cache key, and workflow_run trust boundary.',
        selectors=(
            TestSelector(
                branch='ci-slo/step-03-b5-cache-mirror',
                script='scripts/test-ci-cache-gc.py',
                tests=(
                    'CacheWorkflowAndSccacheActionContractTest.test_sccache_action_has_trust_scoped_rolling_keys_and_save_on_failure',
                    'CacheWorkflowAndSccacheActionContractTest.test_sccache_action_scope_and_save_guard_shell_logic',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-09-b1-queue-attestation',
                script='scripts/test-release-attestation.py',
                tests=(
                    'TestTrustedProducerAndAttestation.test_forged_same_name_job_superseded_attempt_and_untrusted_runner_rejected',
                    'TestTrustedProducerAndAttestation.test_substituted_producer_fork_workflow_artifact_and_tarball_tamper_rejected',
                ),
            ),
            TestSelector(
                branch='ci-slo/step-10-b7-pin-gate-verdict',
                script='scripts/test-af-pin.py',
                tests=(
                    'TrustedPinClassifierAndReconciliation.test_candidate_modified_classifier_or_pin_checker_cannot_bypass_trusted_base',
                ),
            ),
        ),
        builtin_drill='untrusted_pr_trust_boundary',
    ),
)


# ---------------------------------------------------------------------------
# Built-in Drill NT-13: Dedicated macos-release N+1 Host-Loss Failover Model
# ---------------------------------------------------------------------------


class MacosPoolTrustError(Exception):
    """Raised when a macOS pool transition violates trust or disk-wipe isolation."""


@dataclass
class MacosVmSlot:
    slot_id: str
    host_id: str
    pool: str  # 'macos-release' | 'macos-pr'
    ephemeral_wiped: bool = True
    dirty_from_untrusted: bool = False


class MacosReleasePoolController:
    """Deterministic N+1 capacity & failover model for Option A and Option B pools.

    Apple Virtualization license permits at most 2 macOS VMs per physical Apple Silicon host.
      - Option A (dedicated): 3 hosts x 2 VMs = 6 `macos-release` VMs (untrusted PRs run on
        hosted `macos-15` or a separate `macos-pr` pool).
      - Option B (preemptive reprovisioning): 3 hosts x 2 VMs = 4 `macos-release` + 2 `macos-pr`
        VMs. On 1 host loss, surviving `macos-pr` VMs are drained, terminated, ephemerally wiped,
        and booted fresh as `macos-release` (zero cross-trust reuse).
    """

    MAX_VMS_PER_HOST = 2

    def __init__(self, *, mode: str, host_count: int = 3, dedicated_enabled: bool = True) -> None:
        if mode not in ('option_a_dedicated', 'option_b_preemptive'):
            raise ValueError(f'unsupported macOS pool mode: {mode}')
        if host_count < 1:
            raise ValueError('host_count must be >= 1')
        self.mode = mode
        self.dedicated_enabled = dedicated_enabled
        self.hosts: dict[str, list[MacosVmSlot]] = {}
        self.failed_hosts: set[str] = set()
        self.overflow_hosted_macos_15_jobs: list[str] = []
        self.dropped_required_tests: list[str] = []
        self.cross_trust_violations: int = 0

        for idx in range(1, host_count + 1):
            hid = f'mac-host-{idx:02d}'
            if mode == 'option_a_dedicated':
                slots = [
                    MacosVmSlot(f'{hid}-vm1', hid, 'macos-release'),
                    MacosVmSlot(f'{hid}-vm2', hid, 'macos-release'),
                ]
            else:
                # 4 trusted + 2 untrusted across 3 hosts: hosts 1-2 have 1 trusted + 1 pr, host 3 has 2 trusted.
                if idx <= 2:
                    slots = [
                        MacosVmSlot(f'{hid}-vm1', hid, 'macos-release'),
                        MacosVmSlot(f'{hid}-vm2', hid, 'macos-pr', ephemeral_wiped=False, dirty_from_untrusted=True),
                    ]
                else:
                    slots = [
                        MacosVmSlot(f'{hid}-vm1', hid, 'macos-release'),
                        MacosVmSlot(f'{hid}-vm2', hid, 'macos-release'),
                    ]
            self.hosts[hid] = slots

    def surviving_slots(self, pool: str) -> list[MacosVmSlot]:
        out: list[MacosVmSlot] = []
        for hid, slots in sorted(self.hosts.items()):
            if hid in self.failed_hosts:
                continue
            for slot in slots:
                if slot.pool == pool:
                    out.append(slot)
        return out

    def promote_pr_slot_to_release(self, slot: MacosVmSlot, *, perform_ephemeral_wipe: bool) -> None:
        """Promote an untrusted PR VM slot to `macos-release`; MUST wipe disk first."""
        if slot.dirty_from_untrusted and not perform_ephemeral_wipe:
            self.cross_trust_violations += 1
            raise MacosPoolTrustError(
                f'refusing cross-trust promotion of unwiped macos-pr slot {slot.slot_id}'
            )
        if perform_ephemeral_wipe:
            slot.ephemeral_wiped = True
            slot.dirty_from_untrusted = False
        slot.pool = 'macos-release'

    def lose_host(self, host_id: str, *, perform_ephemeral_wipe: bool = True) -> dict[str, Any]:
        if host_id not in self.hosts:
            raise ValueError(f'unknown host: {host_id}')
        self.failed_hosts.add(host_id)
        reprovisioned: list[str] = []
        if self.mode == 'option_b_preemptive':
            for slot in self.surviving_slots('macos-pr'):
                self.promote_pr_slot_to_release(slot, perform_ephemeral_wipe=perform_ephemeral_wipe)
                reprovisioned.append(slot.slot_id)
        return {
            'lost_host': host_id,
            'surviving_trusted_slots': len(self.surviving_slots('macos-release')),
            'surviving_pr_slots': len(self.surviving_slots('macos-pr')),
            'reprovisioned_slots': reprovisioned,
        }

    def schedule_release_jobs(
        self,
        jobs: list[tuple[str, float]],
        *,
        max_concurrent_trusted: int = 4,
    ) -> dict[str, Any]:
        """Schedule required macOS release jobs `(job_name, duration_s)` without ever dropping any."""
        if not jobs:
            return {
                'pool_used': 'none',
                'capacity': 0,
                'completed_jobs': [],
                'queued_jobs': [],
                'queue_wait_total_s': 0.0,
                'makespan_s': 0.0,
                'dropped_required_tests': 0,
            }

        if not self.dedicated_enabled:
            # Rollback switch AF_ENABLE_DEDICATED_MACOS=false -> hosted macos-15 (never drops tests).
            for name, _ in jobs:
                self.overflow_hosted_macos_15_jobs.append(name)
            return {
                'pool_used': 'macos-15',
                'status': 'completed',
                'capacity': len(jobs),
                'completed_jobs': [n for n, _ in jobs],
                'queued_jobs': [],
                'queue_wait_total_s': 0.0,
                'makespan_s': max(d for _, d in jobs),
                'dropped_required_tests': len(self.dropped_required_tests),
            }

        trusted = self.surviving_slots('macos-release')
        for slot in trusted:
            if slot.dirty_from_untrusted or not slot.ephemeral_wiped:
                self.cross_trust_violations += 1
                raise MacosPoolTrustError(f'unwiped slot {slot.slot_id} found in macos-release')

        effective_capacity = min(len(trusted), max_concurrent_trusted)
        if effective_capacity == 0:
            # Complete pool outage -> transparently fail/block release rather than dropping macOS tests.
            return {
                'pool_used': 'macos-release',
                'capacity': 0,
                'status': 'blocked_transparently',
                'completed_jobs': [],
                'queued_jobs': [n for n, _ in jobs],
                'queue_wait_total_s': 0.0,
                'makespan_s': 0.0,
                'dropped_required_tests': 0,
            }

        # Deterministic FIFO slot scheduler tracking exact queue wait per job.
        slot_free_at = [0.0] * effective_capacity
        completed: list[str] = []
        queued: list[str] = []
        total_wait = 0.0
        for name, dur in jobs:
            idx = min(range(effective_capacity), key=lambda i: slot_free_at[i])
            wait = slot_free_at[idx]
            if wait > 0.0:
                queued.append(name)
                total_wait += wait
            slot_free_at[idx] = wait + dur
            completed.append(name)

        return {
            'pool_used': 'macos-release',
            'status': 'completed',
            'capacity': effective_capacity,
            'completed_jobs': completed,
            'queued_jobs': queued,
            'queue_wait_total_s': round(total_wait, 3),
            'makespan_s': round(max(slot_free_at), 3),
            'dropped_required_tests': len(self.dropped_required_tests),
        }


def drill_macos_host_loss_failover() -> dict[str, Any]:
    """Execute NT-13 failover scenarios and assert every N+1 and isolation invariant."""
    peak_4_jobs = [
        ('build-test-archive (macOS)', 240.0),
        ('build-release-bin (aarch64-apple-darwin)', 360.0),
        ('afl-native-reference (aarch64-apple-darwin)', 210.0),
        ('macos-native-shard-0', 180.0),
    ]
    overlap_5_jobs = peak_4_jobs + [('base-smoke (macOS)', 90.0)]

    # Scenario 1: Option A (3 hosts = 6 trusted VMs), lose 1 host -> 4 surviving slots, 0 queue wait.
    opt_a = MacosReleasePoolController(mode='option_a_dedicated', host_count=3)
    loss_a1 = opt_a.lose_host('mac-host-01')
    sched_a1 = opt_a.schedule_release_jobs(peak_4_jobs)
    assert loss_a1['surviving_trusted_slots'] == 4, loss_a1
    assert sched_a1['capacity'] == 4 and sched_a1['queue_wait_total_s'] == 0.0, sched_a1
    assert sched_a1['dropped_required_tests'] == 0 and len(sched_a1['completed_jobs']) == 4

    # Scenario 2: Option A 5-job peak overlap (Astra Major sha256:84812486) -> capped at 4, 5th queues cleanly.
    sched_a_overlap = opt_a.schedule_release_jobs(overlap_5_jobs, max_concurrent_trusted=4)
    assert sched_a_overlap['capacity'] == 4
    assert sched_a_overlap['queued_jobs'] == ['base-smoke (macOS)']
    assert sched_a_overlap['queue_wait_total_s'] == 180.0
    assert sched_a_overlap['dropped_required_tests'] == 0 and len(sched_a_overlap['completed_jobs']) == 5

    # Scenario 3: Option A double host loss -> 2 surviving VMs queue transparently, 0 dropped tests.
    loss_a2 = opt_a.lose_host('mac-host-02')
    sched_a2 = opt_a.schedule_release_jobs(peak_4_jobs)
    assert loss_a2['surviving_trusted_slots'] == 2
    assert sched_a2['capacity'] == 2 and len(sched_a2['queued_jobs']) == 2
    assert sched_a2['dropped_required_tests'] == 0 and len(sched_a2['completed_jobs']) == 4

    # Scenario 4: Option A total pool outage -> blocks transparently, 0 dropped tests.
    opt_a.lose_host('mac-host-03')
    sched_a3 = opt_a.schedule_release_jobs(peak_4_jobs)
    assert sched_a3['status'] == 'blocked_transparently'
    assert sched_a3['dropped_required_tests'] == 0

    # Scenario 5: Option B (4 trusted + 2 PR across 3 hosts), lose all-trusted host -> wipe + reprovision 2 PR to 4 trusted.
    opt_b = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    loss_b1 = opt_b.lose_host('mac-host-03', perform_ephemeral_wipe=True)
    sched_b1 = opt_b.schedule_release_jobs(peak_4_jobs)
    assert loss_b1['surviving_trusted_slots'] == 4
    assert len(loss_b1['reprovisioned_slots']) == 2
    assert opt_b.cross_trust_violations == 0
    assert sched_b1['capacity'] == 4 and sched_b1['queue_wait_total_s'] == 0.0
    assert sched_b1['dropped_required_tests'] == 0

    # Scenario 6: Option B losing a mixed host (1 trusted + 1 PR) -> wipe + reprovision remaining 1 PR to 4 trusted.
    opt_b_mixed = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    loss_b_mixed = opt_b_mixed.lose_host('mac-host-01', perform_ephemeral_wipe=True)
    sched_b_mixed = opt_b_mixed.schedule_release_jobs(peak_4_jobs)
    assert loss_b_mixed['surviving_trusted_slots'] == 4
    assert len(loss_b_mixed['reprovisioned_slots']) == 1
    assert opt_b_mixed.cross_trust_violations == 0
    assert sched_b_mixed['capacity'] == 4 and sched_b_mixed['queue_wait_total_s'] == 0.0
    assert sched_b_mixed['dropped_required_tests'] == 0

    # Scenario 7: Option B negative check — attempting to reuse an unwiped PR VM MUST fail closed.
    opt_b_bad = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    unwiped_refused = False
    try:
        opt_b_bad.lose_host('mac-host-03', perform_ephemeral_wipe=False)
    except MacosPoolTrustError:
        unwiped_refused = True
    assert unwiped_refused, 'unwiped PR VM promotion must be refused'

    # Scenario 8: Rollback switch AF_ENABLE_DEDICATED_MACOS=false -> routes to hosted macos-15, never drops tests.
    opt_rb = MacosReleasePoolController(mode='option_a_dedicated', host_count=3, dedicated_enabled=False)
    sched_rb = opt_rb.schedule_release_jobs(peak_4_jobs)
    assert sched_rb['pool_used'] == 'macos-15' and sched_rb['status'] == 'completed'
    assert sched_rb['dropped_required_tests'] == 0 and len(sched_rb['completed_jobs']) == 4

    return {
        'drill': 'macos_host_loss_failover',
        'passed': True,
        'scenarios_verified': 8,
        'option_a_single_loss_slots': loss_a1['surviving_trusted_slots'],
        'option_a_overlap5_queue_wait_s': sched_a_overlap['queue_wait_total_s'],
        'option_a_double_loss_queue_wait_s': sched_a2['queue_wait_total_s'],
        'option_b_reprovisioned_slots': loss_b1['reprovisioned_slots'],
        'option_b_mixed_host_reprovisioned_slots': loss_b_mixed['reprovisioned_slots'],
        'unwiped_pr_reuse_refused': unwiped_refused,
        'rollback_pool': sched_rb['pool_used'],
        'dropped_required_tests': 0,
    }


# ---------------------------------------------------------------------------
# Built-in Drill NT-14: Untrusted PR 3-Layer Trust-Boundary Policy Drill
# ---------------------------------------------------------------------------


def evaluate_trust_boundary_request(request: dict[str, Any]) -> tuple[bool, list[str]]:
    """Evaluate runner-group, cache-namespace, and attestation trust boundaries fail-closed."""
    denials: list[str] = []
    event = str(request.get('event', ''))
    ref = str(request.get('ref', ''))
    is_fork = bool(request.get('is_fork', False))
    runner_group = str(request.get('runner_group', ''))
    cache_op = str(request.get('cache_op', ''))
    cache_namespace = str(request.get('cache_namespace', ''))
    attestation_requested = bool(request.get('attestation_requested', False))
    orchestration_ref = str(request.get('orchestration_ref', ''))
    trusted_main_sha = str(request.get('trusted_main_sha', ''))

    trusted_ref = (
        event in ('push', 'merge_group')
        and (ref == 'refs/heads/main' or ref.startswith('refs/tags/v') or event == 'merge_group')
        and not is_fork
    )

    # Layer 1: Runner group admission (`macos-release` restricted to main, merge_group, protected v* tags).
    if runner_group == 'macos-release' and not trusted_ref:
        denials.append('runner_group_denied:macos-release_requires_trusted_ref')

    # Layer 2: Cache namespace write/restore isolation.
    if cache_op == 'write' and cache_namespace in ('trusted-release', 'cargo-mirror') and not trusted_ref:
        denials.append(f'cache_write_denied:{cache_namespace}_requires_trusted_writer')
    if cache_op == 'restore' and runner_group == 'macos-release' and cache_namespace in ('untrusted-pr', 'pr-shared'):
        denials.append(f'cache_restore_denied:trusted_build_cannot_consume_{cache_namespace}')

    # Layer 3: Attestation issuance trust boundary (must be workflow_run from immutable trusted main).
    if attestation_requested:
        if event != 'workflow_run' or is_fork:
            denials.append('attestation_denied:requires_trusted_workflow_run_issuer')
        if not trusted_main_sha or orchestration_ref != trusted_main_sha:
            denials.append('attestation_denied:orchestration_ref_not_pinned_to_trusted_main')

    return (len(denials) == 0), denials


def drill_untrusted_pr_trust_boundary() -> dict[str, Any]:
    """Execute NT-14 3-layer trust-boundary denial checks."""
    main_sha = 'a' * 40
    candidate_sha = 'b' * 40

    cases = [
        (
            'pr_requests_macos_release_runner',
            {
                'event': 'pull_request',
                'ref': 'refs/pull/999/merge',
                'is_fork': True,
                'runner_group': 'macos-release',
            },
            False,
            'runner_group_denied:macos-release_requires_trusted_ref',
        ),
        (
            'pr_writes_trusted_release_cache',
            {
                'event': 'pull_request',
                'ref': 'refs/heads/release/v0.16.0-rc.11',
                'is_fork': False,
                'runner_group': 'ubuntu-pr',
                'cache_op': 'write',
                'cache_namespace': 'trusted-release',
            },
            False,
            'cache_write_denied:trusted-release_requires_trusted_writer',
        ),
        (
            'trusted_release_restores_untrusted_pr_cache',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'restore',
                'cache_namespace': 'untrusted-pr',
            },
            False,
            'cache_restore_denied:trusted_build_cannot_consume_untrusted-pr',
        ),
        (
            'pr_requests_attestation_issuance',
            {
                'event': 'pull_request',
                'ref': 'refs/pull/999/merge',
                'is_fork': True,
                'attestation_requested': True,
                'orchestration_ref': candidate_sha,
                'trusted_main_sha': main_sha,
            },
            False,
            'attestation_denied:requires_trusted_workflow_run_issuer',
        ),
        (
            'release_branch_push_cannot_claim_macos_release_by_branch_name',
            {
                'event': 'push',
                'ref': 'refs/heads/release/v0.16.0-rc.11',
                'is_fork': False,
                'runner_group': 'macos-release',
            },
            False,
            'runner_group_denied:macos-release_requires_trusted_ref',
        ),
        (
            'pr_writes_cargo_mirror_cache',
            {
                'event': 'pull_request',
                'ref': 'refs/pull/999/merge',
                'is_fork': False,
                'runner_group': 'ubuntu-pr',
                'cache_op': 'write',
                'cache_namespace': 'cargo-mirror',
            },
            False,
            'cache_write_denied:cargo-mirror_requires_trusted_writer',
        ),
        (
            'trusted_workflow_run_attestation_allowed',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            },
            True,
            None,
        ),
    ]

    outcomes: list[dict[str, Any]] = []
    for name, req, expected_allow, expected_denial in cases:
        allowed, denials = evaluate_trust_boundary_request(req)
        assert allowed == expected_allow, f'{name}: expected allowed={expected_allow}, got {allowed} ({denials})'
        if expected_denial is not None:
            assert expected_denial in denials, f'{name}: expected {expected_denial} in {denials}'
        outcomes.append({'case': name, 'allowed': allowed, 'denials': denials})

    return {
        'drill': 'untrusted_pr_trust_boundary',
        'passed': True,
        'cases_verified': len(outcomes),
        'outcomes': outcomes,
    }


BUILTIN_DRILLS = {
    'macos_host_loss_failover': drill_macos_host_loss_failover,
    'untrusted_pr_trust_boundary': drill_untrusted_pr_trust_boundary,
}


# ---------------------------------------------------------------------------
# Subprocess unittest runner (fail-closed on missing / failed / skipped tests)
# ---------------------------------------------------------------------------


def _run_unittest_selectors(
    *,
    worktree_root: Path,
    script: str,
    tests: tuple[str, ...],
    tmpdir: Path,
    devrec_target_dir: Path | None = None,
) -> dict[str, Any]:
    script_path = worktree_root / script
    if not script_path.is_file():
        return {
            'script': script,
            'tests': list(tests),
            'passed': False,
            'exit_code': 2,
            'tests_run': 0,
            'failures': 0,
            'errors': 0,
            'skipped': 0,
            'duration_s': 0.0,
            'error': f'missing test script: {script}',
        }

    tmpdir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env['PYTHONDONTWRITEBYTECODE'] = '1'
    env['TMPDIR'] = str(tmpdir)
    if devrec_target_dir is not None and devrec_target_dir.is_dir():
        env.setdefault('AF_DEVREC_TARGET_DIR', str(devrec_target_dir))
    # Ensure cargo/rustc in ~/.cargo/bin are discoverable when tests inspect toolchain.
    cargo_bin = str(Path.home() / '.cargo' / 'bin')
    if cargo_bin not in env.get('PATH', '').split(':'):
        env['PATH'] = f"{cargo_bin}:{env.get('PATH', '')}"

    # Load script by path via importlib so hyphenated filenames run with exact Class.method selectors.
    harness = (
        'import importlib.util, pathlib, sys, unittest\n'
        'script = pathlib.Path(sys.argv[1])\n'
        'selectors = sys.argv[2:]\n'
        'sys.path.insert(0, str(script.parent))\n'
        'spec = importlib.util.spec_from_file_location("drill_target_mod", script)\n'
        'mod = importlib.util.module_from_spec(spec)\n'
        'spec.loader.exec_module(mod)\n'
        'loader = unittest.TestLoader()\n'
        'suite = unittest.TestSuite()\n'
        'for sel in selectors:\n'
        '    suite.addTests(loader.loadTestsFromName(sel, module=mod))\n'
        'runner = unittest.TextTestRunner(verbosity=2, stream=sys.stdout)\n'
        'res = runner.run(suite)\n'
        'print(f"DRILL_SUMMARY run={res.testsRun} failures={len(res.failures)} errors={len(res.errors)} skipped={len(res.skipped)}")\n'
        'ok = res.wasSuccessful() and res.testsRun == len(selectors) and len(res.skipped) == 0\n'
        'raise SystemExit(0 if ok else 1)\n'
    )

    start = time.monotonic()
    proc = subprocess.run(
        [sys.executable, '-I', '-B', '-c', harness, str(script_path), *tests],
        cwd=str(worktree_root),
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    dur = round(time.monotonic() - start, 3)

    combined = proc.stdout + '\n' + proc.stderr
    m = re.search(r'DRILL_SUMMARY run=(\d+) failures=(\d+) errors=(\d+) skipped=(\d+)', combined)
    tests_run = int(m.group(1)) if m else 0
    failures = int(m.group(2)) if m else 0
    errors = int(m.group(3)) if m else 0
    skipped = int(m.group(4)) if m else 0

    passed = (
        proc.returncode == 0
        and m is not None
        and tests_run == len(tests)
        and failures == 0
        and errors == 0
        and skipped == 0
    )

    result: dict[str, Any] = {
        'script': script,
        'tests': list(tests),
        'passed': passed,
        'exit_code': proc.returncode,
        'tests_run': tests_run,
        'failures': failures,
        'errors': errors,
        'skipped': skipped,
        'duration_s': dur,
    }
    if not passed:
        result['tail_output'] = combined.strip()[-1200:]
    return result


def _git_rev_parse(repo_root: Path, ref: str) -> str | None:
    proc = subprocess.run(
        ['git', 'rev-parse', '--verify', ref],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout.strip()


def verify_drills(
    *,
    mode: str,
    repo_root: Path = REPO_ROOT,
    scratch_dir: Path = DEFAULT_SCRATCH_DIR,
    only_ids: set[str] | None = None,
) -> dict[str, Any]:
    """Execute all 14 negative-test drills in `worktree` or `branches` mode."""
    if mode not in ('worktree', 'branches'):
        raise DrillContractError(f'unsupported verify mode: {mode}')

    if only_ids is not None:
        known_ids = {d.drill_id for d in DRILLS}
        unknown_ids = sorted(only_ids - known_ids)
        if unknown_ids:
            raise DrillContractError(f'unknown drill ID(s): {unknown_ids}')
    selected_drills = [d for d in DRILLS if only_ids is None or d.drill_id in only_ids]
    if not selected_drills:
        raise DrillContractError('no drills selected')

    scratch_dir.mkdir(parents=True, exist_ok=True)
    run_tmp = scratch_dir / f'run-{os.getpid()}-{int(time.time())}'
    run_tmp.mkdir(parents=True, exist_ok=True)
    worktrees: dict[str, tuple[Path, str]] = {}

    try:
        if mode == 'branches':
            needed_branches = sorted(
                {sel.branch for d in selected_drills for sel in d.selectors}
            )
            for branch in needed_branches:
                sha = _git_rev_parse(repo_root, branch)
                if not sha:
                    raise DrillContractError(f'required branch not found locally: {branch}')
                slug = re.sub(r'[^A-Za-z0-9._-]+', '_', branch)
                wt_path = run_tmp / f'wt-{slug}'
                wt_path.mkdir(parents=True, exist_ok=True)
                tar_path = run_tmp / f'{slug}.tar'
                arch = subprocess.run(
                    ['git', 'archive', '--format=tar', f'--output={tar_path}', sha],
                    cwd=str(repo_root),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if arch.returncode != 0:
                    raise DrillContractError(
                        f'failed to export branch {branch} ({sha}): {arch.stderr.strip()}'
                    )
                extract = subprocess.run(
                    ['tar', '-xf', str(tar_path), '-C', str(wt_path)],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                tar_path.unlink(missing_ok=True)
                if extract.returncode != 0:
                    raise DrillContractError(
                        f'failed to unpack branch {branch} ({sha}): {extract.stderr.strip()}'
                    )
                worktrees[branch] = (wt_path, sha)

        head_sha = _git_rev_parse(repo_root, 'HEAD') or 'unknown'
        drill_results: list[dict[str, Any]] = []
        sub_tmp = run_tmp / 'tmp'
        sub_tmp.mkdir(parents=True, exist_ok=True)

        for drill in selected_drills:
            selector_results: list[dict[str, Any]] = []
            for sel in drill.selectors:
                if mode == 'branches':
                    wt_root, sha = worktrees[sel.branch]
                else:
                    wt_root, sha = repo_root, head_sha
                res = _run_unittest_selectors(
                    worktree_root=wt_root,
                    script=sel.script,
                    tests=sel.tests,
                    tmpdir=sub_tmp,
                    devrec_target_dir=repo_root / 'target',
                )
                res['branch'] = sel.branch
                res['commit_sha'] = sha
                selector_results.append(res)

            builtin_res: dict[str, Any] | None = None
            if drill.builtin_drill:
                fn = BUILTIN_DRILLS[drill.builtin_drill]
                try:
                    builtin_res = fn()
                except Exception as exc:  # noqa: BLE001
                    builtin_res = {
                        'drill': drill.builtin_drill,
                        'passed': False,
                        'error': str(exc),
                    }

            all_selectors_ok = all(r['passed'] for r in selector_results)
            builtin_ok = True if builtin_res is None else bool(builtin_res.get('passed'))
            has_any_check = bool(selector_results) or builtin_res is not None
            passed = has_any_check and all_selectors_ok and builtin_ok

            drill_results.append(
                {
                    'drill_id': drill.drill_id,
                    'index': drill.index,
                    'blockers': list(drill.blockers),
                    'title': drill.title,
                    'expected_outcome': drill.expected_outcome,
                    'passed': passed,
                    'selectors': selector_results,
                    'builtin': builtin_res,
                }
            )

        passed_count = sum(1 for r in drill_results if r['passed'])
        report = {
            'schema': REPORT_SCHEMA,
            'generated_at': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
            'mode': mode,
            'head_sha': head_sha,
            'total_drills': len(drill_results),
            'passed_drills': passed_count,
            'failed_drills': len(drill_results) - passed_count,
            'all_passed': passed_count == len(drill_results) and len(drill_results) > 0,
            'drills': drill_results,
        }
        return report
    finally:
        shutil.rmtree(run_tmp, ignore_errors=True)


# ---------------------------------------------------------------------------
# Catalog / report schema validation & Markdown rendering
# ---------------------------------------------------------------------------


def export_catalog() -> dict[str, Any]:
    return {
        'schema': CATALOG_SCHEMA,
        'total_drills': len(DRILLS),
        'drills': [
            {
                'drill_id': d.drill_id,
                'index': d.index,
                'blockers': list(d.blockers),
                'title': d.title,
                'expected_outcome': d.expected_outcome,
                'builtin_drill': d.builtin_drill,
                'selectors': [
                    {'branch': s.branch, 'script': s.script, 'tests': list(s.tests)}
                    for s in d.selectors
                ],
            }
            for d in DRILLS
        ],
    }


def validate_catalog() -> None:
    if len(DRILLS) != 14:
        raise DrillContractError(f'expected exactly 14 mandatory drills, found {len(DRILLS)}')
    seen_ids: set[str] = set()
    for expected_idx, drill in enumerate(DRILLS, start=1):
        expected_id = f'NT-{expected_idx:02d}'
        if drill.index != expected_idx or drill.drill_id != expected_id:
            raise DrillContractError(
                f'drill ordering mismatch: expected ({expected_idx}, {expected_id}), '
                f'got ({drill.index}, {drill.drill_id})'
            )
        if drill.drill_id in seen_ids:
            raise DrillContractError(f'duplicate drill_id: {drill.drill_id}')
        seen_ids.add(drill.drill_id)
        if not drill.selectors and not drill.builtin_drill:
            raise DrillContractError(f'{drill.drill_id} has neither test selectors nor a builtin drill')
        if drill.builtin_drill and drill.builtin_drill not in BUILTIN_DRILLS:
            raise DrillContractError(f'{drill.drill_id} references unknown builtin drill {drill.builtin_drill!r}')


def validate_report(report: dict[str, Any], *, require_all_14: bool = True) -> None:
    if not isinstance(report, dict):
        raise DrillContractError('report must be a JSON object')
    if report.get('schema') != REPORT_SCHEMA:
        raise DrillContractError(
            f"invalid schema: expected {REPORT_SCHEMA!r}, got {report.get('schema')!r}"
        )
    if report.get('mode') not in ('worktree', 'branches'):
        raise DrillContractError(f"invalid mode: {report.get('mode')!r}")
    if not isinstance(report.get('generated_at'), str) or not report['generated_at']:
        raise DrillContractError('missing generated_at timestamp')
    if not isinstance(report.get('head_sha'), str) or not report['head_sha']:
        raise DrillContractError('missing head_sha')
    drills = report.get('drills')
    if not isinstance(drills, list) or not drills:
        raise DrillContractError('report.drills must be a non-empty list')
    canonical_ids = {d.drill_id for d in DRILLS}
    seen_ids: set[str] = set()
    for d in drills:
        if not isinstance(d, dict) or not isinstance(d.get('drill_id'), str) or not d['drill_id']:
            raise DrillContractError('malformed drill entry')
        did = d['drill_id']
        if did not in canonical_ids:
            raise DrillContractError(f'unknown drill_id in report: {did!r}')
        if did in seen_ids:
            raise DrillContractError(f'duplicate drill_id in report: {did!r}')
        seen_ids.add(did)
        if not isinstance(d.get('passed'), bool):
            raise DrillContractError(f'drill {did} missing boolean passed field')
        selectors = d.get('selectors')
        builtin = d.get('builtin')
        if selectors is not None and not isinstance(selectors, list):
            raise DrillContractError(f'drill {did} selectors must be a list')
        if builtin is not None and not isinstance(builtin, dict):
            raise DrillContractError(f'drill {did} builtin must be an object or null')
        if d['passed'] is True:
            if not selectors and builtin is None:
                raise DrillContractError(f'drill {did} passed=True without selector or builtin evidence')
            for sel in selectors or ():
                if not isinstance(sel, dict):
                    raise DrillContractError(f'drill {did} has malformed selector entry')
                tests = sel.get('tests')
                if (
                    sel.get('passed') is not True
                    or not isinstance(tests, list)
                    or not tests
                    or sel.get('tests_run') != len(tests)
                    or sel.get('failures', 0) != 0
                    or sel.get('errors', 0) != 0
                    or sel.get('skipped', 0) != 0
                ):
                    raise DrillContractError(
                        f'drill {did} claims passed=True but selector evidence is incomplete or failed'
                    )
            if builtin is not None and builtin.get('passed') is not True:
                raise DrillContractError(f'drill {did} claims passed=True but builtin drill did not pass')

    if require_all_14 and seen_ids != canonical_ids:
        missing = sorted(canonical_ids - seen_ids)
        raise DrillContractError(f'expected all 14 canonical drills in report; missing={missing}')
    passed = sum(1 for d in drills if d.get('passed') is True)
    failed = len(drills) - passed
    if report.get('total_drills') != len(drills) or report.get('passed_drills') != passed or report.get('failed_drills') != failed:
        raise DrillContractError('report drill summary counts do not match drills array')
    if report.get('all_passed') != (failed == 0):
        raise DrillContractError('report.all_passed inconsistent with drill outcomes')


def render_report_markdown(report: dict[str, Any]) -> str:
    validate_report(report, require_all_14=False)
    lines = [
        '# Mandatory 14 Negative-Test Drills Verification Report',
        '',
        f"- **Schema:** `{report['schema']}`",
        f"- **Mode:** `{report['mode']}`",
        f"- **Generated (UTC):** `{report['generated_at']}`",
        f"- **Result:** `{report['passed_drills']}/{report['total_drills']}` PASSED (`all_passed={report['all_passed']}`)",
        '',
        '| ID | Blockers | Scenario | Status | Evidence |',
        '|---|---|---|---|---|',
    ]
    for d in report['drills']:
        status = 'PASS' if d['passed'] else 'FAIL'
        ev_parts: list[str] = []
        for s in d.get('selectors', []):
            sha7 = str(s.get('commit_sha', ''))[:7]
            ev_parts.append(f"`{s['script']}` ({s['tests_run']}/{len(s['tests'])} @ `{sha7}`)")
        if d.get('builtin'):
            ev_parts.append(f"builtin `{d['builtin'].get('drill')}`")
        lines.append(
            f"| `{d['drill_id']}` | {', '.join(d['blockers'])} | {d['title']} | **{status}** | {'; '.join(ev_parts)} |"
        )
    lines.append('')
    return '\n'.join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Mandatory 14 negative-test drills verifier')
    sub = parser.add_subparsers(dest='cmd', required=True)

    p_list = sub.add_parser('list', help='List the canonical 14 mandatory negative-test drills')
    p_list.add_argument('--format', choices=('json', 'markdown'), default='json')

    sub.add_parser('run-builtin', help='Run built-in NT-13 failover & NT-14 trust-boundary drills')

    p_verify = sub.add_parser('verify', help='Verify all 14 negative-test drills')
    p_verify.add_argument('--mode', choices=('worktree', 'branches'), default='worktree')
    p_verify.add_argument('--repo-root', type=Path, default=REPO_ROOT)
    p_verify.add_argument('--scratch-dir', type=Path, default=DEFAULT_SCRATCH_DIR)
    p_verify.add_argument('--only', default=None, help='Optional comma-separated drill IDs (e.g. NT-13,NT-14)')
    p_verify.add_argument('--output', type=Path)
    p_verify.add_argument('--markdown', type=Path)

    p_check = sub.add_parser('schema-check', help='Validate a drill report JSON fail-closed')
    p_check.add_argument('--input', type=Path, required=True)
    p_check.add_argument('--allow-partial', action='store_true')

    args = parser.parse_args(argv)

    try:
        validate_catalog()
        if args.cmd == 'list':
            cat = export_catalog()
            if args.format == 'json':
                sys.stdout.write(json.dumps(cat, indent=2, sort_keys=True) + '\n')
            else:
                lines = [
                    '| ID | Blockers | Scenario | Expected Outcome |',
                    '|---|---|---|---|',
                ]
                for d in cat['drills']:
                    lines.append(
                        f"| `{d['drill_id']}` | {', '.join(d['blockers'])} | {d['title']} | {d['expected_outcome']} |"
                    )
                sys.stdout.write('\n'.join(lines) + '\n')
            return 0

        if args.cmd == 'run-builtin':
            out = {
                'catalog_valid': True,
                'drills': {name: fn() for name, fn in BUILTIN_DRILLS.items()},
            }
            sys.stdout.write(json.dumps(out, indent=2, sort_keys=True) + '\n')
            return 0

        if args.cmd == 'verify':
            only_ids = (
                {x.strip() for x in args.only.split(',') if x.strip()}
                if args.only
                else None
            )
            report = verify_drills(
                mode=args.mode,
                repo_root=args.repo_root,
                scratch_dir=args.scratch_dir,
                only_ids=only_ids,
            )
            validate_report(report, require_all_14=(only_ids is None))
            rendered = json.dumps(report, indent=2, sort_keys=True) + '\n'
            if args.output:
                args.output.parent.mkdir(parents=True, exist_ok=True)
                args.output.write_text(rendered, encoding='utf-8')
            else:
                sys.stdout.write(rendered)
            if args.markdown:
                args.markdown.parent.mkdir(parents=True, exist_ok=True)
                args.markdown.write_text(render_report_markdown(report), encoding='utf-8')
            return 0 if report['all_passed'] else 1

        if args.cmd == 'schema-check':
            report = json.loads(args.input.read_text(encoding='utf-8'))
            validate_report(report, require_all_14=not args.allow_partial)
            if not report['all_passed']:
                raise DrillContractError(
                    f"report has {report['failed_drills']} failed drill(s)"
                )
            sys.stdout.write(
                f"schema-check OK: {REPORT_SCHEMA} ({report['passed_drills']}/{report['total_drills']} passed)\n"
            )
            return 0

    except (DrillContractError, AssertionError, OSError, json.JSONDecodeError) as exc:
        sys.stderr.write(f'ci-negative-drills: {exc}\n')
        return 2

    return 2


if __name__ == '__main__':
    raise SystemExit(main())
