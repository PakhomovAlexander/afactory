"""Check that the native artifact trial judge rejects planted false successes."""

import base64
import copy
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_receipts as receipts  # noqa: E402
from cluster_artifacts import FIXTURE, Trial, refused, success  # noqa: E402


BINARY = os.environ.get("AF_CLUSTER_TEST_BINARY")
PLACEMENT_DOMAIN = "af.cluster-artifact.placement.v1"


def sign(private, domain, message):
    signed = subprocess.run(["ssh-keygen", "-Y", "sign", "-n", domain, "-f", private, "-"],
                            input=message, timeout=5, check=True, capture_output=True)
    return base64.b64encode(signed.stdout).decode("ascii")


def generate_key(path):
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path],
                   check=True, timeout=5)
    return " ".join(path.with_suffix(".pub").read_text(encoding="utf-8").split()[:2])


def replica_wire(root, args):
    """SSH substitute for client testing. Physical placement and fsync are live lab evidence."""
    assert args[-3] == "--" and args[-1] == "af-artifact-v1"
    assert "StrictHostKeyChecking=yes" in args and "IdentitiesOnly=yes" in args
    node = args[-2].split(".")[0]
    volume = root / node
    if (volume / "offline").exists():
        return 255
    placement = json.loads((volume / "placement.json").read_text(encoding="utf-8"))
    request = json.loads(sys.stdin.buffer.readline())
    kind = request["op"]
    if kind == "probe":
        print(json.dumps(placement))
        return 0
    obj = request["object"]
    raw = volume / obj["version"]
    if kind == "store":
        data = sys.stdin.buffer.read()
        assert (receipts.content_id(data), len(data)) == (obj["content_id"], obj["length"])
        raw.write_bytes(data)
        print(json.dumps(sign(volume / "signing", receipts.SIGNING_DOMAIN,
                              receipts.signed_bytes(obj, placement))))
    elif kind == "fetch":
        assert request["pin"]["lease"] and 0 <= request["pin"]["slot"] < 8
        if not raw.is_file():
            return 65
        sys.stdout.buffer.write(raw.read_bytes())
    else:
        raise ValueError(kind)
    return 0


def offline_trial(root):
    curl = root / "curl"
    shutil.copyfile(Path(__file__).with_name("cluster_metadata_fixture.py"), curl)
    curl.chmod(0o700)
    ssh = root / "ssh"
    program = [sys.executable, "-IB", str(Path(__file__).resolve()), "--replica-wire", str(root)]
    ssh.write_text(f'#!/bin/sh\nexec {shlex.join(program)} "$@"\n', encoding="utf-8")
    ssh.chmod(0o700)
    voters = {
        node: {"member_id": str(index), "endpoint": f"https://{node}.invalid:2379",
               "peer_endpoint": f"https://{node}.invalid:2380", "physical_host": node,
               "failure_domain": node, "storage_ref": f"disk-{node}"}
        for index, node in enumerate("adc", 11)
    }
    for name in ("ca", "certificate", "private_key", "access"):
        (root / name).touch(mode=0o600)
    profile = {"schema": "af/cluster-profile@1", "etcd_version": "3.7.4", "cluster_id": "123",
               "generation": "g1", "namespace": "work-build", "slots": 10, "budget": 10,
               "tls": {name: str(root / name) for name in ("ca", "certificate", "private_key")},
               "recovery_ref": "fixture", "voters": voters}
    state = curl.with_suffix(".json")
    state.write_text(json.dumps({"cluster_id": "123", "voters": voters, "rows": {},
                                 "term": 1, "leader": "a", "revision": 1}), encoding="utf-8")
    authority = generate_key(root / "authority")
    replicas = {}
    for node in voters:
        volume = root / node
        volume.mkdir()
        placement = {"replica": node, "incarnation": "first", "host": node, "domain": node,
                     "provider_disk": f"local-lvm:{node}", "backing_uuid": f"independent-{node}",
                     "guest_device": "/dev/disk/by-path/cloned-guest-part1"}
        (volume / "placement.json").write_text(json.dumps(placement), encoding="utf-8")
        host_key = generate_key(volume / "host")
        signing_key = generate_key(volume / "signing")
        message = json.dumps([PLACEMENT_DOMAIN, "123", "g1", "work-build", f"{node}.invalid",
                              22, "artifact", host_key, signing_key, placement],
                             separators=(",", ":")).encode("utf-8")
        replicas[node] = {"host": f"{node}.invalid", "port": 22, "user": "artifact",
                          "host_key": host_key, "signing_key": signing_key, "placement": placement,
                          "placement_proof": sign(root / "authority", PLACEMENT_DOMAIN, message)}
    config = root / "config"
    profiles = config / "af" / "clusters"
    profiles.mkdir(parents=True)
    for suffix, value in {
        "": profile,
        ".replicas": {"schema": "af/cluster-artifact-topology@1", "authority_key": authority,
                      "replicas": replicas},
        ".artifact-grants": {"schema": "af/cluster-artifact-grants@1",
                             "read_key": str(root / "access"), "write_key": str(root / "access")},
    }.items():
        (profiles / f"lab{suffix}.json").write_text(json.dumps(value), encoding="utf-8")
    return Trial(SimpleNamespace(binary=Path(BINARY).resolve(), config=config, context="lab"), root)


