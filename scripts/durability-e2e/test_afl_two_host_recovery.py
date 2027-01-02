#!/usr/bin/env python3
"""Unit and adversarial negative-control tests for GA 22 two-host AFL recovery."""

from __future__ import annotations

import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))

import afl_two_host_recovery as suite  # noqa: E402

SCRIPT_PATH = Path(__file__).resolve().with_name("afl_two_host_recovery.py")


class TestEd25519AndPoolReceipts(unittest.TestCase):
    def test_rfc8032_vectors_sign_verify_and_reject_tamper(self):
        # RFC 8032 Section 7.1 TEST 1 (empty message)
        seed1 = bytes.fromhex(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
        )
        expected_pk1 = bytes.fromhex(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        )
        expected_sig1 = bytes.fromhex(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        )
        self.assertEqual(suite.ed25519_public_key_from_seed(seed1), expected_pk1)
        sig1 = suite.ed25519_sign(seed1, b"")
        self.assertEqual(sig1, expected_sig1)
        self.assertTrue(suite.ed25519_verify(expected_pk1, b"", sig1))
        self.assertFalse(suite.ed25519_verify(expected_pk1, b"x", sig1))

        # RFC 8032 Section 7.1 TEST 2 (1-byte message 0x72)
        seed2 = bytes.fromhex(
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb"
        )
        expected_pk2 = bytes.fromhex(
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
        )
        expected_sig2 = bytes.fromhex(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
            "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
        )
        self.assertEqual(suite.ed25519_public_key_from_seed(seed2), expected_pk2)
        sig2 = suite.ed25519_sign(seed2, b"\x72")
        self.assertEqual(sig2, expected_sig2)
        self.assertTrue(suite.ed25519_verify(expected_pk2, b"\x72", sig2))

        # Reject non-canonical S >= L (malleability guard).
        s_val = int.from_bytes(sig2[32:], "little")
        malleated = sig2[:32] + (s_val + suite._ED_L).to_bytes(32, "little")
        self.assertFalse(suite.ed25519_verify(expected_pk2, b"\x72", malleated))

    def test_pool_lease_and_dispatch_receipt_verification(self):
        topo, seed = suite.default_mock_topology()
        pool = topo["pool"]
        lease = suite.sign_lease_grant(
            seed=seed,
            lease_id="lease-unit-1",
            pool_id=pool["pool_id"],
            worker_fingerprint=pool["worker_fingerprint"],
            required_lanes=1,
            expires_in_ms=60_000,
        )
        self.assertEqual(
            suite.verify_lease_grant_receipt(
                lease,
                expected_pool_id=pool["pool_id"],
                expected_worker_fingerprint=pool["worker_fingerprint"],
                pinned_verifying_key_b64=pool["worker_verifying_key"],
            ),
            [],
        )

        other_pk = suite.encode_b64(suite.ed25519_public_key_from_seed(b"\x22" * 32))
        self.assertIn(
            "lease_receipt_signature_invalid",
            suite.verify_lease_grant_receipt(
                lease,
                expected_pool_id=pool["pool_id"],
                expected_worker_fingerprint=pool["worker_fingerprint"],
                pinned_verifying_key_b64=other_pk,
            ),
        )

        adapter_digest = suite.sha256_text("adapter-test")
        dispatch = suite.sign_dispatch_result(
            seed=seed,
            worker_fingerprint=pool["worker_fingerprint"],
            adapter_digest=adapter_digest,
            idempotency_key="idem-unit-1",
            result={"status": "ok", "count": 1},
            usage={"cost_microusd": 100, "tokens": 50},
        )
        self.assertEqual(
            suite.verify_dispatch_result_receipt(
                dispatch,
                expected_worker_fingerprint=pool["worker_fingerprint"],
                expected_adapter_digest=adapter_digest,
                expected_idempotency_key="idem-unit-1",
                pinned_verifying_key_b64=pool["worker_verifying_key"],
            ),
            [],
        )

        tampered = copy.deepcopy(dispatch)
        tampered["result"]["count"] = 2
        self.assertIn(
            "dispatch_receipt_result_digest_mismatch",
            suite.verify_dispatch_result_receipt(
                tampered,
                expected_worker_fingerprint=pool["worker_fingerprint"],
                expected_adapter_digest=adapter_digest,
                expected_idempotency_key="idem-unit-1",
                pinned_verifying_key_b64=pool["worker_verifying_key"],
            ),
        )


