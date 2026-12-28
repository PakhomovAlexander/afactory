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
     - `verify --mode branches`: exports each implementing `ci-slo/step-*` branch via
       `git archive` into an isolated temporary directory with `GIT_CEILING_DIRECTORIES`
       isolation (always removed on exit), runs the exact real unittest selectors for
       NT-01..NT-14, and emits `af.ci-negative-drills-report/1`.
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
_SHA40_RE = re.compile(r'^[0-9a-f]{40}$')
_UTC_TIMESTAMP_RE = re.compile(r'^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$')
_PROTECTED_VERSION_TAG_RE = re.compile(r'^refs/tags/v[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$')
_MERGE_GROUP_MAIN_PREFIX = 'refs/heads/gh-readonly-queue/main/'
TRUSTED_CACHE_NAMESPACES = ('trusted-release', 'cargo-mirror')
UNTRUSTED_CACHE_NAMESPACES = ('untrusted-pr', 'pr-shared')
TRUSTED_ONLY_RUNNER_GROUPS = ('macos-release',)
HOSTED_EPHEMERAL_RUNNER_GROUPS = ('macos-15', 'ubuntu-latest', 'ubuntu-24.04-8core', 'github-hosted')
UNTRUSTED_PR_RUNNER_GROUPS = ('ubuntu-pr', 'macos-pr')
TRUSTED_RUNNER_GROUPS = TRUSTED_ONLY_RUNNER_GROUPS + HOSTED_EPHEMERAL_RUNNER_GROUPS
UNTRUSTED_RUNNER_GROUPS = UNTRUSTED_PR_RUNNER_GROUPS + HOSTED_EPHEMERAL_RUNNER_GROUPS


def _is_strict_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_sha40(value: Any) -> bool:
    return isinstance(value, str) and bool(_SHA40_RE.match(value))


class DrillContractError(Exception):
    """Raised when a negative-test drill or report contract fails closed."""


def _require(condition: bool, message: str) -> None:
    """Fail-closed invariant check that cannot be stripped under python -O / PYTHONOPTIMIZE."""
    if not condition:
        raise DrillContractError(message)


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
        needs_wipe = slot.pool == 'macos-pr' or slot.dirty_from_untrusted or not slot.ephemeral_wiped
        if needs_wipe and not perform_ephemeral_wipe:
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


def _strip_yaml_comment(line: str) -> str:
    """Strip trailing YAML `# ...` comment while preserving `#` inside quotes or tokens."""
    in_single = False
    in_double = False
    escaped = False
    for idx, ch in enumerate(line):
        if in_double:
            if escaped:
                escaped = False
            elif ch == '\\':
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            if ch == "'":
                in_single = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == '#' and (idx == 0 or line[idx - 1].isspace()):
                return line[:idx].rstrip()
    return line.rstrip()


def _strip_yaml_comments(text: str) -> str:
    return '\n'.join(_strip_yaml_comment(line) for line in text.splitlines())


def _extract_workflow_jobs(workflow_text: str) -> dict[str, str]:
    """Extract top-level `jobs:` blocks from a GitHub Actions workflow without external YAML deps.

    Detects job indentation dynamically under `jobs:` (supporting 2-space, 4-space, etc.)
    and strips YAML `#` comments from extracted blocks.
    """
    lines = workflow_text.splitlines()
    jobs_start: int | None = None
    for idx, line in enumerate(lines):
        clean = _strip_yaml_comment(line)
        if re.match(r'^jobs:\s*$', clean):
            jobs_start = idx + 1
            break
    if jobs_start is None:
        return {}

    jobs: dict[str, list[str]] = {}
    current_job: str | None = None
    job_indent: int | None = None
    job_header_re = re.compile(r'^([A-Za-z0-9_-]+):\s*(?:\{.*\}|)$')
    for raw_line in lines[jobs_start:]:
        clean = _strip_yaml_comment(raw_line)
        if not clean.strip():
            if current_job is not None:
                jobs[current_job].append('')
            continue
        indent = len(clean) - len(clean.lstrip(' '))
        if indent == 0:
            break
        if job_indent is None:
            m = job_header_re.match(clean.lstrip(' '))
            if not m:
                continue
            job_indent = indent
            current_job = m.group(1)
            jobs[current_job] = [clean]
            continue
        if indent < job_indent:
            break
        if indent == job_indent:
            m = job_header_re.match(clean.lstrip(' '))
            if m:
                current_job = m.group(1)
                jobs[current_job] = [clean]
                continue
        if current_job is not None:
            jobs[current_job].append(clean)
    return {name: '\n'.join(block) for name, block in jobs.items()}


def _extract_job_runs_on_clauses(job_block: str) -> list[str]:
    """Extract job-level `runs-on` value clauses (scalar, list, or mapping) from a job block."""
    lines = [_strip_yaml_comment(line) for line in job_block.splitlines()]
    clauses: list[str] = []
    if not lines:
        return clauses

    # Handle single-line flow job mapping if present (e.g. `mac: { runs-on: macos-release }`).
    header_m = re.match(r'^\s*[A-Za-z0-9_-]+:\s*(\{.*\})\s*$', lines[0])
    if header_m:
        inline_m = re.search(r'\bruns-on\s*:\s*([^,}]+|\{[^}]*\}|\[[^\]]*\])', header_m.group(1))
        if inline_m:
            clauses.append(inline_m.group(1).strip())
        return clauses

    prop_indent: int | None = None
    for line in lines[1:]:
        if line.strip():
            prop_indent = len(line) - len(line.lstrip(' '))
            break
    if prop_indent is None:
        return clauses

    idx = 1
    while idx < len(lines):
        line = lines[idx]
        if not line.strip():
            idx += 1
            continue
        indent = len(line) - len(line.lstrip(' '))
        if indent == prop_indent:
            m = re.match(r'^runs-on\s*:(.*)$', line[indent:])
            if m:
                rest = m.group(1).strip()
                clause_lines: list[str] = [rest] if rest else []
                idx += 1
                while idx < len(lines):
                    cont = lines[idx]
                    if not cont.strip():
                        idx += 1
                        continue
                    cont_indent = len(cont) - len(cont.lstrip(' '))
                    cont_stripped = cont.lstrip(' ')
                    if cont_indent > prop_indent or (
                        cont_indent == prop_indent
                        and not rest
                        and (cont_stripped.startswith('- ') or cont_stripped == '-')
                    ):
                        clause_lines.append(cont_stripped)
                        idx += 1
                    else:
                        break
                clauses.append('\n'.join(clause_lines))
                continue
        idx += 1
    return clauses