class ReceiptJudge(unittest.TestCase):
    def setUp(self):
        self.payload = b"native artifact bytes"
        self.record = {
            "schema": "af/cluster-artifact-version@1",
            "object": {
                "cluster": "1", "generation": "gen", "namespace": "project",
                "version": "v1", "content_id": receipts.content_id(self.payload),
                "length": len(self.payload),
            },
            "state": {"kind": "committed", "receipts": {"a": "AAAA", "d": "BBBB"}},
        }
        self.topology = {"replicas": {
            node: {"placement": {
                "replica": node, "host": node, "domain": node, "incarnation": "first",
                "provider_disk": f"local-lvm:{node}", "backing_uuid": f"provider-lv-{node}",
                "guest_device": "/dev/disk/by-path/scsi-drive-scsi0-part1",
            }, "signing_key": f"independent-key-{node}"}
            for node in ("a", "d", "c")
        }}

    def test_clone_of_guest_path_does_not_imply_shared_provider_disk(self):
        with patch.object(receipts, "verify_signature") as verifier:
            receipts.verify(self.record, self.topology, self.payload, "v1")
        self.assertEqual(verifier.call_count, 2)

    def test_distinct_endpoint_or_key_do_not_make_one_host_two_domains(self):
        for field in ("host", "domain", "backing_uuid"):
            with self.subTest(field=field):
                topology = copy.deepcopy(self.topology)
                replicas = topology["replicas"]
                replicas["d"]["placement"][field] = replicas["a"]["placement"][field]
                with patch.object(receipts, "verify_signature"):
                    with self.assertRaisesRegex(ValueError, "aliased physical placement"):
                        receipts.verify(self.record, topology, self.payload, "v1")

    def test_catalog_and_raw_sha256_are_insufficient_evidence(self):
        with self.assertRaisesRegex(ValueError, "raw bytes"):
            receipts.verify(self.record, self.topology, b"", "v1")
        self.record["object"]["content_id"] = "sha256:" + hashlib.sha256(self.payload).hexdigest()
        with self.assertRaisesRegex(ValueError, "raw bytes"):
            receipts.verify(self.record, self.topology, self.payload, "v1")

    def test_signature_binds_generation_version_and_volume(self):
        obj = self.record["object"]
        placement = self.topology["replicas"]["a"]["placement"]
        signed = receipts.signed_bytes(obj, placement)
        for key in ("generation", "namespace", "version"):
            changed = {**obj, key: "other"}
            self.assertNotEqual(signed, receipts.signed_bytes(changed, placement))
        self.assertNotEqual(signed, receipts.signed_bytes(obj, {**placement, "backing_uuid": "other"}))

    def test_independent_verifier_rejects_a_replayed_signature_for_a_new_version(self):
        obj = self.record["object"]
        placement = self.topology["replicas"]["a"]["placement"]
        message = receipts.signed_bytes(obj, placement)
        with tempfile.TemporaryDirectory() as directory:
            private = Path(directory) / "replica"
            public = generate_key(private)
            encoded = sign(private, receipts.SIGNING_DOMAIN, message)
        receipts.verify_signature(public, encoded, message)
        with self.assertRaisesRegex(ValueError, "signature verification failed"):
            receipts.verify_signature(public, encoded, receipts.signed_bytes({**obj, "version": "v2"}, placement))