class TestTopologyValidation(unittest.TestCase):
    def test_valid_two_host_topology_without_and_with_etcd(self):
        topo, _ = suite.default_mock_topology(etcd_advertised=False)
        ok, violations, summary = suite.validate_two_host_topology(topo)
        self.assertTrue(ok, violations)
        self.assertTrue(summary["distinct_machines_verified"])
        self.assertTrue(summary["distinct_boot_ids_verified"])
        self.assertEqual(summary["etcd_status"], "excluded_not_advertised")

        topo_etcd, _ = suite.default_mock_topology(etcd_advertised=True)
        ok2, violations2, summary2 = suite.validate_two_host_topology(topo_etcd)
        self.assertTrue(ok2, violations2)
        self.assertEqual(summary2["etcd_status"], "advertised_dedicated_fenced")

    def test_single_host_fallback_same_machine_id_boot_id_hostname_or_alias_fails(self):
        base, _ = suite.default_mock_topology()

        same_mid = copy.deepcopy(base)
        same_mid["worker"]["machine_id"] = same_mid["coordinator"]["machine_id"]
        ok, violations, _ = suite.validate_two_host_topology(same_mid)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:identical_machine_id", violations)

        same_bid = copy.deepcopy(base)
        same_bid["worker"]["boot_id"] = same_bid["coordinator"]["boot_id"]
        ok, violations, _ = suite.validate_two_host_topology(same_bid)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:identical_boot_id", violations)

        same_hn = copy.deepcopy(base)
        same_hn["worker"]["hostname"] = same_hn["coordinator"]["hostname"]
        ok, violations, _ = suite.validate_two_host_topology(same_hn)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:identical_hostname", violations)

        ep_alias = copy.deepcopy(base)
        ep_alias["worker"]["endpoint"] = f"http://{ep_alias['coordinator']['address']}:9443"
        ep_alias["pool"]["endpoint"] = ep_alias["worker"]["endpoint"]
        ok, violations, _ = suite.validate_two_host_topology(ep_alias)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:endpoint_aliases_coordinator", violations)

    def test_unix_socket_loopback_ssh_and_example_uris_fail(self):
        bad_endpoints = [
            ("unix:///tmp/af-worker.sock", "worker.endpoint:unix_socket_endpoint_forbidden"),
            ("unix:/run/af/worker.sock", "worker.endpoint:unix_socket_endpoint_forbidden"),
            ("http://127.0.0.1:9443", "worker.endpoint:loopback_endpoint_forbidden"),
            ("http://127.0.1.1:9443", "worker.endpoint:loopback_endpoint_forbidden"),
            ("http://localhost:9443", "worker.endpoint:loopback_endpoint_forbidden"),
            ("http://[::1]:9443", "worker.endpoint:loopback_endpoint_forbidden"),
            ("http://[::ffff:127.0.0.1]:9443", "worker.endpoint:loopback_endpoint_forbidden"),
            ("http://0.0.0.0:9443", "worker.endpoint:unspecified_endpoint_forbidden"),
            ("ssh://worker@10.220.0.12/af", "worker.endpoint:ssh_uri_endpoint_forbidden"),
            ("worker@10.220.0.12:/srv/af", "worker.endpoint:ssh_uri_endpoint_forbidden"),
            ("http://worker.example.com:9443", "worker.endpoint:example_uri_forbidden"),
            ("http://10.220.0.12", "worker.endpoint:endpoint_port_required"),
        ]
        base, _ = suite.default_mock_topology()
        for endpoint, expected_code in bad_endpoints:
            with self.subTest(endpoint=endpoint):
                topo = copy.deepcopy(base)
                topo["worker"]["endpoint"] = endpoint
                topo["pool"]["endpoint"] = endpoint
                ok, violations, _ = suite.validate_two_host_topology(topo)
                self.assertFalse(ok, f"expected {endpoint} to fail")
                self.assertIn(expected_code, violations)

        # Reject non-canonical IPv4 loopback, link-local, IPv4-mapped coordinator alias,
        # https:// worker endpoint (pool.rs rejects https://), and malformed etcd config.
        extra_bad = [
            ("http://127.1:9443", "worker.endpoint:non_canonical_ip_literal_forbidden"),
            ("http://2130706433:9443", "worker.endpoint:non_canonical_ip_literal_forbidden"),
            ("http://0x7f000001:9443", "worker.endpoint:non_canonical_ip_literal_forbidden"),
            ("http://0177.0.0.1:9443", "worker.endpoint:non_canonical_ip_literal_forbidden"),
            ("http://169.254.169.254:9443", "worker.endpoint:link_local_endpoint_forbidden"),
            ("http://[fe80::1]:9443", "worker.endpoint:link_local_endpoint_forbidden"),
            ("http://[::ffff:169.254.169.254]:9443", "worker.endpoint:link_local_endpoint_forbidden"),
            ("http://[fe80::1%25lo0]:9443", "worker.endpoint:endpoint_zone_id_forbidden"),
            ("https://10.220.0.12:9443", "worker.endpoint:unsupported_transport_scheme:https"),
        ]
        for endpoint, expected_code in extra_bad:
            with self.subTest(endpoint=endpoint):
                topo = copy.deepcopy(base)
                topo["worker"]["endpoint"] = endpoint
                topo["pool"]["endpoint"] = endpoint
                ok, violations, _ = suite.validate_two_host_topology(topo)
                self.assertFalse(ok, f"expected {endpoint} to fail")
                self.assertIn(expected_code, violations)

        # IPv4-mapped IPv6 aliasing coordinator address MUST fail.
        mapped_alias = copy.deepcopy(base)
        mapped_alias["worker"]["endpoint"] = "http://[::ffff:10.220.0.11]:9443"
        mapped_alias["pool"]["endpoint"] = mapped_alias["worker"]["endpoint"]
        ok, violations, _ = suite.validate_two_host_topology(mapped_alias)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:endpoint_aliases_coordinator", violations)

        # Reverse direction: coordinator has IPv4-mapped IPv6, worker uses IPv4.
        mapped_coord = copy.deepcopy(base)
        mapped_coord["coordinator"]["address"] = "::ffff:10.220.0.12"
        ok, violations, _ = suite.validate_two_host_topology(mapped_coord)
        self.assertFalse(ok)
        self.assertIn("single_host_fallback:endpoint_aliases_coordinator", violations)

        # Etcd endpoints MAY use https:// (while worker.endpoint strictly allows http://).
        etcd_https, _ = suite.default_mock_topology(etcd_advertised=True)
        etcd_https["etcd"]["endpoints"] = ["https://10.220.0.21:2379"]
        ok, violations, _ = suite.validate_two_host_topology(etcd_https)
        self.assertTrue(ok, violations)

        # Malformed etcd configs MUST fail closed rather than degrading to excluded.
        etcd_list = copy.deepcopy(base)
        etcd_list["etcd"] = []
        ok, violations, _ = suite.validate_two_host_topology(etcd_list)
        self.assertFalse(ok)
        self.assertIn("etcd:invalid_etcd_config", violations)

        etcd_str_adv = copy.deepcopy(base)
        etcd_str_adv["etcd"] = {"advertised": "true", "dedicated_cluster": False}
        ok, violations, _ = suite.validate_two_host_topology(etcd_str_adv)
        self.assertFalse(ok)
        self.assertIn("etcd:advertised_must_be_boolean", violations)

    def test_local_dispatch_unpinned_key_disk_floor_and_unqualified_etcd_fail(self):
        base, _ = suite.default_mock_topology(etcd_advertised=True)

        local_mode = copy.deepcopy(base)
        local_mode["pool"]["dispatch_mode"] = "local"
        ok, violations, _ = suite.validate_two_host_topology(local_mode)
        self.assertFalse(ok)
        self.assertIn("pool:local_dispatch_fallback_forbidden", violations)

        no_key = copy.deepcopy(base)
        no_key["pool"]["worker_verifying_key"] = ""
        ok, violations, _ = suite.validate_two_host_topology(no_key)
        self.assertFalse(ok)
        self.assertIn("pool:missing_pinned_worker_verifying_key", violations)

        low_disk = copy.deepcopy(base)
        low_disk["worker"]["free_disk_bytes"] = suite.MANDATORY_MIN_FREE_DISK_BYTES - 1
        ok, violations, _ = suite.validate_two_host_topology(low_disk)
        self.assertFalse(ok)
        self.assertIn("worker:disk_floor_refused", violations)

        shared_etcd = copy.deepcopy(base)
        shared_etcd["etcd"]["dedicated_cluster"] = False
        shared_etcd["etcd"]["fenced_keyspace"] = False
        ok, violations, _ = suite.validate_two_host_topology(shared_etcd)
        self.assertFalse(ok)
        self.assertIn("etcd:unqualified_shared_cluster_forbidden", violations)
        self.assertIn("etcd:unfenced_keyspace_forbidden", violations)