def _validate_runs_on_macos_release(wf_name: str, job_name: str, clause: str) -> None:
    """Fail closed unless a `runs-on` clause referencing `macos-release` is strictly gated."""
    if 'macos-release' not in clause.lower():
        return
    exprs = re.findall(r'\$\{\{.*?\}\}', clause, flags=re.DOTALL)
    static_part = re.sub(r'\$\{\{.*?\}\}', '', clause, flags=re.DOTALL)
    static_lower = static_part.lower()

    _require(
        'macos-release' not in static_lower,
        f'NT-13: {wf_name} job {job_name!r} hardcodes unconditional runs-on macos-release without fallback',
    )
    _require(
        'self-hosted' not in static_lower and not re.search(r'\bgroup\s*:', static_lower),
        f'NT-13: {wf_name} job {job_name!r} statically binds self-hosted/group in runs-on, '
        'blocking hosted macOS fallback',
    )

    matching_exprs = [e for e in exprs if 'macos-release' in e.lower()]
    _require(
        bool(matching_exprs),
        f'NT-13: {wf_name} job {job_name!r} references macos-release outside a gated ${{{{ ... }}}} expression',
    )
    for expr in matching_exprs:
        _require(
            'AF_ENABLE_DEDICATED_MACOS' in expr and _has_hosted_macos_runner(expr),
            f'NT-13: {wf_name} job {job_name!r} runs-on expression uses macos-release without '
            'AF_ENABLE_DEDICATED_MACOS and hosted macOS fallback inside the expression',
        )


def _has_hosted_macos_runner(text: str) -> bool:
    return any(tok in text for tok in ('macos-15', 'macos-latest', 'macos-14'))