class TrialJudge(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        plan = {"backend": "native-filesystem+etcd", "profile": {
            "cluster_id": "1", "generation": "gen", "namespace": "project",
        }}
        with patch.object(Trial, "call", return_value={"outcome": {"ok": True, "value": plan}}):
            self.trial = Trial(SimpleNamespace(context="lab"), root)

    def test_plan_task_can_edit_a_copy_of_a_read_only_fixture(self):
        fixture = self.trial.root / "read-only-fixture"
        shutil.copytree(FIXTURE, fixture)
        worker = Path(".af/task-packages/fixture/implementer/worker.py")
        for path in [fixture, *fixture.rglob("*")]:
            if path.is_dir():
                path.chmod(0o555)
                self.addCleanup(path.chmod, 0o700)
            else:
                path.chmod(0o555 if path == fixture / worker else 0o444)

        def invoke(*args, **kwargs):
            stdout = {"catalog": "sha256:fixture", "task": '{"plan_id": "fixture-plan"}'}
            return subprocess.CompletedProcess(args, 0, stdout.get(args[0], ""), "")

        original_ticket = (fixture / "ticket.json").read_bytes()
        with patch("cluster_artifacts.FIXTURE", fixture), patch.object(self.trial, "invoke", invoke):
            for kind in ("work", "gate"):
                with self.subTest(kind=kind):
                    claim, _ = self.trial.admission_requests(kind, "readonly")
                    self.trial.plan_task(kind, "v1", claim)
                    repo = self.trial.root / f"task-{kind}-readonly" / "repo"
                    ticket = json.loads((repo / "ticket.json").read_bytes())
                    self.assertEqual(ticket["task_id"], f"artifact-{kind}-readonly")
                    self.assertTrue((repo / ".af/cluster-task-inputs.json").is_file())
                    self.assertEqual((repo / worker).stat().st_mode & 0o700, 0o700)
        self.assertEqual((fixture / "ticket.json").read_bytes(), original_ticket)
        self.assertEqual((fixture / "ticket.json").stat().st_mode & 0o777, 0o444)
        self.assertEqual((fixture / ".af").stat().st_mode & 0o777, 0o555)

    def test_cold_download_requires_the_exact_object_and_bytes(self):
        obj = self.trial.expected_object("v1")

        def fetch(_, version, path):
            self.assertEqual(version, "v1")
            Path(path).write_bytes(self.trial.payload)
            return {"outcome": {"ok": True, "value": {"object": obj}}}

        with patch.object(self.trial, "artifact", side_effect=fetch):
            self.trial.fetch("v1", "valid")
            obj["namespace"] = "foreign"
            with self.assertRaisesRegex(ValueError, "identity disagrees"):
                self.trial.fetch("v1", "wrong-namespace")

    def test_lost_committed_reply_requires_a_replay_receipt(self):
        self.trial.plan["topology"] = {}
        value = {"record": {"object": self.trial.expected_object("v1")}}
        reply = {"outcome": {"ok": True, "value": value}}
        with patch.object(self.trial, "artifact", return_value=reply), patch.object(receipts, "verify"):
            with self.assertRaisesRegex(ValueError, "exact replay"):
                self.trial.publish("v1", replayed=True)
            value["replayed"] = True
            self.assertEqual(self.trial.publish("v1", replayed=True), value["record"])


@unittest.skipUnless(BINARY, "set AF_CLUSTER_TEST_BINARY for the native wire fixture")
class NativeAdmission(unittest.TestCase):
    def test_work_and_gate_require_verified_bytes_and_fence_the_dispatch(self):
        scratch_base = os.environ.get("AF_CHECK_SCRATCH") or os.environ.get("TMPDIR")
        if not scratch_base:
            # Native Work and Gate enforce the real disk floor. A host's system temp
            # volume can be a small tmpfs even when the checkout volume has room.
            scratch_base = Path(__file__).resolve().parents[2] / ".scratch"
            scratch_base.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch_base) as scratch:
            root = Path(scratch).resolve()
            with patch.dict(os.environ, {
                "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
                "AF_TEST_WAKE_ACCOUNT_HOME": str(root),
            }):
                trial = offline_trial(root)
                self.exercise(trial)

    def exercise(self, trial):
        root = trial.root
        success(trial.call("init", "--infra", "lab", "--apply", trial.plan["plan_id"]))
        epoch = trial.request("start-worker", "advance_epoch", expected_epoch=0)
        success(trial.metadata("apply", "--request", str(epoch)))
        version = "artifact"
        record = trial.publish(version)
        plain, _ = trial.admission_requests("work", "unbound")
        refused(trial.metadata("apply", "--request", str(plain)), "unauthorized")
        self.assertIsNone(success(trial.metadata("snapshot", "--operation", plain.stem))["receipt"])
        trial.admit_pair(version, "healthy")
        state = root / "curl.json"
        data = json.loads(state.read_text(encoding="utf-8"))
        data["isolated"] = "a"
        state.write_text(json.dumps(data), encoding="utf-8")
        (root / "a" / "offline").touch()
        trial.admit_pair(version, "without-a")
        (root / "a" / "offline").unlink()
        data = json.loads(state.read_text(encoding="utf-8"))
        del data["isolated"]
        state.write_text(json.dumps(data), encoding="utf-8")

        pending = {}
        trial.publish("replacement")
        for kind in ("work", "gate"):
            claim, ack = trial.admission_requests(kind, "pending")
            trial.plan_task(kind, version, claim)
            destination = root / f"wrong-{kind}.bin"
            wrong_kind = "gate" if kind == "work" else "work"
            refused(trial.claim(wrong_kind, version, claim, destination), "unauthorized")
            refused(trial.claim(kind, "replacement", claim, destination), "unauthorized")
            refused(trial.claim(kind, version, ack, destination), "unauthorized")
            trial.admit(kind, version, claim)
            trial.admit(kind, version, claim, replayed=True)
            refused(trial.metadata("apply", "--request", str(claim)), "retry_mismatch")
            refused(trial.metadata("apply", "--request", str(ack)), "unauthorized")
            pending[kind] = ack

        bypass = trial.invoke("cluster", "artifacts", "--context", "lab",
                              "run-gate", version, "--", "/bin/true")
        self.assertNotEqual(bypass.returncode, 0)
        volumes = [root / node / version for node in trial.plan["topology"]["replicas"]]
        for wrong_bytes in (None, b"x" * len(trial.payload), trial.payload[:-1]):
            for raw in volumes:
                if wrong_bytes is None:
                    raw.unlink()
                else:
                    raw.write_bytes(wrong_bytes)
            status = success(trial.call("status", "--context", "lab"))
            self.assertIn(record, [row["record"] for row in status["versions"]])
            for kind, ack in pending.items():
                trial.no_execution(kind, version, ack, "unreadable_bytes")
        for raw in volumes:
            raw.write_bytes(trial.payload)

        # Expire the read lease immediately before the acknowledgement compare.
        data = json.loads(state.read_text(encoding="utf-8"))
        data["expire_read_pin"] = True
        state.write_text(json.dumps(data), encoding="utf-8")
        trial.no_execution("work", version, pending["work"], "not_attached")
        for kind, ack in pending.items():
            first = trial.execute(kind, version, ack)
            replayed = trial.execute(kind, version, ack, replayed=True)
            self.assertEqual(first["attempts"], replayed["attempts"])

        claim, ack = trial.admission_requests("gate", "failed")
        trial.plan_task("gate", version, claim, gate_fails=True)
        trial.admit("gate", version, claim)
        trial.execute("gate", version, ack, gate_fails=True)

        claim, ack = trial.admission_requests("work", "lost-reply")
        trial.plan_task("work", version, claim)
        data = json.loads(state.read_text(encoding="utf-8"))
        data["drop"] = {"operation": claim.stem, "commit": True}
        state.write_text(json.dumps(data), encoding="utf-8")
        destination = root / "lost-reply.bin"
        refused(trial.claim("work", version, claim, destination), "ambiguous")
        self.assertFalse(destination.exists())
        data = json.loads(state.read_text(encoding="utf-8"))
        del data["drop"]
        witnessed = data.pop("fault")
        state.write_text(json.dumps(data), encoding="utf-8")
        self.assertTrue(witnessed["forwarded"])
        trial.admit("work", version, claim, replayed=True)
        receipt = success(trial.metadata("snapshot", "--operation", claim.stem))["receipt"]
        self.assertEqual(receipt["create_revision"], witnessed["revision"])

        ack_claim, lost_ack = trial.admission_requests("gate", "lost-ack")
        trial.plan_task("gate", version, ack_claim)
        trial.admit("gate", version, ack_claim)
        data = json.loads(state.read_text(encoding="utf-8"))
        data["drop"] = {"operation": lost_ack.stem, "commit": True}
        state.write_text(json.dumps(data), encoding="utf-8")
        trial.execute("gate", version, lost_ack, error="ambiguous")
        data = json.loads(state.read_text(encoding="utf-8"))
        del data["drop"]
        witnessed = data.pop("fault")
        state.write_text(json.dumps(data), encoding="utf-8")
        self.assertTrue(witnessed["forwarded"])
        first = trial.execute("gate", version, lost_ack)
        replayed = trial.execute("gate", version, lost_ack, replayed=True)
        self.assertEqual(first["attempts"], replayed["attempts"])
        receipt = success(trial.metadata("snapshot", "--operation", lost_ack.stem))["receipt"]
        self.assertEqual(receipt["create_revision"], witnessed["revision"])

        # Stop the Task writer after acknowledgement, before native Attempt start.
        crash_claim, crash_ack = trial.admission_requests("work", "writer-crash")
        trial.plan_task("work", version, crash_claim)
        trial.admit("work", version, crash_claim)
        task, _, selectors, plan, witness = trial.tasks["work-writer-crash"]
        barrier_root = root / "barriers"
        barrier = barrier_root / "cluster-input-acknowledged-1"
        barrier.mkdir(parents=True)

        def kill_after_ack(child):
            until = time.monotonic() + 40
            while not (barrier / "ready").is_file():
                if child.poll() is not None or time.monotonic() > until:
                    raise ValueError("Task exited or never reached the post-acknowledgement barrier")
                time.sleep(0.02)
            child.kill()

        with patch.dict(os.environ, {
            "AF_TEST_WAIT_OBSERVATION_BARRIER": str(barrier_root),
            "AF_TEST_TASK_LEASE_MS": "6000",
        }):
            crashed = trial.invoke("task", "run", task, "--confirm-plan", plan, "--json",
                                   *selectors, on_start=kill_after_ack)
        self.assertEqual(crashed.returncode, -9)
        self.assertFalse(witness.exists())
        snapshot = success(trial.metadata("snapshot", "--operation", crash_ack.stem))
        self.assertEqual(snapshot["receipt"]["value"], json.loads(crash_ack.read_text()))
        first = trial.execute("work", version, crash_ack)
        replayed = trial.execute("work", version, crash_ack, replayed=True)
        self.assertEqual(first["attempts"], replayed["attempts"])

        # Lose the committed reference after replay validation reads it, before the compare.
        data = json.loads(state.read_text(encoding="utf-8"))
        data["retire_on_replay"] = {"operation": claim.stem, "version": version}
        state.write_text(json.dumps(data), encoding="utf-8")
        blocked = root / "retired-replay.bin"
        refused(trial.claim("work", version, claim, blocked), "not_attached")
        self.assertFalse(blocked.exists())
        self.assertNotIn("retire_on_replay", json.loads(state.read_text(encoding="utf-8")))


if __name__ == "__main__":
    if len(sys.argv) >= 3 and sys.argv[1] == "--replica-wire":
        raise SystemExit(replica_wire(Path(sys.argv[2]), sys.argv[3:]))
    unittest.main()