class TestFullMockSuiteAndNegativeControls(unittest.TestCase):
    def _run_mock(self, *, etcd_advertised: bool = False, hooks: suite.MockFaultHooks | None = None):
        topo, seed = suite.default_mock_topology(etcd_advertised=etcd_advertised)
        return suite.run_suite(
            mode="mock_fixture",
            topology=topo,
            driver_factory=lambda t: suite.MockTwoHostDriver(t, seed, hooks=hooks),
        )

    def test_full_mock_suite_passes_all_five_core_trials_etcd_excluded(self):
        bundle = self._run_mock(etcd_advertised=False)
        self.assertEqual(bundle["verdict"], "PASS")
        self.assertEqual(bundle["exit_code"], suite.EXIT_PASS)
        self.assertFalse(bundle["release_qualifying"])
        self.assertTrue(bundle["redaction_audit"]["clean"])
        by_id = {row["trial_id"]: row for row in bundle["failure_matrix"]}
        for core_id in suite.TRIAL_ORDER[:-1]:
            self.assertEqual(by_id[core_id]["status"], "pass", by_id[core_id])
            self.assertEqual(by_id[core_id]["witness_commits"], 1)
            self.assertEqual(by_id[core_id]["settlement_count"], 1)
            self.assertEqual(by_id[core_id]["resubmission_count"], 0)
            self.assertTrue(by_id[core_id]["signed_receipt_verified"])
            self.assertTrue(by_id[core_id]["cleanup_confirmed"])
        self.assertEqual(by_id["etcd_fenced_coordinator"]["status"], "excluded")
        self.assertEqual(
            bundle["claims_scope"]["etcd_coordination_excluded_reason"],
            "etcd_coordination_not_advertised",
        )
        ok, errs = suite.verify_redacted_bundle(bundle)
        self.assertTrue(ok, errs)

    def test_full_mock_suite_passes_with_dedicated_fenced_etcd(self):
        bundle = self._run_mock(etcd_advertised=True)
        self.assertEqual(bundle["verdict"], "PASS")
        self.assertFalse(bundle["release_qualifying"])
        by_id = {row["trial_id"]: row for row in bundle["failure_matrix"]}
        for tid in suite.TRIAL_ORDER:
            self.assertEqual(by_id[tid]["status"], "pass", by_id[tid])
        ok, errs = suite.verify_redacted_bundle(bundle)
        self.assertTrue(ok, errs)

    def test_wrong_target_and_ineligible_fallback_must_fail(self):
        b1 = self._run_mock(hooks=suite.MockFaultHooks(wrong_target_local_fallback=True))
        self.assertEqual(b1["verdict"], "FAIL")
        row1 = b1["failure_matrix"][0]
        self.assertIn("missing_target_local_fallback_forbidden", row1["violations"])

        b2 = self._run_mock(hooks=suite.MockFaultHooks(ineligible_target_local_fallback=True))
        self.assertEqual(b2["verdict"], "FAIL")
        row2 = b2["failure_matrix"][0]
        self.assertIn("ineligible_target_local_fallback_forbidden", row2["violations"])

    def test_duplicate_effect_witness_double_settlement_and_resubmission_must_fail(self):
        b_dup = self._run_mock(hooks=suite.MockFaultHooks(duplicate_effect_commit=True))
        self.assertEqual(b_dup["verdict"], "FAIL")
        lost_row = next(r for r in b_dup["failure_matrix"] if r["trial_id"] == "lost_reply_after_commit")
        self.assertIn("duplicate_or_missing_effect_commit:got_2", lost_row["violations"])

        b_settle = self._run_mock(hooks=suite.MockFaultHooks(double_settlement=True))
        self.assertEqual(b_settle["verdict"], "FAIL")
        conn_row = next(r for r in b_settle["failure_matrix"] if r["trial_id"] == "connection_loss_mid_run")
        self.assertIn("expected_exact_one_settlement:got_2", conn_row["violations"])

        b_resub = self._run_mock(hooks=suite.MockFaultHooks(unexpected_resubmission=True))
        self.assertEqual(b_resub["verdict"], "FAIL")
        coord_row = next(r for r in b_resub["failure_matrix"] if r["trial_id"] == "coordinator_restart_mid_run")
        self.assertIn("unexpected_resubmission:got_1", coord_row["violations"])

    def test_ambiguous_unresolved_marked_recovered_or_replayed_must_fail(self):
        b_rec = self._run_mock(hooks=suite.MockFaultHooks(ambiguous_marked_recovered=True))
        self.assertEqual(b_rec["verdict"], "FAIL")
        lost_row = next(r for r in b_rec["failure_matrix"] if r["trial_id"] == "lost_reply_after_commit")
        self.assertIn("ambiguous_case_marked_recovered_forbidden", lost_row["violations"])

        b_rep = self._run_mock(hooks=suite.MockFaultHooks(ambiguous_replay_attempt=True))
        self.assertEqual(b_rep["verdict"], "FAIL")
        lost_row2 = next(r for r in b_rep["failure_matrix"] if r["trial_id"] == "lost_reply_after_commit")
        self.assertIn("ambiguous_case_replay_forbidden", lost_row2["violations"])
        self.assertIn("ambiguous_case_duplicate_effect_commit:got_2", lost_row2["violations"])

    def test_missing_or_corrupted_signed_worker_and_lease_receipts_must_fail(self):
        for hook_name, expected_err in (
            ("missing_worker_signature", "dispatch_receipt_missing_signature"),
            ("corrupt_worker_signature", "dispatch_receipt_signature_invalid"),
            ("tamper_result_digest", "dispatch_receipt_result_digest_mismatch"),
            ("missing_lease_signature", "lease_receipt_missing_signature"),
        ):
            with self.subTest(hook=hook_name):
                bundle = self._run_mock(hooks=suite.MockFaultHooks(**{hook_name: True}))
                self.assertEqual(bundle["verdict"], "FAIL")
                wrow = next(r for r in bundle["failure_matrix"] if r["trial_id"] == "worker_restart_mid_run")
                self.assertIn(expected_err, wrow["violations"])

    def test_unbounded_recovery_and_fake_restarts_must_fail(self):
        b_slow = self._run_mock(hooks=suite.MockFaultHooks(unbounded_recovery_delay=True))
        self.assertEqual(b_slow["verdict"], "FAIL")
        conn_row = next(r for r in b_slow["failure_matrix"] if r["trial_id"] == "connection_loss_mid_run")
        self.assertTrue(any(v.startswith("recovery_latency_out_of_bounds") for v in conn_row["violations"]))

        b_wpid = self._run_mock(hooks=suite.MockFaultHooks(same_pid_worker_restart=True))
        self.assertEqual(b_wpid["verdict"], "FAIL")
        wrow = next(r for r in b_wpid["failure_matrix"] if r["trial_id"] == "worker_restart_mid_run")
        self.assertIn("worker_restart_pid_change_not_witnessed", wrow["violations"])

        b_cpid = self._run_mock(hooks=suite.MockFaultHooks(same_pid_coordinator_restart=True))
        self.assertEqual(b_cpid["verdict"], "FAIL")
        crow = next(r for r in b_cpid["failure_matrix"] if r["trial_id"] == "coordinator_restart_mid_run")
        self.assertIn("coordinator_restart_pid_change_not_witnessed", crow["violations"])

    def test_dirty_fixture_leak_and_non_owned_resource_touch_must_fail(self):
        b_dirty = self._run_mock(hooks=suite.MockFaultHooks(dirty_fixture_leak=True))
        self.assertEqual(b_dirty["verdict"], "FAIL")
        self.assertIn("dirty_owned_fixture_leftover", b_dirty["failure_matrix"][0]["violations"])
        self.assertIn("owned_fixture_cleanup_not_confirmed", b_dirty["failure_matrix"][0]["violations"])

        b_touch = self._run_mock(hooks=suite.MockFaultHooks(touch_non_owned_resource=True))
        self.assertEqual(b_touch["verdict"], "FAIL")
        self.assertIn("non_owned_resource_touched", b_touch["failure_matrix"][0]["violations"])
        self.assertIn("non_owned_sentinel_integrity_unconfirmed", b_touch["failure_matrix"][0]["violations"])

    def test_etcd_negative_controls_must_fail(self):
        for hook_name, expected_err in (
            ("etcd_stale_writer_accepted", "etcd_stale_writer_not_fenced"),
            ("etcd_missing_drift_alarm", "etcd_revision_drift_alarm_invariant_failed"),
            ("etcd_projection_mismatch", "etcd_projection_recovery_failed"),
        ):
            with self.subTest(hook=hook_name):
                bundle = self._run_mock(
                    etcd_advertised=True,
                    hooks=suite.MockFaultHooks(**{hook_name: True}),
                )
                self.assertEqual(bundle["verdict"], "FAIL")
                erow = next(r for r in bundle["failure_matrix"] if r["trial_id"] == "etcd_fenced_coordinator")
                self.assertIn(expected_err, erow["violations"])

    def test_evaluate_trial_rejects_signed_failed_error_bool_counts_missing_usage_input_and_etcd_counts(self):
        topo, seed = suite.default_mock_topology(etcd_advertised=True)
        drv = suite.MockTwoHostDriver(topo, seed)
        try:
            # 1) Validly signed dispatch_receipt carrying failed_error MUST fail.
            obs_conn = drv.run_trial("connection_loss_mid_run")
            obs_conn["dispatch_receipt"] = suite.sign_dispatch_result(
                seed=seed,
                worker_fingerprint=topo["pool"]["worker_fingerprint"],
                adapter_digest=obs_conn["expected_adapter_digest"],
                idempotency_key=obs_conn["idempotency_key"],
                result={"ok": False},
                usage={"cost_microusd": 4200, "tokens": 1280},
                failed_error="remote worker crashed with error",
            )
            row, _ = suite.evaluate_trial("connection_loss_mid_run", obs_conn, topo)
            self.assertEqual(row["status"], "fail")
            self.assertIn("dispatch_receipt_unexpected_failed_error", row["violations"])

            # 2) Validly signed dispatch_receipt with usage=None MUST fail.
            obs_nousage = drv.run_trial("worker_restart_mid_run")
            obs_nousage["dispatch_receipt"] = suite.sign_dispatch_result(
                seed=seed,
                worker_fingerprint=topo["pool"]["worker_fingerprint"],
                adapter_digest=obs_nousage["expected_adapter_digest"],
                idempotency_key=obs_nousage["idempotency_key"],
                result={"ok": True},
                usage=None,
            )
            row_nu, _ = suite.evaluate_trial("worker_restart_mid_run", obs_nousage, topo)
            self.assertEqual(row_nu["status"], "fail")
            self.assertIn("dispatch_receipt_missing_usage", row_nu["violations"])

            # 3) Python bool passed as int counters MUST fail.
            obs_bool = drv.run_trial("coordinator_restart_mid_run")
            obs_bool["witness_commits"] = True
            obs_bool["settlement_count"] = True
            obs_bool["resubmission_count"] = False
            row_b, _ = suite.evaluate_trial("coordinator_restart_mid_run", obs_bool, topo)
            self.assertEqual(row_b["status"], "fail")
            self.assertTrue(any("expected_exact_one_witness_commit" in v for v in row_b["violations"]))
            self.assertTrue(any("expected_exact_one_settlement" in v for v in row_b["violations"]))
            self.assertTrue(any("unexpected_resubmission" in v for v in row_b["violations"]))

            # 4) Missing or mismatched input_sha256 on trials 2-5 MUST fail.
            for tid in (
                "connection_loss_mid_run",
                "worker_restart_mid_run",
                "coordinator_restart_mid_run",
                "lost_reply_after_commit",
            ):
                obs_in = drv.run_trial(tid)
                if tid == "lost_reply_after_commit":
                    obs_in["reconciled_suspended_call"]["dispatched_input_sha256"] = suite.sha256_text("wrong")
                else:
                    obs_in["dispatched_input_sha256"] = suite.sha256_text("wrong")
                row_in, _ = suite.evaluate_trial(tid, obs_in, topo)
                self.assertEqual(row_in["status"], "fail", f"{tid} should reject mismatched input digest")
                self.assertTrue(any("input_digest_mismatch" in v for v in row_in["violations"]))

            # 5) Etcd duplicate/missing commit or settlement counts MUST fail (no silent default 1).
            obs_etcd_dup = drv.run_trial("etcd_fenced_coordinator")
            obs_etcd_dup["witness_commits"] = 5
            obs_etcd_dup["settlement_count"] = 3
            row_ed, _ = suite.evaluate_trial("etcd_fenced_coordinator", obs_etcd_dup, topo)
            self.assertEqual(row_ed["status"], "fail")
            self.assertIn("etcd_expected_exact_one_witness_commit:got_5", row_ed["violations"])
            self.assertIn("etcd_expected_exact_one_settlement:got_3", row_ed["violations"])

            obs_etcd_missing = drv.run_trial("etcd_fenced_coordinator")
            obs_etcd_missing.pop("witness_commits")
            obs_etcd_missing.pop("settlement_count")
            row_em, _ = suite.evaluate_trial("etcd_fenced_coordinator", obs_etcd_missing, topo)
            self.assertEqual(row_em["status"], "fail")
            self.assertIn("etcd_expected_exact_one_witness_commit:got_None", row_em["violations"])
            self.assertIn("etcd_expected_exact_one_settlement:got_None", row_em["violations"])
        finally:
            drv.close()