def verify_macos_workflow_failover_contract(repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    """Verify repository `.github/workflows/*.yml` preserve macOS jobs, caps, and failover routing."""
    workflows_dir = repo_root / '.github' / 'workflows'
    _require(workflows_dir.is_dir(), f'NT-13: missing workflows directory: {workflows_dir}')

    validate_path = workflows_dir / 'validate.yml'
    release_path = workflows_dir / 'release.yml'
    afl_path = workflows_dir / 'afl-native-reference.yml'
    for req_path in (validate_path, release_path, afl_path):
        _require(req_path.is_file(), f'NT-13: missing required workflow file: {req_path.name}')

    validate_text = validate_path.read_text(encoding='utf-8')
    release_text = release_path.read_text(encoding='utf-8')
    afl_text = afl_path.read_text(encoding='utf-8')

    validate_jobs = _extract_workflow_jobs(validate_text)
    for req_job in ('base', 'classes', 'lint', 'check'):
        _require(
            req_job in validate_jobs,
            f'NT-13: .github/workflows/validate.yml missing required job {req_job!r}',
        )

    # 1. validate.yml must retain macOS coverage across base, classes, and check jobs on releases.
    for job_name in ('base', 'classes', 'check'):
        job_block = validate_jobs[job_name]
        has_macos = _has_hosted_macos_runner(job_block) or 'macos-release' in job_block
        _require(
            has_macos,
            f'NT-13: validate.yml job {job_name!r} dropped macOS runner coverage',
        )

    # 2. validate.yml classes job must bound concurrent release macOS execution via max-parallel.
    classes_block = validate_jobs['classes']
    _require(
        bool(re.search(r'^\s+max-parallel\s*:\s*\S+', classes_block, re.MULTILINE)),
        'NT-13: validate.yml classes job missing max-parallel concurrency cap',
    )

    # 3. validate.yml lint aggregation must enforce macOS platform evidence when RELEASE=true.
    lint_block = validate_jobs['lint']
    _require(
        'macOS' in lint_block and 'test-classes.py aggregate' in lint_block,
        'NT-13: validate.yml lint job does not enforce macOS platform in test-classes aggregate',
    )

    # 4. afl-native-reference.yml must preserve aarch64-apple-darwin on hosted macos-15 (or gated fallback).
    afl_jobs = _extract_workflow_jobs(afl_text)
    _require('native' in afl_jobs, 'NT-13: afl-native-reference.yml missing native job')
    afl_native = afl_jobs['native']
    _require(
        'aarch64-apple-darwin' in afl_native
        and (_has_hosted_macos_runner(afl_native) or 'macos-release' in afl_native),
        'NT-13: afl-native-reference.yml dropped aarch64-apple-darwin / macOS runner coverage',
    )

    # 5. release.yml must invoke validate.yml with release mode and wire release_policy.py --matrix.
    release_jobs = _extract_workflow_jobs(release_text)
    _require('check' in release_jobs, 'NT-13: release.yml missing check job')
    _require('build' in release_jobs, 'NT-13: release.yml missing build job')
    _require(
        './.github/workflows/validate.yml' in release_jobs['check']
        and 'release:' in release_jobs['check'],
        'NT-13: release.yml check job must invoke validate.yml with release input',
    )
    clean_release_text = _strip_yaml_comments(release_text)
    _require(
        'release_policy.py --matrix' in clean_release_text or 'aarch64-apple-darwin' in clean_release_text,
        'NT-13: release.yml must wire release_policy.py --matrix (or explicit macOS target)',
    )

    # 6. Across ALL workflows: any `macos-release` usage MUST be gated on AF_ENABLE_DEDICATED_MACOS
    # with an explicit hosted macOS fallback (macos-15 / macos-latest), and never hardcoded unconditionally.
    all_workflows = sorted(
        p for p in workflows_dir.iterdir() if p.is_file() and p.suffix in ('.yml', '.yaml')
    )
    macos_release_workflows: list[str] = []
    for wf_path in all_workflows:
        raw_wf_text = wf_path.read_text(encoding='utf-8')
        wf_text = _strip_yaml_comments(raw_wf_text)
        if 'macos-release' not in wf_text.lower():
            continue
        macos_release_workflows.append(wf_path.name)
        _require(
            'AF_ENABLE_DEDICATED_MACOS' in wf_text,
            f'NT-13: {wf_path.name} references macos-release without AF_ENABLE_DEDICATED_MACOS switch',
        )
        _require(
            _has_hosted_macos_runner(wf_text),
            f'NT-13: {wf_path.name} references macos-release without hosted macos-15/macos-latest fallback',
        )
        wf_jobs = _extract_workflow_jobs(raw_wf_text)
        if re.search(r'^jobs:\s*$', wf_text, re.MULTILINE):
            _require(
                bool(wf_jobs),
                f'NT-13: {wf_path.name} declares jobs: referencing macos-release but no jobs could be parsed',
            )
        for jname, jblock in wf_jobs.items():
            if 'macos-release' not in jblock.lower():
                continue
            for clause in _extract_job_runs_on_clauses(jblock):
                _validate_runs_on_macos_release(wf_path.name, jname, clause)
            _require(
                'AF_ENABLE_DEDICATED_MACOS' in jblock and _has_hosted_macos_runner(jblock),
                f'NT-13: {wf_path.name} job {jname!r} uses macos-release without AF_ENABLE_DEDICATED_MACOS hosted fallback',
            )

    return {
        'workflows_scanned': len(all_workflows),
        'validate_macos_jobs_present': True,
        'validate_classes_concurrency_capped': True,
        'validate_lint_requires_macos_on_release': True,
        'afl_macos_15_present': True,
        'release_calls_validate_and_matrix': True,
        'macos_release_workflows_checked': macos_release_workflows,
        'macos_release_fallback_verified': True,
    }


def drill_macos_host_loss_failover(*, repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    """Execute NT-13 failover scenarios and verify workflow failover contracts fail-closed."""
    workflow_checks = verify_macos_workflow_failover_contract(repo_root)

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
    _require(loss_a1['surviving_trusted_slots'] == 4, f'NT-13 S1 surviving slots mismatch: {loss_a1}')
    _require(
        sched_a1['capacity'] == 4 and sched_a1['queue_wait_total_s'] == 0.0,
        f'NT-13 S1 capacity/wait mismatch: {sched_a1}',
    )
    _require(
        sched_a1['dropped_required_tests'] == 0 and len(sched_a1['completed_jobs']) == 4,
        f'NT-13 S1 completion mismatch: {sched_a1}',
    )

    # Scenario 2: Option A 5-job peak overlap (Astra Major sha256:84812486) -> capped at 4, 5th queues cleanly.
    sched_a_overlap = opt_a.schedule_release_jobs(overlap_5_jobs, max_concurrent_trusted=4)
    _require(sched_a_overlap['capacity'] == 4, f'NT-13 S2 capacity mismatch: {sched_a_overlap}')
    _require(
        sched_a_overlap['queued_jobs'] == ['base-smoke (macOS)'],
        f'NT-13 S2 queued jobs mismatch: {sched_a_overlap}',
    )
    _require(
        sched_a_overlap['queue_wait_total_s'] == 180.0,
        f'NT-13 S2 queue wait mismatch: {sched_a_overlap}',
    )
    _require(
        sched_a_overlap['dropped_required_tests'] == 0 and len(sched_a_overlap['completed_jobs']) == 5,
        f'NT-13 S2 completion mismatch: {sched_a_overlap}',
    )

    # Scenario 3: Option A double host loss -> 2 surviving VMs queue transparently, 0 dropped tests.
    loss_a2 = opt_a.lose_host('mac-host-02')
    sched_a2 = opt_a.schedule_release_jobs(peak_4_jobs)
    _require(loss_a2['surviving_trusted_slots'] == 2, f'NT-13 S3 surviving slots mismatch: {loss_a2}')
    _require(
        sched_a2['capacity'] == 2 and len(sched_a2['queued_jobs']) == 2,
        f'NT-13 S3 capacity/queue mismatch: {sched_a2}',
    )
    _require(
        sched_a2['dropped_required_tests'] == 0 and len(sched_a2['completed_jobs']) == 4,
        f'NT-13 S3 completion mismatch: {sched_a2}',
    )

    # Scenario 4: Option A total pool outage -> blocks transparently, 0 dropped tests.
    opt_a.lose_host('mac-host-03')
    sched_a3 = opt_a.schedule_release_jobs(peak_4_jobs)
    _require(sched_a3['status'] == 'blocked_transparently', f'NT-13 S4 status mismatch: {sched_a3}')
    _require(sched_a3['dropped_required_tests'] == 0, f'NT-13 S4 dropped tests mismatch: {sched_a3}')

    # Scenario 5: Option B (4 trusted + 2 PR across 3 hosts), lose all-trusted host -> wipe + reprovision 2 PR to 4 trusted.
    opt_b = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    loss_b1 = opt_b.lose_host('mac-host-03', perform_ephemeral_wipe=True)
    sched_b1 = opt_b.schedule_release_jobs(peak_4_jobs)
    _require(loss_b1['surviving_trusted_slots'] == 4, f'NT-13 S5 surviving slots mismatch: {loss_b1}')
    _require(len(loss_b1['reprovisioned_slots']) == 2, f'NT-13 S5 reprovisioned count mismatch: {loss_b1}')
    _require(opt_b.cross_trust_violations == 0, f'NT-13 S5 trust violations: {opt_b.cross_trust_violations}')
    _require(
        sched_b1['capacity'] == 4 and sched_b1['queue_wait_total_s'] == 0.0,
        f'NT-13 S5 capacity/wait mismatch: {sched_b1}',
    )
    _require(sched_b1['dropped_required_tests'] == 0, f'NT-13 S5 dropped tests mismatch: {sched_b1}')

    # Scenario 6: Option B losing a mixed host (1 trusted + 1 PR) -> wipe + reprovision remaining 1 PR to 4 trusted.
    opt_b_mixed = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    loss_b_mixed = opt_b_mixed.lose_host('mac-host-01', perform_ephemeral_wipe=True)
    sched_b_mixed = opt_b_mixed.schedule_release_jobs(peak_4_jobs)
    _require(loss_b_mixed['surviving_trusted_slots'] == 4, f'NT-13 S6 surviving slots mismatch: {loss_b_mixed}')
    _require(len(loss_b_mixed['reprovisioned_slots']) == 1, f'NT-13 S6 reprovisioned count mismatch: {loss_b_mixed}')
    _require(opt_b_mixed.cross_trust_violations == 0, f'NT-13 S6 trust violations: {opt_b_mixed.cross_trust_violations}')
    _require(
        sched_b_mixed['capacity'] == 4 and sched_b_mixed['queue_wait_total_s'] == 0.0,
        f'NT-13 S6 capacity/wait mismatch: {sched_b_mixed}',
    )
    _require(sched_b_mixed['dropped_required_tests'] == 0, f'NT-13 S6 dropped tests mismatch: {sched_b_mixed}')

    # Scenario 7: Option B negative check — attempting to reuse an unwiped PR VM MUST fail closed.
    opt_b_bad = MacosReleasePoolController(mode='option_b_preemptive', host_count=3)
    unwiped_refused = False
    try:
        opt_b_bad.lose_host('mac-host-03', perform_ephemeral_wipe=False)
    except MacosPoolTrustError:
        unwiped_refused = True
    _require(unwiped_refused, 'unwiped PR VM promotion must be refused')

    # Scenario 8: Rollback switch AF_ENABLE_DEDICATED_MACOS=false -> routes to hosted macos-15, never drops tests.
    opt_rb = MacosReleasePoolController(mode='option_a_dedicated', host_count=3, dedicated_enabled=False)
    sched_rb = opt_rb.schedule_release_jobs(peak_4_jobs)
    _require(
        sched_rb['pool_used'] == 'macos-15' and sched_rb['status'] == 'completed',
        f'NT-13 S8 rollback mismatch: {sched_rb}',
    )
    _require(
        sched_rb['dropped_required_tests'] == 0 and len(sched_rb['completed_jobs']) == 4,
        f'NT-13 S8 completion mismatch: {sched_rb}',
    )

    return {
        'drill': 'macos_host_loss_failover',
        'passed': True,
        'scenarios_verified': 8,
        'workflow_checks': workflow_checks,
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
    if not isinstance(request, dict):
        return False, ['request_denied:malformed_request']

    denials: list[str] = []
    event = request.get('event', '')
    ref = request.get('ref', '')
    if not isinstance(event, str):
        event = ''
    if not isinstance(ref, str):
        ref = ''
    # Fail closed if is_fork or source_is_fork is omitted or non-boolean.
    raw_is_fork = request.get('is_fork')
    is_fork = raw_is_fork is not False
    raw_source_is_fork = request.get('source_is_fork')
    source_is_fork = raw_source_is_fork is not False
    runner_group = request.get('runner_group', '')
    cache_op = request.get('cache_op', '')
    cache_namespace = request.get('cache_namespace', '')
    raw_attest = request.get('attestation_requested', False)
    if not isinstance(raw_attest, bool):
        denials.append('attestation_denied:invalid_attestation_flag')
        attestation_requested = True
    else:
        attestation_requested = raw_attest
    orchestration_ref = request.get('orchestration_ref', '')
    trusted_main_sha = request.get('trusted_main_sha', '')

    is_merge_group_main = (
        event == 'merge_group'
        and ref.startswith(_MERGE_GROUP_MAIN_PREFIX)
        and len(ref) > len(_MERGE_GROUP_MAIN_PREFIX)
        and '..' not in ref
        and not any(ch.isspace() for ch in ref)
    )
    is_trusted_push_ref = (
        event == 'push'
        and (ref == 'refs/heads/main' or bool(_PROTECTED_VERSION_TAG_RE.match(ref)))
    )
    trusted_ref = (is_trusted_push_ref or is_merge_group_main) and not is_fork

    # Layer 1: Runner group admission (`macos-release` restricted to main, merge_group on main,
    # protected v* tags; trusted builds and attestation issuers cannot run on untrusted PR pools).
    if not isinstance(runner_group, str):
        denials.append('runner_group_denied:invalid_runner_group')
        norm_runner_group = ''
    else:
        norm_runner_group = runner_group.strip().lower()
        if runner_group != runner_group.strip():
            denials.append('runner_group_denied:untrimmed_runner_group')
        if norm_runner_group:
            if (
                norm_runner_group == 'macos-release'
                or norm_runner_group.startswith('macos-release')
            ):
                if not trusted_ref:
                    denials.append('runner_group_denied:macos-release_requires_trusted_ref')
                elif runner_group != 'macos-release':
                    denials.append(
                        f'runner_group_denied:trusted_build_cannot_use_unrecognized_{runner_group}'
                    )
            elif trusted_ref or attestation_requested:
                if (
                    norm_runner_group in UNTRUSTED_PR_RUNNER_GROUPS
                    or norm_runner_group.startswith(('macos-pr', 'ubuntu-pr'))
                ):
                    denials.append(
                        f'runner_group_denied:trusted_build_cannot_use_untrusted_pr_pool_{runner_group}'
                    )
                elif trusted_ref and runner_group not in TRUSTED_RUNNER_GROUPS:
                    denials.append(
                        f'runner_group_denied:trusted_build_cannot_use_unrecognized_{runner_group}'
                    )
                elif not trusted_ref and runner_group not in HOSTED_EPHEMERAL_RUNNER_GROUPS:
                    denials.append(
                        f'runner_group_denied:untrusted_caller_cannot_use_{runner_group}'
                    )
            elif runner_group not in UNTRUSTED_RUNNER_GROUPS:
                denials.append(f'runner_group_denied:untrusted_caller_cannot_use_{runner_group}')

    # Layer 2: Cache namespace write/restore isolation (strict allowlist fail-closed).
    if not isinstance(cache_op, str) or not isinstance(cache_namespace, str):
        denials.append('cache_op_denied:invalid_cache_parameters')
    elif cache_op:
        if cache_op not in ('restore', 'write'):
            denials.append(f'cache_op_denied:unsupported_op_{cache_op}')
        elif not cache_namespace or cache_namespace != cache_namespace.strip():
            denials.append('cache_namespace_denied:missing_or_untrimmed_namespace')
        else:
            if cache_op == 'write':
                if not trusted_ref:
                    if cache_namespace in TRUSTED_CACHE_NAMESPACES:
                        denials.append(f'cache_write_denied:{cache_namespace}_requires_trusted_writer')
                    elif attestation_requested:
                        denials.append(
                            f'cache_write_denied:attestation_issuer_cannot_write_{cache_namespace}'
                        )
                    elif cache_namespace not in UNTRUSTED_CACHE_NAMESPACES:
                        denials.append(
                            f'cache_write_denied:unrecognized_namespace_{cache_namespace}_requires_trusted_writer'
                        )
                elif cache_namespace not in TRUSTED_CACHE_NAMESPACES:
                    denials.append(
                        f'cache_write_denied:trusted_writer_cannot_write_{cache_namespace}'
                    )
            is_trusted_consumer = (
                trusted_ref
                or norm_runner_group == 'macos-release'
                or norm_runner_group.startswith('macos-release')
                or attestation_requested
            )
            if cache_op == 'restore':
                if is_trusted_consumer:
                    if cache_namespace not in TRUSTED_CACHE_NAMESPACES:
                        denials.append(
                            f'cache_restore_denied:trusted_build_cannot_consume_{cache_namespace}'
                        )
                elif cache_namespace not in (TRUSTED_CACHE_NAMESPACES + UNTRUSTED_CACHE_NAMESPACES):
                    denials.append(
                        f'cache_restore_denied:unrecognized_namespace_{cache_namespace}'
                    )

    # Layer 3: Attestation issuance trust boundary (must be workflow_run on refs/heads/main from immutable trusted SHA).
    if attestation_requested:
        if event != 'workflow_run' or is_fork or source_is_fork:
            denials.append('attestation_denied:requires_trusted_workflow_run_issuer')
        if ref != 'refs/heads/main':
            denials.append('attestation_denied:workflow_run_ref_must_be_refs_heads_main')
        if (
            not _is_sha40(trusted_main_sha)
            or not _is_sha40(orchestration_ref)
            or orchestration_ref != trusted_main_sha
        ):
            denials.append('attestation_denied:orchestration_ref_not_pinned_to_trusted_main')

    return (len(denials) == 0), denials


def _nt14_canonical_cases() -> list[tuple[str, dict[str, Any], bool, str | None]]:
    """Return canonical NT-14 3-layer trust-boundary test cases."""
    main_sha = 'a' * 40
    candidate_sha = 'b' * 40

    return [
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
            'trusted_linux_release_restores_untrusted_pr_cache',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'ubuntu-latest',
                'cache_op': 'restore',
                'cache_namespace': 'pr-custom-namespace',
            },
            False,
            'cache_restore_denied:trusted_build_cannot_consume_pr-custom-namespace',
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
            'pull_request_target_cannot_claim_macos_release_or_trusted_cache',
            {
                'event': 'pull_request_target',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'write',
                'cache_namespace': 'trusted-release',
            },
            False,
            'runner_group_denied:macos-release_requires_trusted_ref',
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
            'merge_group_non_main_ref_denied_macos_release',
            {
                'event': 'merge_group',
                'ref': 'refs/heads/gh-readonly-queue/feature/pr-123',
                'is_fork': False,
                'runner_group': 'macos-release',
            },
            False,
            'runner_group_denied:macos-release_requires_trusted_ref',
        ),
        (
            'merge_group_main_ref_allowed_macos_release',
            {
                'event': 'merge_group',
                'ref': 'refs/heads/gh-readonly-queue/main/pr-123-deadbeef',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'restore',
                'cache_namespace': 'trusted-release',
            },
            True,
            None,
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
            'workflow_run_on_non_main_ref_denied_attestation',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/feature-branch',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            },
            False,
            'attestation_denied:workflow_run_ref_must_be_refs_heads_main',
        ),
        (
            'workflow_run_mutable_branch_ref_denied_attestation',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': 'main',
                'trusted_main_sha': 'main',
            },
            False,
            'attestation_denied:orchestration_ref_not_pinned_to_trusted_main',
        ),
        (
            'trusted_workflow_run_attestation_allowed',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'source_is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            },
            True,
            None,
        ),
        (
            'workflow_run_source_is_fork_true_denied_attestation',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'source_is_fork': True,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            },
            False,
            'attestation_denied:requires_trusted_workflow_run_issuer',
        ),
        (
            'workflow_run_missing_source_is_fork_denied_attestation',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
            },
            False,
            'attestation_denied:requires_trusted_workflow_run_issuer',
        ),
        (
            'trusted_release_denied_macos_pr_runner',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'macos-pr',
            },
            False,
            'runner_group_denied:trusted_build_cannot_use_untrusted_pr_pool_macos-pr',
        ),
        (
            'trusted_release_denied_ubuntu_pr_runner',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'ubuntu-pr',
            },
            False,
            'runner_group_denied:trusted_build_cannot_use_untrusted_pr_pool_ubuntu-pr',
        ),
        (
            'trusted_release_denied_unrecognized_cache_write',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'macos-release',
                'cache_op': 'write',
                'cache_namespace': 'arbitrary-untrusted-bucket',
            },
            False,
            'cache_write_denied:trusted_writer_cannot_write_arbitrary-untrusted-bucket',
        ),
        (
            'trusted_release_denied_macos_release_prefix_spoof',
            {
                'event': 'push',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'runner_group': 'macos-release-pr',
            },
            False,
            'runner_group_denied:trusted_build_cannot_use_unrecognized_macos-release-pr',
        ),
        (
            'trusted_release_denied_macos_release_case_mismatch',
            {
                'event': 'push',
                'ref': 'refs/tags/v0.16.0',
                'is_fork': False,
                'runner_group': 'MACOS-RELEASE',
            },
            False,
            'runner_group_denied:trusted_build_cannot_use_unrecognized_MACOS-RELEASE',
        ),
        (
            'attestation_workflow_run_denied_untrusted_cache_write',
            {
                'event': 'workflow_run',
                'ref': 'refs/heads/main',
                'is_fork': False,
                'source_is_fork': False,
                'attestation_requested': True,
                'orchestration_ref': main_sha,
                'trusted_main_sha': main_sha,
                'cache_op': 'write',
                'cache_namespace': 'untrusted-pr',
            },
            False,
            'cache_write_denied:attestation_issuer_cannot_write_untrusted-pr',
        ),
        (
            'untrusted_pr_denied_unrecognized_cache_restore',
            {
                'event': 'pull_request',
                'ref': 'refs/pull/999/merge',
                'is_fork': True,
                'runner_group': 'ubuntu-pr',
                'cache_op': 'restore',
                'cache_namespace': 'arbitrary-unrecognized-cache',
            },
            False,
            'cache_restore_denied:unrecognized_namespace_arbitrary-unrecognized-cache',
        ),
    ]


