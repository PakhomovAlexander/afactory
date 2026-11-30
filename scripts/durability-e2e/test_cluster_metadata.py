"""Run the native CLI with the offline wire fixture and reject counterfeit histories."""

import copy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))

from cluster_metadata import Trial
from cluster_metadata_judge import Rejected, check


BINARY = os.environ.get("AF_CLUSTER_TEST_BINARY")


class ClusterMetadata(unittest.TestCase):
    def assert_verdict(self, history, verdict, reason):
        with tempfile.TemporaryDirectory() as temporary:
            capture = Path(temporary) / "history.json"
            capture.write_text(json.dumps(history), encoding="utf-8")
            judge = Path(__file__).with_name("cluster_metadata_judge.py")
            result = subprocess.run([sys.executable, "-IB", judge, capture], capture_output=True,
                                    check=False, timeout=20)
        self.assertEqual(result.returncode, 1, result.stderr.decode())
        reply = json.loads(result.stdout)
        self.assertEqual(reply["verdict"], verdict)
        self.assertIn(reason, reply["reason"])

    def trial(self, case, replay=False):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            curl = root / "curl"
            shutil.copyfile(Path(__file__).with_name("cluster_metadata_fixture.py"), curl)
            curl.chmod(0o700)
            voters = {
                name: {"member_id": str(index), "endpoint": f"https://voter-{name}.invalid:2379",
                       "peer_endpoint": f"https://voter-{name}.invalid:2380",
                       "physical_host": f"host-{name}", "failure_domain": f"domain-{name}",
                       "storage_ref": f"disk-{name}"}
                for index, name in enumerate("abc", 11)
            }
            for name in ["ca", "certificate", "private_key"]:
                (root / name).touch()
            profile = {"schema": "af/cluster-profile@1", "etcd_version": "3.7.4", "cluster_id": "123",
                       "generation": "g1", "namespace": "offline-test", "slots": 1, "budget": 10,
                       "tls": {name: str(root / name) for name in ["ca", "certificate", "private_key"]},
                       "recovery_ref": "fixture-recovery", "voters": voters}
            curl.with_suffix(".json").write_text(json.dumps({
                "voters": voters, "cluster_id": "123", "term": 1, "leader": "a", "revision": 1,
                "compact": 0, "rows": {},
            }), encoding="utf-8")
            config = root / "config" / "af" / "clusters"
            config.mkdir(parents=True)
            (config / "trial.json").write_text(json.dumps(profile), encoding="utf-8")
            with patch.dict(os.environ, {"PATH": f"{root}{os.pathsep}{os.environ['PATH']}"}):
                trial = Trial(Path(BINARY).resolve(), "trial", root / "run", root / "config", curl)
                self.assertEqual(trial.call("status", "--context", "trial")["outcome"]["error"], "not_attached")
                history = trial.run(case, replay)
                self.assertEqual(check(history)["case"], case)
                again = trial.call("init", "--infra", "trial", "--apply", trial.plan["plan_id"])
                self.assertIs(again["outcome"]["value"]["created"], False)
                stale_plan = trial.call("init", "--infra", "trial", "--apply", "sha256:changed")
                self.assertEqual(stale_plan["outcome"]["error"], "invalid_plan")
                return history

    def test_native_cases_and_negative_controls(self):
        if not BINARY:
            self.fail("set AF_CLUSTER_TEST_BINARY to the built native AF binary")
        for case, replay in [("race", False), ("leader", False), ("watch", False), ("outage", False),
                             ("reply-loss", False), ("reply-loss", True)]:
            with self.subTest(case=case, replay=replay):
                history = self.trial(case, replay)
                stale = copy.deepcopy(history)
                stale["cold"]["c"]["outcome"]["value"]["header"]["revision"] = "1"
                with self.assertRaisesRegex(Rejected, "predates"):
                    check(stale)
                duplicate = copy.deepcopy(history)
                pending = duplicate["cold"]["c"]["outcome"]["value"]["pending"]
                pending.append(pending[0])
                with self.assertRaisesRegex(Rejected, "extra or missing"):
                    check(duplicate)
                missing_endpoint = copy.deepcopy(history)
                del missing_endpoint["cold"]["c"]
                self.assert_verdict(missing_endpoint, "incomplete", "missing cold endpoint readback")
                del stale["cold"]["b"]
                self.assert_verdict(stale, "rejected", "predates")
                if case == "outage":
                    # The outage judge must allow the retry to reconcile an earlier commit.
                    replayed = copy.deepcopy(history)
                    replayed["retry"]["outcome"]["value"]["replayed"] = True
                    self.assertEqual(check(replayed)["case"], "outage")
                    restarted_during_requests = copy.deepcopy(history)
                    restarted_during_requests["samples"][-1]["voters"]["b"]["activation"] = "restarted"
                    self.assert_verdict(restarted_during_requests, "rejected", "state changed")
                    reused_guest_witness = copy.deepcopy(history)
                    voters = reused_guest_witness["samples"][-1]["voters"]
                    voters["c"]["boot_id"] = voters["b"]["boot_id"]
                    self.assert_verdict(reused_guest_witness, "rejected", "reused guest boot")
                    missing_final_witness = copy.deepcopy(history)
                    missing_final_witness["samples"].pop()
                    self.assert_verdict(missing_final_witness, "incomplete",
                                        "missing service-state witness after_outage_requests")
                    double_debit = copy.deepcopy(missing_final_witness)
                    double_debit["cold"]["c"]["outcome"]["value"]["capacity"]["value"]["slots"] = -1
                    self.assert_verdict(double_debit, "rejected", "double capacity debit")
                    wrong_retry = copy.deepcopy(missing_final_witness)
                    wrong_retry["retry"]["outcome"]["value"]["operation"]["id"] = "another-claim"
                    self.assert_verdict(wrong_retry, "rejected", "grant has wrong operation")
                    del missing_final_witness["cold"]["b"]
                    self.assert_verdict(
                        missing_final_witness, "incomplete",
                        "missing service-state witness after_outage_requests; missing cold endpoint readback",
                    )
                if case == "leader":
                    stale_term = copy.deepcopy(history)
                    del stale_term["cold"]["b"]
                    elected = stale_term["after"]["outcome"]["value"]["header"]
                    stale_term["cold"]["c"]["outcome"]["value"]["header"]["raft_term"] = str(
                        int(elected["raft_term"]) - 1
                    )
                    self.assert_verdict(stale_term, "rejected", "cold read predates new leader")
                if case == "race":
                    wrong_member = copy.deepcopy(history)
                    wrong_member["status"]["outcome"]["value"]["readback"]["header"]["member_id"] = "0"
                    with self.assertRaisesRegex(Rejected, "wrong member"):
                        check(wrong_member)
                if case == "watch":
                    no_endpoints = copy.deepcopy(history)
                    no_endpoints["cold"].clear()
                    self.assert_verdict(no_endpoints, "incomplete", "missing cold endpoint readback")
                    wrong_rebuild = copy.deepcopy(history)
                    del wrong_rebuild["cold"]["b"]
                    rebuilt = wrong_rebuild["rebuild"]["outcome"]["value"]["readback"]
                    rebuilt["pending"][0]["value"]["assignment"] = "another-task"
                    self.assert_verdict(wrong_rebuild, "rejected", "wrong durable dispatch")
                    wrong_rebuild["cold"].clear()
                    self.assert_verdict(wrong_rebuild, "rejected", "wrong durable dispatch")
                    history["rebuild"]["outcome"]["value"]["wake"] = "idle"
                    with self.assertRaisesRegex(Rejected, "compaction cancellation"):
                        check(history)

    def test_standalone_without_config(self):
        if not BINARY:
            self.fail("set AF_CLUSTER_TEST_BINARY to the built native AF binary")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env = {**os.environ, "HOME": temporary, "XDG_CONFIG_HOME": str(root / "absent"),
                   "XDG_STATE_HOME": str(root / "state"), "XDG_CACHE_HOME": str(root / "cache"),
                   "XDG_DATA_HOME": str(root / "data"), "AF_DISPATCHED_FROM": "cluster-fixture",
                   "AF_TEST_WAKE_ACCOUNT_HOME": temporary}
            result = subprocess.run([BINARY, "task", "list", "--state", str(root / "store"), "--json"],
                                    cwd=root, env=env, capture_output=True, check=False, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr.decode())
            self.assertFalse((root / "absent").exists())


if __name__ == "__main__":
    unittest.main()