class TestRedactionAndBundleVerification(unittest.TestCase):
    def test_redact_evidence_strips_secrets_paths_keys_and_emails(self):
        dirty = {
            "authorization": "Bearer super-secret-jwt-1234567890",
            "signing_key": "RAW-PRIVATE-KEY",
            "personal_email": "owner@private.org",
            "note": (
                "Loaded /Users/alice/.local/state/af/store with "
                "Bearer abcdefgh12345678 and sk-proj1234567890abcdef "
                "contact alice@corp.example "
                "-----BEGIN PRIVATE KEY-----AAAA-----END PRIVATE KEY-----"
            ),
            "nested": ["/home/bob/work/af", "ssh://bob@10.0.0.5/repo"],
            "tokens": 1280,
        }
        cleaned = suite.redact_evidence(dirty)
        self.assertNotIn("authorization", cleaned)
        self.assertNotIn("signing_key", cleaned)
        self.assertNotIn("personal_email", cleaned)
        self.assertEqual(cleaned["tokens"], 1280)
        self.assertEqual(suite.scan_for_redaction_leaks(cleaned), [])
        serialized = json.dumps(cleaned)
        for forbidden in ("alice", "bob", "super-secret", "sk-proj", "BEGIN PRIVATE KEY", "ssh://"):
            self.assertNotIn(forbidden, serialized)

    def test_verify_redacted_bundle_fails_on_leaks_or_tampered_verdict(self):
        topo, seed = suite.default_mock_topology(etcd_advertised=True)
        bundle = suite.run_suite(
            mode="mock_fixture",
            topology=topo,
            driver_factory=lambda t: suite.MockTwoHostDriver(t, seed),
        )
        ok, errs = suite.verify_redacted_bundle(bundle)
        self.assertTrue(ok, errs)

        leaked_path = copy.deepcopy(bundle)
        leaked_path["human_summary"] = "Ran in /Users/developer/afactory/secret"
        ok, errs = suite.verify_redacted_bundle(leaked_path)
        self.assertFalse(ok)
        self.assertTrue(any("local_user_path_unix" in e for e in errs))

        leaked_secret = copy.deepcopy(bundle)
        leaked_secret["leaked_bearer"] = "Bearer topsecretvalue12345678"
        ok, errs = suite.verify_redacted_bundle(leaked_secret)
        self.assertFalse(ok)
        self.assertTrue(any("bearer_token" in e or "sensitive_key_present" in e for e in errs))

        leaked_email = copy.deepcopy(bundle)
        leaked_email["human_summary"] = "Owner: person@personal-domain.org"
        ok, errs = suite.verify_redacted_bundle(leaked_email)
        self.assertFalse(ok)
        self.assertTrue(any("email_address" in e for e in errs))

        forged_qual = copy.deepcopy(bundle)
        forged_qual["release_qualifying"] = True
        ok, errs = suite.verify_redacted_bundle(forged_qual)
        self.assertFalse(ok)
        self.assertIn("mock_fixture_cannot_be_release_qualifying", errs)

        forged_dup = copy.deepcopy(bundle)
        forged_dup["failure_matrix"][4]["witness_commits"] = 2
        ok, errs = suite.verify_redacted_bundle(forged_dup)
        self.assertFalse(ok)
        self.assertIn("core_matrix_witness_commits_not_one:lost_reply_after_commit:2", errs)

    def test_verify_redacted_bundle_rechecks_ed25519_trials_claims_and_topology(self):
        topo, seed = suite.default_mock_topology(etcd_advertised=True)
        bundle = suite.run_suite(
            mode="mock_fixture",
            topology=topo,
            driver_factory=lambda t: suite.MockTwoHostDriver(t, seed),
        )
        ok, errs = suite.verify_redacted_bundle(bundle)
        self.assertTrue(ok, errs)

        # 1) Stripping trials MUST fail.
        stripped = copy.deepcopy(bundle)
        stripped["trials"] = []
        ok, errs = suite.verify_redacted_bundle(stripped)
        self.assertFalse(ok)
        self.assertIn("pass_missing_required_trials", errs)

        # 2) Tampering ambiguous subchecks in trials[4] MUST fail.
        amb_tamper = copy.deepcopy(bundle)
        amb_tamper["trials"][4]["subchecks"]["ambiguous_marked_recovered"] = True
        amb_tamper["trials"][4]["subchecks"]["ambiguous_outcome"] = "recovered"
        amb_tamper["trials"][4]["subchecks"]["ambiguous_replay_attempted"] = True
        ok, errs = suite.verify_redacted_bundle(amb_tamper)
        self.assertFalse(ok)
        self.assertIn("bundle_ambiguous_marked_recovered_forbidden", errs)
        self.assertIn("bundle_ambiguous_outcome_not_unresolved_safe_stop", errs)
        self.assertIn("bundle_ambiguous_replay_attempted_forbidden", errs)

        # 3) Tampering trials[0] status/commits/cleanup MUST fail.
        t0_tamper = copy.deepcopy(bundle)
        t0_tamper["trials"][0]["status"] = "fail"
        t0_tamper["trials"][0]["witness_commits"] = 2
        t0_tamper["trials"][0]["cleanup"]["non_owned_touched_count"] = 9
        ok, errs = suite.verify_redacted_bundle(t0_tamper)
        self.assertFalse(ok)
        self.assertTrue(any("matrix_trial_status_mismatch" in e for e in errs))
        self.assertTrue(any("core_trial_witness_commits_not_one" in e for e in errs))
        self.assertTrue(any("trial_non_owned_touched_nonzero" in e for e in errs))

        # 4) Forged Ed25519 signature in dispatch_receipt or lease_grant MUST fail (including via CLI).
        forged_sig = copy.deepcopy(bundle)
        forged_sig["trials"][2]["worker_evidence"]["dispatch_receipt"]["signature"] = suite.encode_b64(b"\x00" * 64)
        ok, errs = suite.verify_redacted_bundle(forged_sig)
        self.assertFalse(ok)
        self.assertIn("trial_bundle_verify:worker_restart_mid_run:dispatch_receipt_signature_invalid", errs)

        forged_lease = copy.deepcopy(bundle)
        forged_lease["trials"][1]["worker_evidence"]["lease_grant"]["signature"] = suite.encode_b64(b"\x00" * 64)
        ok, errs = suite.verify_redacted_bundle(forged_lease)
        self.assertFalse(ok)
        self.assertIn("trial_bundle_verify:connection_loss_mid_run:lease_receipt_signature_invalid", errs)

        with tempfile.TemporaryDirectory(prefix="af-ga22-verify-cli-") as tmp:
            bad_bundle_path = Path(tmp) / "forged-sig.json"
            bad_bundle_path.write_text(json.dumps(forged_sig), encoding="utf-8")
            proc = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT_PATH), "--verify-bundle", str(bad_bundle_path)],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc.returncode, suite.EXIT_FAIL)
            out = json.loads(proc.stdout)
            self.assertFalse(out["verified"])
            self.assertIn("trial_bundle_verify:worker_restart_mid_run:dispatch_receipt_signature_invalid", out["errors"])

        # 5) Tampering claims_scope on mock_fixture MUST fail.
        claims_tamper = copy.deepcopy(bundle)
        claims_tamper["claims_scope"]["two_host_recovery_qualified"] = True
        claims_tamper["claims_scope"]["etcd_coordination_qualified"] = True
        ok, errs = suite.verify_redacted_bundle(claims_tamper)
        self.assertFalse(ok)
        self.assertIn("non_qualifying_bundle_cannot_claim_two_host_recovery_qualified", errs)
        self.assertIn("non_qualifying_bundle_cannot_claim_etcd_coordination_qualified", errs)

        # 6) Tampering topology_summary invariants MUST fail.
        topo_tamper = copy.deepcopy(bundle)
        topo_tamper["topology_summary"]["topology_valid"] = False
        topo_tamper["topology_summary"]["dispatch_mode"] = "local"
        topo_tamper["topology_summary"]["transport_scheme"] = "unix"
        topo_tamper["topology_summary"]["worker_boot_id_sha256"] = topo_tamper["topology_summary"]["coordinator_boot_id_sha256"]
        ok, errs = suite.verify_redacted_bundle(topo_tamper)
        self.assertFalse(ok)
        self.assertIn("pass_without_topology_valid", errs)
        self.assertIn("pass_invalid_dispatch_mode:'local'", errs)
        self.assertIn("pass_invalid_transport_scheme:'unix'", errs)
        self.assertIn("pass_with_invalid_or_identical_boot_id_hashes", errs)

        # 7) Python bool counters in bundle MUST fail.
        bool_tamper = copy.deepcopy(bundle)
        bool_tamper["failure_matrix"][0]["witness_commits"] = True
        bool_tamper["trials"][0]["resubmission_count"] = False
        ok, errs = suite.verify_redacted_bundle(bool_tamper)
        self.assertFalse(ok)
        self.assertIn("core_matrix_witness_commits_not_one:placement_and_wrong_target_rejection:True", errs)
        self.assertIn("core_trial_resubmission_nonzero:placement_and_wrong_target_rejection:False", errs)