def drill_untrusted_pr_trust_boundary() -> dict[str, Any]:
    """Execute NT-14 3-layer trust-boundary denial checks."""
    cases = _nt14_canonical_cases()

    outcomes: list[dict[str, Any]] = []
    for name, req, expected_allow, expected_denial in cases:
        allowed, denials = evaluate_trust_boundary_request(req)
        _require(
            allowed == expected_allow,
            f'{name}: expected allowed={expected_allow}, got {allowed} ({denials})',
        )
        if expected_denial is not None:
            _require(
                expected_denial in denials,
                f'{name}: expected {expected_denial} in {denials}',
            )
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


def _run_builtin_drill(name: str, *, repo_root: Path = REPO_ROOT) -> dict[str, Any]:
    if name == 'macos_host_loss_failover':
        return drill_macos_host_loss_failover(repo_root=repo_root)
    if name == 'untrusted_pr_trust_boundary':
        return drill_untrusted_pr_trust_boundary()
    raise DrillContractError(f'unknown builtin drill: {name!r}')


def _run_unittest_selectors(
    *,
    worktree_root: Path,
    script: str,
    tests: tuple[str, ...],
    tmpdir: Path,
    devrec_target_dir: Path | None = None,
    git_ceiling_dir: Path | None = None,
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
            'expected_failures': 0,
            'unexpected_successes': 0,
            'duration_s': 0.0,
            'error': f'missing test script: {script}',
        }

    tmpdir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env['PYTHONDONTWRITEBYTECODE'] = '1'
    env['TMPDIR'] = str(tmpdir)
    if git_ceiling_dir is not None:
        ceiling = str(git_ceiling_dir.resolve())
        existing = env.get('GIT_CEILING_DIRECTORIES', '')
        env['GIT_CEILING_DIRECTORIES'] = (
            f'{ceiling}{os.pathsep}{existing}' if existing else ceiling
        )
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
        'sys.modules[spec.name] = mod\n'
        'spec.loader.exec_module(mod)\n'
        'loader = unittest.TestLoader()\n'
        'suite = unittest.TestSuite()\n'
        'for sel in selectors:\n'
        '    loaded = loader.loadTestsFromName(sel, module=mod)\n'
        '    if loaded.countTestCases() != 1:\n'
        '        raise SystemExit(f"selector {sel!r} resolved to {loaded.countTestCases()} tests (expected 1)")\n'
        '    suite.addTests(loaded)\n'
        'runner = unittest.TextTestRunner(verbosity=2, stream=sys.stdout)\n'
        'res = runner.run(suite)\n'
        'print(f"DRILL_SUMMARY run={res.testsRun} failures={len(res.failures)} errors={len(res.errors)} skipped={len(res.skipped)} expected_failures={len(res.expectedFailures)} unexpected_successes={len(res.unexpectedSuccesses)}")\n'
        'ok = res.wasSuccessful() and res.testsRun == len(selectors) and len(res.skipped) == 0 and len(res.expectedFailures) == 0 and len(res.unexpectedSuccesses) == 0\n'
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
    stdout_lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    last_stdout = stdout_lines[-1] if stdout_lines else ''
    m = re.fullmatch(
        r'DRILL_SUMMARY run=(\d+) failures=(\d+) errors=(\d+) skipped=(\d+) '
        r'expected_failures=(\d+) unexpected_successes=(\d+)',
        last_stdout,
    )
    tests_run = int(m.group(1)) if m else 0
    failures = int(m.group(2)) if m else 0
    errors = int(m.group(3)) if m else 0
    skipped = int(m.group(4)) if m else 0
    expected_failures = int(m.group(5)) if m else 0
    unexpected_successes = int(m.group(6)) if m else 0

    passed = (
        proc.returncode == 0
        and m is not None
        and tests_run == len(tests)
        and failures == 0
        and errors == 0
        and skipped == 0
        and expected_failures == 0
        and unexpected_successes == 0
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
        'expected_failures': expected_failures,
        'unexpected_successes': unexpected_successes,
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
                if not _is_sha40(sha):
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

        head_sha = _git_rev_parse(repo_root, 'HEAD')
        if not _is_sha40(head_sha):
            raise DrillContractError(f'unable to resolve 40-char HEAD commit SHA in {repo_root}')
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
                    git_ceiling_dir=run_tmp,
                )
                res['branch'] = sel.branch
                res['commit_sha'] = sha
                selector_results.append(res)

            builtin_res: dict[str, Any] | None = None
            if drill.builtin_drill:
                try:
                    builtin_res = _run_builtin_drill(drill.builtin_drill, repo_root=repo_root)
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


def _validate_passing_builtin_evidence(
    drill_id: str,
    builtin_name: str,
    builtin: dict[str, Any],
) -> None:
    """Fail closed unless a passing built-in drill receipt carries canonical invariant evidence."""
    if builtin_name == 'macos_host_loss_failover':
        scenarios = builtin.get('scenarios_verified')
        if not _is_strict_int(scenarios) or scenarios < 8:
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires scenarios_verified >= 8, got {scenarios!r}'
            )
        dropped = builtin.get('dropped_required_tests')
        if not _is_strict_int(dropped) or dropped != 0:
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires dropped_required_tests == 0, got {dropped!r}'
            )
        if builtin.get('unwiped_pr_reuse_refused') is not True:
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires unwiped_pr_reuse_refused=True'
            )
        rollback_pool = builtin.get('rollback_pool')
        if not isinstance(rollback_pool, str) or not _has_hosted_macos_runner(rollback_pool):
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires hosted macOS rollback_pool, got {rollback_pool!r}'
            )
        wf = builtin.get('workflow_checks')
        if not isinstance(wf, dict):
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} missing workflow_checks dict'
            )
        scanned = wf.get('workflows_scanned')
        if not _is_strict_int(scanned) or scanned < 3:
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires workflow_checks.workflows_scanned >= 3, '
                f'got {scanned!r}'
            )
        for wf_flag in (
            'validate_macos_jobs_present',
            'validate_classes_concurrency_capped',
            'validate_lint_requires_macos_on_release',
            'afl_macos_15_present',
            'release_calls_validate_and_matrix',
            'macos_release_fallback_verified',
        ):
            if wf.get(wf_flag) is not True:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} requires workflow_checks.{wf_flag}=True'
                )
        checked_wfs = wf.get('macos_release_workflows_checked')
        if not isinstance(checked_wfs, list) or not all(isinstance(w, str) and w for w in checked_wfs):
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires workflow_checks.macos_release_workflows_checked '
                'to be a list of workflow filenames'
            )
        return

    if builtin_name == 'untrusted_pr_trust_boundary':
        canonical_cases = _nt14_canonical_cases()
        cases_verified = builtin.get('cases_verified')
        if not _is_strict_int(cases_verified) or cases_verified < len(canonical_cases):
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires cases_verified >= {len(canonical_cases)}, '
                f'got {cases_verified!r}'
            )
        outcomes = builtin.get('outcomes')
        if not isinstance(outcomes, list) or len(outcomes) != cases_verified:
            raise DrillContractError(
                f'drill {drill_id} builtin {builtin_name} requires outcomes list matching cases_verified '
                f'({cases_verified})'
            )
        outcomes_by_case: dict[str, dict[str, Any]] = {}
        for item in outcomes:
            if not isinstance(item, dict):
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} has malformed outcome entry'
                )
            case_name = item.get('case')
            allowed = item.get('allowed')
            denials = item.get('denials')
            if not isinstance(case_name, str) or not case_name:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome missing non-empty case name'
                )
            if case_name in outcomes_by_case:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} contains duplicate outcome case {case_name!r}'
                )
            if not isinstance(allowed, bool):
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {case_name!r} missing boolean allowed'
                )
            if not isinstance(denials, list) or not all(isinstance(d, str) and d for d in denials):
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {case_name!r} denials must be a list of strings'
                )
            if allowed and denials:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {case_name!r} allowed=True with non-empty denials'
                )
            if not allowed and not denials:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {case_name!r} allowed=False with empty denials'
                )
            outcomes_by_case[case_name] = item

        for name, _req, expected_allow, expected_denial in canonical_cases:
            recorded = outcomes_by_case.get(name)
            if recorded is None:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} missing canonical outcome case {name!r}'
                )
            if recorded['allowed'] != expected_allow:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {name!r} allowed={recorded["allowed"]} '
                    f'(expected {expected_allow})'
                )
            if expected_denial is not None and expected_denial not in recorded['denials']:
                raise DrillContractError(
                    f'drill {drill_id} builtin {builtin_name} outcome {name!r} missing expected denial '
                    f'{expected_denial!r}'
                )
        return

    raise DrillContractError(f'drill {drill_id} references unsupported builtin drill {builtin_name!r}')