class TestLiveModeFailClosedAndCli(unittest.TestCase):
    def test_cli_live_mode_without_topology_exits_2_blocked(self):
        with tempfile.TemporaryDirectory(prefix="af-ga22-cli-") as tmp:
            out_json = Path(tmp) / "blocked.json"
            proc = subprocess.run(
                [sys.executable, "-I", "-B", str(SCRIPT_PATH), "--mode", "live", "--output", str(out_json)],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc.returncode, suite.EXIT_BLOCKED, proc.stderr)
            bundle = json.loads(out_json.read_text(encoding="utf-8"))
            self.assertEqual(bundle["verdict"], "BLOCKED")
            self.assertEqual(bundle["exit_code"], suite.EXIT_BLOCKED)
            self.assertFalse(bundle["release_qualifying"])
            self.assertTrue(bundle["blockers"])
            ok, errs = suite.verify_redacted_bundle(bundle)
            self.assertTrue(ok, errs)

    def test_cli_live_mode_without_authorized_hosts_keys_or_grant_exits_2_blocked(self):
        with tempfile.TemporaryDirectory(prefix="af-ga22-cli-") as tmp:
            topo, _ = suite.default_mock_topology()
            # No capacity_grant, hosts unauthorized, missing driver -> MUST exit 2 BLOCKED.
            topo_path = Path(tmp) / "topology.json"
            topo_path.write_text(json.dumps(topo), encoding="utf-8")
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(topo_path),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc.returncode, suite.EXIT_BLOCKED, proc.stderr)
            bundle = json.loads(proc.stdout)
            self.assertEqual(bundle["verdict"], "BLOCKED")
            self.assertFalse(bundle["release_qualifying"])
            self.assertIn("live_mode_missing_capacity_grant", bundle["blockers"])
            self.assertIn("live_mode_coordinator_host_not_authorized", bundle["blockers"])
            self.assertIn("live_mode_worker_host_not_authorized", bundle["blockers"])

            # Missing pinned worker key in live mode also exits 2 BLOCKED.
            topo_nokey = copy.deepcopy(topo)
            topo_nokey["coordinator"]["authorized"] = True
            topo_nokey["worker"]["authorized"] = True
            topo_nokey["pool"]["worker_verifying_key"] = ""
            topo_nokey["worker"]["verifying_key"] = ""
            topo_nokey["capacity_grant"] = {
                "status": "approved",
                "grant_id": "grant-test-01",
                "approved_by": "owner",
                "approved_utc": "2026-12-29T12:00:00Z",
                "scope": "ga-28-two-host-recovery",
                "max_cost_usd": 5.0,
            }
            topo_path.write_text(json.dumps(topo_nokey), encoding="utf-8")
            proc2 = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(topo_path),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc2.returncode, suite.EXIT_BLOCKED, proc2.stderr)
            bundle2 = json.loads(proc2.stdout)
            self.assertIn("live_mode_missing_pinned_worker_keys", bundle2["blockers"])

    def test_cli_mock_mode_and_verify_bundle_roundtrip(self):
        with tempfile.TemporaryDirectory(prefix="af-ga22-cli-") as tmp:
            out_json = Path(tmp) / "bundle.json"
            out_md = Path(tmp) / "matrix.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "mock",
                    "--etcd-advertised",
                    "--output",
                    str(out_json),
                    "--summary-md",
                    str(out_md),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc.returncode, suite.EXIT_PASS, proc.stderr)
            self.assertTrue(out_json.is_file())
            self.assertTrue(out_md.is_file())
            self.assertIn("lost_reply_after_commit", out_md.read_text(encoding="utf-8"))

            verify_proc = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--verify-bundle",
                    str(out_json),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(verify_proc.returncode, suite.EXIT_PASS, verify_proc.stderr)
            verified = json.loads(verify_proc.stdout)
            self.assertTrue(verified["verified"])
            self.assertEqual(verified["errors"], [])

    def test_advertised_etcd_cannot_be_silently_excluded(self):
        topo, _ = suite.default_mock_topology(etcd_advertised=True)
        row, _ = suite.evaluate_trial(
            "etcd_fenced_coordinator",
            {"trial_id": "etcd_fenced_coordinator", "status": "excluded"},
            topo,
        )
        self.assertEqual(row["status"], "fail")
        self.assertIn("etcd_advertised_cannot_be_excluded", row["violations"])

    def test_live_mode_with_hermetic_subprocess_driver_contract(self):
        with tempfile.TemporaryDirectory(prefix="af-ga22-live-contract-") as tmp:
            tmp_path = Path(tmp)
            topo, seed = suite.default_mock_topology(etcd_advertised=True)
            topo["coordinator"]["authorized"] = True
            topo["worker"]["authorized"] = True
            topo["capacity_grant"] = {
                "status": "approved",
                "grant_id": "grant-hermetic-contract-01",
                "approved_by": "test-harness",
                "approved_utc": "2026-12-29T12:00:00Z",
                "scope": "ga-28-two-host-recovery",
                "max_cost_usd": 0.0,
            }
            topo_path = tmp_path / "live-topology.json"
            topo_path.write_text(json.dumps(topo), encoding="utf-8")

            # 1) Passing hermetic subprocess driver proving the JSON stdin/stdout live contract.
            good_driver = tmp_path / "driver_ok.py"
            good_driver.write_text(
                f"#!{sys.executable}\n"
                "import hashlib, json, sys\n"
                f"sys.path.insert(0, {str(SCRIPT_PATH.parent)!r})\n"
                "import afl_two_host_recovery as suite\n"
                "req = json.loads(sys.stdin.read())\n"
                f"seed = bytes.fromhex({seed.hex()!r})\n"
                "drv = suite.MockTwoHostDriver(req['topology'], seed)\n"
                "try:\n"
                "    print(json.dumps(drv.run_trial(req['trial_id'])))\n"
                "finally:\n"
                "    drv.close()\n",
                encoding="utf-8",
            )
            good_driver.chmod(0o755)
            out_ok = tmp_path / "live-ok.json"
            proc_ok = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(topo_path),
                    "--driver",
                    str(good_driver),
                    "--output",
                    str(out_ok),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc_ok.returncode, suite.EXIT_PASS, proc_ok.stderr)
            bundle_ok = json.loads(out_ok.read_text(encoding="utf-8"))
            self.assertEqual(bundle_ok["verdict"], "PASS")
            self.assertTrue(bundle_ok["release_qualifying"])
            self.assertTrue(bundle_ok["claims_scope"]["two_host_recovery_qualified"])
            self.assertTrue(bundle_ok["claims_scope"]["etcd_coordination_qualified"])
            ok, errs = suite.verify_redacted_bundle(bundle_ok)
            self.assertTrue(ok, errs)

            # 2) Live topology with loopback endpoint MUST fail closed BEFORE invoking driver.
            bad_topo = copy.deepcopy(topo)
            bad_topo["worker"]["endpoint"] = "http://127.0.0.1:9443"
            bad_topo["pool"]["endpoint"] = "http://127.0.0.1:9443"
            bad_topo_path = tmp_path / "live-loopback.json"
            bad_topo_path.write_text(json.dumps(bad_topo), encoding="utf-8")
            proc_loop = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(bad_topo_path),
                    "--driver",
                    str(good_driver),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc_loop.returncode, suite.EXIT_FAIL, proc_loop.stderr)
            bundle_loop = json.loads(proc_loop.stdout)
            self.assertEqual(bundle_loop["verdict"], "FAIL")
            self.assertFalse(bundle_loop["release_qualifying"])
            self.assertIn("worker.endpoint:loopback_endpoint_forbidden", bundle_loop["topology_violations"])

            # 3) Live single-host fallback (identical machine_id) with full grant/auth/keys/driver
            # MUST exit 1 (FAIL), matching same_boot_id/loopback and briefs/22.md ("A single-host fallback fails the test").
            same_mid_topo = copy.deepcopy(topo)
            same_mid_topo["worker"]["machine_id"] = same_mid_topo["coordinator"]["machine_id"]
            same_mid_path = tmp_path / "live-same-machine-id.json"
            same_mid_path.write_text(json.dumps(same_mid_topo), encoding="utf-8")
            proc_same_mid = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(same_mid_path),
                    "--driver",
                    str(good_driver),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc_same_mid.returncode, suite.EXIT_FAIL, proc_same_mid.stderr)
            bundle_same_mid = json.loads(proc_same_mid.stdout)
            self.assertEqual(bundle_same_mid["verdict"], "FAIL")
            self.assertEqual(bundle_same_mid["exit_code"], suite.EXIT_FAIL)
            self.assertFalse(bundle_same_mid["release_qualifying"])
            self.assertIn("single_host_fallback:identical_machine_id", bundle_same_mid["topology_violations"])

            # 4) Missing host machine_id in live mode still exits 2 (BLOCKED).
            missing_mid_topo = copy.deepcopy(topo)
            missing_mid_topo["worker"]["machine_id"] = ""
            missing_mid_path = tmp_path / "live-missing-machine-id.json"
            missing_mid_path.write_text(json.dumps(missing_mid_topo), encoding="utf-8")
            proc_missing_mid = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(missing_mid_path),
                    "--driver",
                    str(good_driver),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc_missing_mid.returncode, suite.EXIT_BLOCKED, proc_missing_mid.stderr)
            bundle_missing_mid = json.loads(proc_missing_mid.stdout)
            self.assertEqual(bundle_missing_mid["verdict"], "BLOCKED")
            self.assertIn("live_mode_missing_host_machine_ids", bundle_missing_mid["blockers"])

            # 5) Crashing driver produces a clean FAIL redacted bundle (never unhandled crash).
            crash_driver = tmp_path / "driver_crash.py"
            crash_driver.write_text(
                f"#!{sys.executable}\nimport sys\nsys.exit(7)\n",
                encoding="utf-8",
            )
            crash_driver.chmod(0o755)
            proc_crash = subprocess.run(
                [
                    sys.executable,
                    "-I",
                    "-B",
                    str(SCRIPT_PATH),
                    "--mode",
                    "live",
                    "--topology",
                    str(topo_path),
                    "--driver",
                    str(crash_driver),
                ],
                capture_output=True,
                text=True,
                check=False,
                timeout=30,
            )
            self.assertEqual(proc_crash.returncode, suite.EXIT_FAIL, proc_crash.stderr)
            bundle_crash = json.loads(proc_crash.stdout)
            self.assertEqual(bundle_crash["verdict"], "FAIL")
            self.assertFalse(bundle_crash["release_qualifying"])
            self.assertTrue(bundle_crash["redaction_audit"]["clean"])
            self.assertTrue(
                any(v.startswith("driver_error:") for v in bundle_crash["failure_matrix"][0]["violations"])
            )


if __name__ == "__main__":
    unittest.main()