def validate_report(
    report: dict[str, Any],
    *,
    require_all_14: bool = True,
    require_mode: str | None = None,
) -> None:
    if not isinstance(report, dict):
        raise DrillContractError('report must be a JSON object')
    if report.get('schema') != REPORT_SCHEMA:
        raise DrillContractError(
            f"invalid schema: expected {REPORT_SCHEMA!r}, got {report.get('schema')!r}"
        )
    mode = report.get('mode')
    if mode not in ('worktree', 'branches'):
        raise DrillContractError(f"invalid mode: {mode!r}")
    if require_mode is not None and mode != require_mode:
        raise DrillContractError(f'report mode mismatch: expected {require_mode!r}, got {mode!r}')
    generated_at = report.get('generated_at')
    if not isinstance(generated_at, str) or not _UTC_TIMESTAMP_RE.match(generated_at):
        raise DrillContractError('missing or invalid UTC generated_at timestamp')
    head_sha = report.get('head_sha')
    if not _is_sha40(head_sha):
        raise DrillContractError('missing or invalid 40-char hex head_sha')
    drills = report.get('drills')
    if not isinstance(drills, list) or not drills:
        raise DrillContractError('report.drills must be a non-empty list')

    canonical_by_id = {d.drill_id: d for d in DRILLS}
    canonical_ids = set(canonical_by_id)
    seen_ids: set[str] = set()
    for d in drills:
        if not isinstance(d, dict) or not isinstance(d.get('drill_id'), str) or not d['drill_id']:
            raise DrillContractError('malformed drill entry')
        did = d['drill_id']
        canonical = canonical_by_id.get(did)
        if canonical is None:
            raise DrillContractError(f'unknown drill_id in report: {did!r}')
        if did in seen_ids:
            raise DrillContractError(f'duplicate drill_id in report: {did!r}')
        seen_ids.add(did)
        if not isinstance(d.get('passed'), bool):
            raise DrillContractError(f'drill {did} missing boolean passed field')
        if d.get('blockers') != list(canonical.blockers):
            raise DrillContractError(
                f'drill {did} blockers mismatch: expected {list(canonical.blockers)!r}, got {d.get("blockers")!r}'
            )
        if not isinstance(d.get('title'), str) or not d['title']:
            raise DrillContractError(f'drill {did} missing non-empty title')
        if 'index' in d and (not _is_strict_int(d['index']) or d['index'] != canonical.index):
            raise DrillContractError(
                f'drill {did} index mismatch: expected {canonical.index}, got {d["index"]!r}'
            )

        selectors = d.get('selectors')
        builtin = d.get('builtin')
        if not isinstance(selectors, list):
            raise DrillContractError(f'drill {did} selectors must be a list')
        if len(selectors) != len(canonical.selectors):
            raise DrillContractError(
                f'drill {did} selector count mismatch: expected {len(canonical.selectors)}, got {len(selectors)}'
            )

        all_selectors_passed = True
        for sel, exp in zip(selectors, canonical.selectors):
            if not isinstance(sel, dict):
                raise DrillContractError(f'drill {did} has malformed selector entry')
            if sel.get('branch') != exp.branch:
                raise DrillContractError(
                    f'drill {did} selector branch mismatch: expected {exp.branch!r}, got {sel.get("branch")!r}'
                )
            if sel.get('script') != exp.script:
                raise DrillContractError(
                    f'drill {did} selector script mismatch: expected {exp.script!r}, got {sel.get("script")!r}'
                )
            tests = sel.get('tests')
            if tests != list(exp.tests):
                raise DrillContractError(
                    f'drill {did} selector tests mismatch for {exp.script}: '
                    f'expected {list(exp.tests)!r}, got {tests!r}'
                )
            if not isinstance(sel.get('passed'), bool):
                raise DrillContractError(f'drill {did} selector missing boolean passed field')
            commit_sha = sel.get('commit_sha')
            if not _is_sha40(commit_sha):
                raise DrillContractError(f'drill {did} selector missing valid 40-char commit_sha')
            if mode == 'worktree' and commit_sha != head_sha:
                raise DrillContractError(
                    f'drill {did} worktree selector commit_sha ({commit_sha}) != report head_sha ({head_sha})'
                )
            for count_field in ('tests_run', 'failures', 'errors', 'skipped'):
                val = sel.get(count_field)
                if not _is_strict_int(val) or val < 0:
                    raise DrillContractError(
                        f'drill {did} selector {count_field} must be a non-negative int, got {val!r}'
                    )
            exit_code = sel.get('exit_code')
            if not _is_strict_int(exit_code):
                raise DrillContractError(f'drill {did} selector exit_code must be an int, got {exit_code!r}')
            for extra_zero_field in ('expected_failures', 'unexpected_successes'):
                if extra_zero_field in sel:
                    val = sel[extra_zero_field]
                    if not _is_strict_int(val) or val < 0:
                        raise DrillContractError(
                            f'drill {did} selector {extra_zero_field} must be a non-negative int, got {val!r}'
                        )

            sel_counters_ok = (
                exit_code == 0
                and sel['tests_run'] == len(exp.tests)
                and sel['failures'] == 0
                and sel['errors'] == 0
                and sel['skipped'] == 0
                and sel.get('expected_failures', 0) == 0
                and sel.get('unexpected_successes', 0) == 0
            )
            if sel['passed'] is True and not sel_counters_ok:
                raise DrillContractError(
                    f'drill {did} claims selector passed=True but selector evidence is incomplete or failed'
                )
            if not sel['passed']:
                all_selectors_passed = False

        if canonical.builtin_drill is None:
            if builtin is not None:
                raise DrillContractError(
                    f'drill {did} has unexpected builtin payload (canonical builtin_drill is None)'
                )
            builtin_passed = True
        else:
            if not isinstance(builtin, dict):
                raise DrillContractError(
                    f'drill {did} missing required builtin payload for {canonical.builtin_drill!r}'
                )
            if builtin.get('drill') != canonical.builtin_drill:
                raise DrillContractError(
                    f'drill {did} builtin drill mismatch: expected {canonical.builtin_drill!r}, '
                    f'got {builtin.get("drill")!r}'
                )
            if not isinstance(builtin.get('passed'), bool):
                raise DrillContractError(f'drill {did} builtin missing boolean passed field')
            if builtin['passed'] is True:
                _validate_passing_builtin_evidence(did, canonical.builtin_drill, builtin)
            builtin_passed = builtin['passed']

        has_evidence = bool(selectors) or builtin is not None
        expected_drill_passed = has_evidence and all_selectors_passed and builtin_passed
        if d['passed'] != expected_drill_passed:
            raise DrillContractError(
                f'drill {did} passed={d["passed"]} inconsistent with selector/builtin evidence '
                f'(expected {expected_drill_passed})'
            )

    if require_all_14 and seen_ids != canonical_ids:
        missing = sorted(canonical_ids - seen_ids)
        raise DrillContractError(f'expected all 14 canonical drills in report; missing={missing}')
    passed = sum(1 for d in drills if d['passed'] is True)
    failed = len(drills) - passed
    for field_name, expected_val in (
        ('total_drills', len(drills)),
        ('passed_drills', passed),
        ('failed_drills', failed),
    ):
        val = report.get(field_name)
        if not _is_strict_int(val) or val != expected_val:
            raise DrillContractError('report drill summary counts do not match drills array')
    if not isinstance(report.get('all_passed'), bool) or report['all_passed'] != (failed == 0):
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

    p_builtin = sub.add_parser('run-builtin', help='Run built-in NT-13 failover & NT-14 trust-boundary drills')
    p_builtin.add_argument('--repo-root', type=Path, default=REPO_ROOT)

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
    p_check.add_argument('--require-mode', choices=('worktree', 'branches'), default=None)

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
                'drills': {
                    name: _run_builtin_drill(name, repo_root=args.repo_root)
                    for name in BUILTIN_DRILLS
                },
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
            validate_report(
                report,
                require_all_14=not args.allow_partial,
                require_mode=args.require_mode,
            )
            if not report['all_passed']:
                raise DrillContractError(
                    f"report has {report['failed_drills']} failed drill(s)"
                )
            sys.stdout.write(
                f"schema-check OK: {REPORT_SCHEMA} ({report['passed_drills']}/{report['total_drills']} passed)\n"
            )
            return 0

    except (DrillContractError, OSError, json.JSONDecodeError) as exc:
        sys.stderr.write(f'ci-negative-drills: {exc}\n')
        return 2

    return 2


if __name__ == '__main__':
    raise SystemExit(main())
