"""Check that the native artifact trial judge rejects planted false successes."""

import argparse
import atexit
import base64
import copy
from contextlib import contextmanager
import fcntl
from functools import cache
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_receipts as receipts  # noqa: E402
from cluster_artifact_ssh_fixture import sign  # noqa: E402
from cluster_artifacts import FIXTURE, NODES, Trial, copy_task_fixture, install_curl_fixture, refused, success  # noqa: E402


BINARY = os.environ.get("AF_CLUSTER_TEST_BINARY")
PLACEMENT_DOMAIN = "af.cluster-artifact.placement.v1"


def generate_key(path):
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", path],
                   check=True, timeout=5)
    return " ".join(path.with_suffix(".pub").read_text(encoding="utf-8").split()[:2])


@cache
def replica_template():
    # Signed placement is independent of the trial root and budget. Keep every mutable
    # replica file private to its trial and leave the template untouched after generation.
    directory = tempfile.TemporaryDirectory(prefix="af-artifact-ssh-template-")
    root = Path(directory.name)
    authority = generate_key(root / "authority")
    replicas = {}
    for node in "adc":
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
    topology = {"schema": "af/cluster-artifact-topology@1", "authority_key": authority,
                "replicas": replicas}
    (root / "lab.replicas.json").write_text(json.dumps(topology), encoding="utf-8")
    atexit.register(directory.cleanup)
    return root


def install_ssh_fixture(root):
    ssh = root / "ssh"
    fixture = Path(__file__).resolve().with_name("cluster_artifact_ssh_fixture.py")
    program = [sys.executable, "-IBS", str(fixture), str(root)]
    ssh.write_text(f'#!/bin/sh\nexec {shlex.join(program)} "$@"\n', encoding="utf-8")
    ssh.chmod(0o700)
    return ssh


def offline_trial(root, *, budget=10):
    curl = root / "curl"
    install_curl_fixture(curl)
    install_ssh_fixture(root)
    voters = {
        node: {"member_id": str(index), "endpoint": f"https://{node}.invalid:2379",
               "peer_endpoint": f"https://{node}.invalid:2380", "physical_host": node,
               "failure_domain": node, "storage_ref": f"disk-{node}"}
        for index, node in enumerate("adc", 11)
    }
    for name in ("ca", "certificate", "private_key", "access"):
        (root / name).touch(mode=0o600)
    profile = {"schema": "af/cluster-profile@2", "etcd_version": "3.7.4", "cluster_id": "123",
               "generation": "g1", "namespace": "work-build", "slots": 10, "budget": budget,
               "tls": {name: str(root / name) for name in ("ca", "certificate", "private_key")},
               "recovery_ref": "fixture", "voters": voters}
    state = curl.with_suffix(".json")
    state.write_text(json.dumps({"cluster_id": "123", "voters": voters, "rows": {},
                                 "term": 1, "leader": "a", "revision": 1}), encoding="utf-8")
    template = replica_template()
    for node in voters:
        shutil.copytree(template / node, root / node)
    config = root / "config"
    profiles = config / "af" / "clusters"
    profiles.mkdir(parents=True)
    for suffix, value in {
        "": profile,
        ".artifact-grants": {"schema": "af/cluster-artifact-grants@1",
                             "read_key": str(root / "access"), "write_key": str(root / "access")},
    }.items():
        (profiles / f"lab{suffix}.json").write_text(json.dumps(value), encoding="utf-8")
    shutil.copyfile(template / "lab.replicas.json", profiles / "lab.replicas.json")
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

    def test_standalone_ssh_requires_pinned_transport(self):
        root = self.trial.root
        ssh = install_ssh_fixture(root)
        template = replica_template()
        shutil.copytree(template / "a", root / "a")
        topology = json.loads((template / "lab.replicas.json").read_text(encoding="utf-8"))
        host_key = topology["replicas"]["a"]["host_key"]
        known_hosts = root / "known hosts"
        known_hosts.write_text(f"af-artifact-target {host_key}\n", encoding="utf-8")
        args = [ssh, "-F", "/dev/null", "-o", "StrictHostKeyChecking=yes",
                "-o", "IdentitiesOnly=yes", "-o", "GlobalKnownHostsFile=/dev/null",
                "-o", "HostKeyAlias=af-artifact-target",
                "-o", f'UserKnownHostsFile="{known_hosts}"', "--", "a.invalid", "af-artifact-v1"]
        payload = '{"op":"probe"}\n'

        def probe(command):
            return subprocess.run(command, input=payload, text=True, capture_output=True,
                                  check=False, timeout=5)

        accepted = probe(args)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout), topology["replicas"]["a"]["placement"])
        unpinned = args.copy()
        unpinned[4] = "StrictHostKeyChecking=no"
        for command in (unpinned, args):
            if command is args:
                wrong_key = topology["replicas"]["d"]["host_key"]
                known_hosts.write_text(f"af-artifact-target {wrong_key}\n", encoding="utf-8")
            refused = probe(command)
            self.assertNotEqual(refused.returncode, 0)
            self.assertEqual(refused.stdout, "")

    def test_offline_trials_copy_one_signed_template(self):
        first, second = (self.trial.root / name for name in ("first", "second"))
        with (patch.object(sys.modules[__name__], "BINARY", sys.executable),
              patch.object(Trial, "call", return_value={
                  "outcome": {"ok": True, "value": self.trial.plan},
              })):
            for root in (first, second):
                root.mkdir(mode=0o700)
                offline_trial(root)
        topology = "config/af/clusters/lab.replicas.json"
        self.assertEqual((first / topology).read_bytes(), (second / topology).read_bytes())
        for node in "adc":
            key = Path(node) / "signing"
            original = (first / key).read_bytes()
            self.assertEqual(original, (second / key).read_bytes())
            (first / key).write_bytes(b"private trial mutation")
            self.assertEqual(original, (second / key).read_bytes())
            self.assertEqual(original, (replica_template() / key).read_bytes())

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
class NativeScenario(unittest.TestCase):
    def test_cold_controller_recovers_exact_child_and_decision(self):
        self.scenario_trial(cancel=False)

    def test_parent_cancel_fences_an_inflight_worker(self):
        self.scenario_trial(cancel=True)

    def scenario_trial(self, *, cancel):
        scratch = (os.environ.get("AF_DURABILITY_SCRATCH") or os.environ.get("AF_CHECK_SCRATCH")
                   or os.environ.get("TMPDIR"))
        with tempfile.TemporaryDirectory(dir=scratch) as directory:
            root = Path(directory).resolve()
            keep = ("PATH", "LANG", "LC_ALL", "AF_CLUSTER_SCENARIO_EVIDENCE")
            env = {key: os.environ[key] for key in keep if key in os.environ}
            env.update(PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                       AF_TEST_WAKE_ACCOUNT_HOME=str(root))
            with patch.dict(os.environ, env, clear=True):
                self.check_scenario(offline_trial(root, budget=1500), cancel)

    def check_scenario(self, trial, cancel):
        root = trial.root
        repo = root / "repo"
        copy_task_fixture(repo)
        ticket = repo / "ticket.json"
        definition = json.loads(ticket.read_bytes())
        task = definition["task_id"]
        definition["limits"]["wall_ms"] = 240_000
        if cancel:
            definition["limits"]["verification"]["wall_ms"] = 20_000
            catalog = repo / ".af/task-catalog.toml"
            catalog_text = catalog.read_text(encoding="utf-8")
            package = tomllib.loads(catalog_text)["packages"]["fixture/evaluator"]
            evaluator = repo / package["path"]
            script = evaluator / "worker.py"
            original = script.read_text(encoding="utf-8")
            (evaluator / "inflight_evaluator.py").write_text(
                original.replace("request=json.load(sys.stdin)",
                                 "request=json.load(sys.stdin); import time; time.sleep(3)"),
                encoding="utf-8",
            )
            worker = evaluator / "worker.toml"
            settings = worker.read_text(encoding="utf-8")
            worker.write_text(settings.replace("@package/worker.py", "@package/inflight_evaluator.py")
                              .replace("wall_ms = 5000", "wall_ms = 15000"), encoding="utf-8")
            digest = trial.require(trial.invoke("catalog", "digest", str(evaluator))).strip()
            catalog.write_text(catalog_text.replace(package["digest"], digest), encoding="utf-8")
        ticket.write_text(json.dumps(definition), encoding="utf-8")
        trial.commit_task_fixture(repo)
        success(trial.call("init", "--infra", "lab", "--apply", trial.plan["plan_id"]))

        def read(*args, **options):
            return json.loads(trial.require(trial.invoke(*args, "--json", **options)))

        native = root / "native"
        plan = read("task", "plan", "--file", str(ticket), "--context", "lab",
                    "--repo", str(repo), "--state", str(native))
        scenario = root / "scenario.json"
        policy = root / "policy.json"
        inputs = root / "inputs.json"
        authority = {"task_plans": [plan["plan_id"]], "task_templates": [],
                     "grants": [], "decision_owners": []}
        limits = {"max_tokens": definition["limits"]["tokens"], "max_wall_ms": 240_000,
                  "max_dispatches": 2}
        target = {"repo": str(repo), "state": str(native), "task_id": task,
                  "plan_id": plan["plan_id"], "revision_id": plan["revision_id"],
                  "max_tokens": definition["limits"]["tokens"]}
        bundle = {"schema": "af/scenario-bundle@12", "root": "main", "definitions": {
            "main": {"schema": "af/scenario@12", "admission": None,
                     "inputs": {}, "outputs": {"result": "task"},
                     "steps": [{"id": "work", "operation": {"kind": "task", "target": target},
                                "inputs": {}, "outputs": {"result": "task"}, "when": None,
                                "timeout_ms": limits["max_wall_ms"], "max_attempts": 1,
                                "on_timeout": "fail"}],
                     "result": {"result": {"source": "step", "step": "work", "port": "result"}},
                     "completion": [{"source": "literal",
                                     "value": {"type": "boolean", "value": True}}],
                     "authority": authority, "limits": limits}}}
        scenario.write_text(json.dumps(bundle), encoding="utf-8")
        policy.write_text(json.dumps({"schema": "af/scenario-policy@8", "adapters": {},
                                      "task_plans": authority["task_plans"],
                                      "task_templates": [], "file_roots": [],
                                      "decision_keys": {}}), encoding="utf-8")
        policy.chmod(0o600)
        inputs.write_text("{}", encoding="utf-8")
        pin_args = ("--file", str(scenario), "--authority", str(policy))
        pin = read("scenario", "validate", *pin_args)["revision"]
        start_args = (*pin_args, "--inputs", str(inputs), "--confirm-pin", pin, "--execute")
        context = ("--context", "lab")
        run = "scenario-trial"
        start = ("scenario", "start", run, *context, *start_args)
        show = ("scenario", "show", run, *context)
        resume = ("scenario", "resume", run, *context)
        stop = ("scenario", "cancel", run, *context, "--reason", "owner stopped fixture")
        state_path = root / "curl.json"

        def journal():
            return json.loads(state_path.read_bytes())

        def row(suffix):
            match, = [value for key, value in journal()["rows"].items() if key.endswith(suffix)]
            return match

        def value(suffix):
            return json.loads(base64.b64decode(row(suffix)["value"]))

        def refused_command(args, diagnostic):
            result = trial.invoke(*args)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(diagnostic, result.stderr)

        def lose_reply(suffix):
            data = journal()
            data["drop"] = {"commit": True, "key_suffix": suffix, "operation": run}
            state_path.write_text(json.dumps(data), encoding="utf-8")
            refused_command(start, "ambiguous")
            data = journal()
            del data["drop"]
            self.assertTrue(data.pop("fault")["forwarded"])
            state_path.write_text(json.dumps(data), encoding="utf-8")

        if cancel:
            waiting = read(*start)
        else:
            lose_reply(f"/scenario-runs/{run}")
            admitted = read(*show)["run"]
            self.assertEqual(admitted["status"], "ready")
            lose_reply(f"/direct-tasks/{task}")
            waiting = read(*show)
            self.assertEqual(waiting["run"]["execution_id"], admitted["execution_id"])
            self.assertEqual(read(*start)["pending"], waiting["pending"])
        binding = waiting["pending"]
        self.assertEqual(waiting["run"]["status"], "waiting")
        self.assertEqual(binding["pin_id"], pin)
        self.assertEqual(binding["plan_id"], plan["plan_id"])
        self.assertEqual(binding["revision_id"], plan["revision_id"])
        self.assertEqual(binding, value(f"/direct-tasks/{task}")["parent"])
        confirmation = row(f"/direct-tasks/{task}")
        self.assertEqual(row(f"/direct-dispatch/{task}")["mod_revision"],
                         confirmation["mod_revision"])

        # The replacement controller cannot open either path pinned by the submitter.
        repo.rename(root / "retired-controller-checkout")
        native.rename(root / "retired-controller-store")

        def worker(machine, *args, **options):
            return trial.invoke("cluster", "worker", "run", task, *context,
                                "--worker", machine, "--epoch", "1", *args,
                                worker_state=root / f"worker-{machine}", **options)

        for name, capability in (("compute", "compute"), ("builder", "build")):
            epoch = trial.request(f"epoch-{name}", "advance_epoch", worker=name, expected_epoch=0)
            success(trial.metadata("apply", "--request", str(epoch)))
            trial.require(trial.invoke("cluster", "worker", "advertise", *context,
                                       "--worker", name, "--epoch", "1",
                                       "--host", name, "--capability", capability))
        trial.require(worker("compute"))
        trial.require(worker("builder"))
        inbox = ("cluster", "inbox", *context)
        decision, = read(*inbox)["decisions"]
        self.assertEqual(decision["id"], task)

        def answer():
            return trial.invoke("cluster", "decision", "answer", decision["id"], *context,
                                "--expected-revision", decision["revision"], "--choice", "accept")

        if not cancel:
            barriers = root / "barriers"
            barrier = barriers / "cluster-scenario-child-wait-1"
            barrier.mkdir(parents=True)

            def kill_controller(child):
                self.wait_for(child, lambda: (barrier / "ready").is_file())
                self.assertEqual(read(*show)["pending"], binding)
                child.kill()

            with patch.dict(os.environ, {"AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers)}):
                crashed = trial.invoke(*resume, on_start=kill_controller)
            self.assertEqual(crashed.returncode, -9, crashed.stderr)
            previous = read(*show)
            recovered = read(*resume)
            self.assertGreater(recovered["controller_epoch"], previous["controller_epoch"])
            self.assertEqual(recovered["pending"], binding)
            self.assertEqual(recovered["run"]["dispatches"], waiting["run"]["dispatches"])
            self.assertEqual(recovered["run"]["task_charges"], waiting["run"]["task_charges"])
            self.assertEqual(read(*inbox)["decisions"], [decision])
        trial.require(answer())

        if cancel:
            dispatch = f"/direct-dispatch/{task}"
            def cancel_with_running_worker(child):
                def worker_pid():
                    processes = subprocess.check_output(["ps", "-Ao", "pid=,ppid=,args="], text=True)
                    rows = [line.strip().split(None, 2) for line in processes.splitlines()
                            if line.strip()]
                    parents = {int(pid): int(parent) for pid, parent, *_ in rows}
                    for pid, _, *command in rows:
                        if not command:
                            continue
                        invocation = command[0].split()
                        if ("python" not in Path(invocation[0]).name.lower() or
                                not invocation[-1].endswith("/inflight_evaluator.py")):
                            continue
                        ancestor = int(pid)
                        while ancestor > 1:
                            ancestor = parents.get(ancestor, 0)
                            if ancestor == child.pid:
                                return int(pid)
                    return None

                unsettled = self.wait_for(child, worker_pid)
                self.assertEqual(value(dispatch)["stage"]["phase"], "finishing")
                os.kill(unsettled, signal.SIGSTOP)
                try:
                    before = row(dispatch)
                    stopped = read(*stop)
                    self.assertEqual(stopped["run"]["status"], "cancelled")
                    receipt = stopped["run"]["cancellation"]["child_requests"]["root/work"]
                    self.assertEqual(receipt["state"], "confirmed")
                    self.assertIn(binding["intent_id"], receipt["evidence"])
                    self.assertEqual(row(dispatch), before)
                finally:
                    os.kill(unsettled, signal.SIGCONT)

            fenced = worker("compute", on_start=cancel_with_running_worker)
            self.assertNotEqual(fenced.returncode, 0, fenced.stdout)
            self.assertIn("scenario_fenced", fenced.stderr)
            stage = value(dispatch)["stage"]
            self.assertEqual(stage["phase"], "finishing")
            self.assertNotIn("completion_package", stage)
            self.assertEqual(read(*show), read(*stop))
            self.assertEqual(read(*resume)["run"]["status"], "cancelled")
            self.assertEqual(read(*inbox), {"schema": "af/cluster-direct-inbox@2",
                                           "decisions": [], "work": []})
            witness = read(*show)
        else:
            trial.require(worker("compute"))
            witness = read(*resume)
            self.assertEqual(witness["run"]["status"], "succeeded")
            self.assertIsNone(witness["pending"])
            self.assertEqual(witness["settled"]["root/work"], binding)
            completion = value(f"/direct-dispatch/{task}")["stage"]["completion"]
            receipt = witness["run"]["frames"]["root"]["outputs"]["result"]["value"]
            self.assertEqual(receipt["task_id"], task)
            self.assertEqual(receipt["result_id"], completion["result_id"])
            self.assertEqual(receipt["result"]["acceptance"], "satisfied")
            destination = root / "completion.json"
            package = completion["package"]
            self.assertEqual(success(trial.artifact("fetch", package["version"], str(destination)))
                             ["object"], package)
            raw = destination.read_bytes()
            self.assertEqual(receipts.content_id(raw), package["content_id"])
            native_completion = json.loads(raw)
            receipt_bytes = base64.b64decode(native_completion["objects"][receipt["result_id"]])
            self.assertEqual(json.loads(receipt_bytes)["payload"], receipt["result"])
            decisions = [event for event in native_completion["events"]
                         if event["type"] == "TaskGateDecided@1"]
            native_decision, = decisions
            self.assertEqual(native_decision["payload"]["receipt_id"], decision["result"])
            charge, = witness["run"]["task_charges"].values()
            self.assertEqual(charge["charged"], receipt["charged_tokens"])
            self.assertFalse(charge["unknown_usage"])
            self.assertEqual(witness, read(*resume))
            self.check_offline(trial, bundle, scenario, pin_args, inputs, state_path)
        self.assertEqual(confirmation, row(f"/direct-tasks/{task}"))
        self.assertEqual(value("/capacity")["budget"], 1500 - limits["max_tokens"])
        evidence = os.environ.get("AF_CLUSTER_SCENARIO_EVIDENCE")
        if evidence:
            (Path(evidence) / f'{witness["run"]["status"]}.json').write_text(
                json.dumps(witness), encoding="utf-8")

    def check_offline(self, trial, bundle, scenario, pin_args, inputs, state_path):
        # A genuinely local run uses no cluster credentials and sends no metadata request.
        definition = bundle["definitions"]["main"]
        definition["steps"][0]["when"] = {"source": "literal",
                                          "value": {"type": "boolean", "value": False}}
        definition["outputs"] = {"ok": "boolean"}
        definition["result"] = {"ok": {"source": "literal",
                                       "value": {"type": "boolean", "value": True}}}
        scenario.write_text(json.dumps(bundle), encoding="utf-8")
        profiles = trial.args.config / "af" / "clusters"
        profiles.rename(profiles.with_name("no-credentials"))
        denied = trial.root / "no-transport"
        denied.mkdir()
        contacted = denied / "contacted"
        for program in ("curl", "ssh"):
            command = denied / program
            command.write_text(f"#!/bin/sh\ntouch {shlex.quote(str(contacted))}\nexit 97\n",
                               encoding="utf-8")
            command.chmod(0o700)
        before = state_path.read_bytes()
        try:
            with patch.dict(os.environ, {"PATH": f"{denied}{os.pathsep}{os.environ['PATH']}"}):
                state = ("--state", str(trial.root / "standalone"))
                validate = trial.invoke("scenario", "validate", *pin_args, "--json")
                pin = json.loads(trial.require(validate))["revision"]
                local = trial.invoke("scenario", "start", "local", *pin_args, "--inputs", str(inputs),
                                     "--confirm-pin", pin, "--execute", "--json", *state)
                record = json.loads(trial.require(local))
                self.assertEqual(record["schema"], "af/scenario-run@12")
                self.assertEqual(record["status"], "succeeded")
                shown = trial.invoke("scenario", "show", "local", "--json", *state)
                self.assertEqual(record, json.loads(trial.require(shown)))
        finally:
            profiles.with_name("no-credentials").rename(profiles)
        self.assertEqual(state_path.read_bytes(), before)
        self.assertFalse(contacted.exists())

    def wait_for(self, child, observe):
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            value = observe()
            if value:
                return value
            if child.poll() is not None:
                self.fail(f"controller or Worker exited early: {child.communicate()}")
            time.sleep(0.01)
        self.fail("timed out observing cold process")


@unittest.skipUnless(BINARY, "set AF_CLUSTER_TEST_BINARY for the native wire fixture")
class NativeAdmission(unittest.TestCase):
    def test_direct_task_simulates_placement_and_survives_compute_loss(self):
        self.direct_trial("accept")

    def test_direct_task_records_native_rejection(self):
        self.direct_trial("reject")

    def test_candidate_upload_requires_replica_quorum_before_publishing(self):
        for mode in ("before_candidate_staging", "candidate_without_quorum"):
            with self.subTest(mode=mode):
                self.direct_trial(mode)

    def direct_trial(self, mode):
        scratch_base = os.environ.get("AF_CHECK_SCRATCH") or os.environ.get("TMPDIR")
        if not scratch_base:
            scratch_base = Path(__file__).resolve().parents[2] / ".scratch"
            scratch_base.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(dir=scratch_base) as scratch:
            root = Path(scratch).resolve()
            # No provider credentials are inherited by either native worker process.
            env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL") if key in os.environ}
            env.update(PATH=f"{root}{os.pathsep}{os.environ['PATH']}",
                       AF_TEST_WAKE_ACCOUNT_HOME=str(root))
            with patch.dict(os.environ, env, clear=True):
                self.check_direct_placement(offline_trial(root, budget=1500), mode)

    def check_direct_placement(self, trial, mode):
        repo = trial.root / "repo"
        copy_task_fixture(repo)
        ticket = repo / "ticket.json"
        definition = json.loads(ticket.read_bytes())
        task = definition["task_id"]
        policy = repo / ".af/code-policy.toml"
        text = policy.read_text(encoding="utf-8")
        text = text.replace("import pagination; assert pagination",
                            "import os, pagination; print('cold-gate-pid', os.getpid()); assert pagination")
        policy.write_text(text, encoding="utf-8")
        trial.commit_task_fixture(repo)
        selectors = ("--repo", str(repo), "--state", str(trial.root / "native"))
        plan = ("task", "plan", "--file", str(ticket), "--context", "lab")
        gate = NODES["gate"]
        host = ("--require-host", f"{gate}=macbook")
        invalid = trial.invoke(*plan, "--require-host", "root.nodes.absent=macbook", *selectors)
        self.assertNotEqual(invalid.returncode, 0)
        self.assertIn("must name a compiled Worker or local Gate", invalid.stderr)
        preview = trial.require(trial.invoke(*plan, *host, *selectors))
        self.assertIn(f"{gate}: build, requires host=macbook", preview)
        self.assertIn(f"{NODES['work']}: compute", preview)
        self.assertIn("Task source Snapshot: sha256:", preview)
        self.assertIn("tokens total", preview)
        captured = json.loads(trial.require(trial.invoke(*plan, *host, "--json", *selectors)))
        run = ("task", "run", task, "--confirm-plan", captured["plan_id"])
        context = ("--context", "lab")
        for args, message in (
            (run, "require --context and --confirm-plan"),
            ((*run, "--context", "elsewhere"), "captured cluster context lab"),
            ((*run, *context), "not_attached"),
            ((*run, *context, "--detach"), "needs foreground run with --confirm-plan"),
            ((*plan, "--require-host", f"{gate}=different"), "different cluster placement"),
        ):
            result = trial.invoke(*args, *selectors)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(message, result.stderr)

        success(trial.call("init", "--infra", "lab", "--apply", trial.plan["plan_id"]))
        wrong_plan = trial.invoke("task", "run", task, "--confirm-plan", "sha256:" + "b" * 64,
                                  *context, *selectors)
        self.assertNotEqual(wrong_plan.returncode, 0)
        self.assertIn("Plan confirmation differs", wrong_plan.stderr)
        state_file = trial.root / "curl.json"
        state = json.loads(state_file.read_bytes())
        capacity_key = next(key for key in state["rows"] if key.endswith("/capacity"))
        capacity = state["rows"][capacity_key]
        key_suffix = f"/direct-tasks/{task}"
        self.assertFalse(any(key.endswith(key_suffix) for key in state["rows"]))
        state["drop"] = {"operation": task, "commit": True, "key_suffix": key_suffix}
        state_file.write_text(json.dumps(state), encoding="utf-8")
        lost = trial.invoke(*run, *context, *selectors)
        self.assertNotEqual(lost.returncode, 0)
        self.assertIn("ambiguous", lost.stderr)
        state = json.loads(state_file.read_bytes())
        self.assertTrue(state.pop("fault")["forwarded"])
        del state["drop"]
        state_file.write_text(json.dumps(state), encoding="utf-8")

        # A new CLI process with neither checkout nor Store reads the original Task ID.
        client_root = trial.root / "client"
        client_root.mkdir()
        cold = ("--repo", str(client_root), "--state", str(trial.root / "cold"))
        show = ("task", "show", task, *context, "--json")
        receipt = json.loads(trial.require(trial.invoke(*show, *cold)))
        self.assertEqual(receipt["schema"], "af/cluster-task-status@7")
        self.assertEqual(receipt["status"], "placement_wait")
        self.assertEqual(receipt["missing_hosts"], {gate: "macbook"})
        record = receipt["confirmation"]
        self.assertEqual(record["task_id"], task)
        self.assertEqual(record["plan_id"], captured["plan_id"])
        self.assertEqual(record["steps"][gate], {"capability": "build", "required_host": "macbook"})
        self.assertEqual(record["steps"][NODES["work"]],
                         {"capability": "compute", "required_host": None})
        self.assertEqual(json.loads(trial.require(trial.invoke(*show, *selectors))), receipt)
        self.assertEqual(json.loads(trial.require(
            trial.invoke(*run, *context, "--json", *cold))), receipt)
        replay = json.loads(trial.require(trial.invoke(*run, *context, "--json", *selectors)))
        self.assertEqual(replay, receipt)

        # Reconnect using independent client credential references. The submitter's
        # captured attach-plan confirmation still requires its original profile.
        profile = trial.args.config / "af" / "clusters" / "lab.json"
        original = json.loads(profile.read_bytes())
        reconnect = copy.deepcopy(original)
        for key, source in original["tls"].items():
            destination = trial.root / f"reconnect-{key}"
            shutil.copyfile(source, destination)
            destination.chmod(0o600)
            reconnect["tls"][key] = str(destination)
        profile.write_text(json.dumps(reconnect), encoding="utf-8")
        try:
            self.assertEqual(json.loads(trial.require(trial.invoke(*show, *cold))), receipt)
            refused_confirm = trial.invoke(*run, *context, *selectors)
            self.assertNotEqual(refused_confirm.returncode, 0)
            self.assertIn("attach profile differs", refused_confirm.stderr)
            changed = copy.deepcopy(reconnect)
            changed["voters"]["a"]["storage_ref"] = "different-disk"
            profile.write_text(json.dumps(changed), encoding="utf-8")
            refused_show = trial.invoke(*show, *cold)
            self.assertNotEqual(refused_show.returncode, 0)
            self.assertIn("invalid_response", refused_show.stderr)
        finally:
            profile.write_text(json.dumps(original), encoding="utf-8")

        rows = json.loads(state_file.read_bytes())["rows"]
        confirmation, = (row for key, row in rows.items() if key.endswith(key_suffix))
        self.assertEqual(json.loads(base64.b64decode(confirmation["value"])), record)
        self.assertEqual(confirmation["version"], "1")
        self.assertEqual(rows[capacity_key], capacity)
        dispatch, = (row for key, row in rows.items() if key.endswith(f"/direct-dispatch/{task}"))
        self.assertEqual(json.loads(base64.b64decode(dispatch["value"]))["stage"],
                         {"phase": "compute_queued"})
        self.assertEqual(dispatch["mod_revision"], confirmation["mod_revision"])

        # An independent Store with the same Task spelling cannot overwrite the receipt.
        other = ("--repo", str(repo), "--state", str(trial.root / "other"))
        alternate = json.loads(trial.require(trial.invoke(*plan, *host, "--json", *other)))
        collision = trial.invoke("task", "run", task, "--confirm-plan", alternate["plan_id"],
                                 *context, *other)
        self.assertNotEqual(collision.returncode, 0)
        self.assertIn("retry_mismatch", collision.stderr)

        self.check_worker_presence(trial, show, cold, gate, record)
        self.check_direct_execution(trial, task, show, cold, definition["limits"]["tokens"], mode)

        state = json.loads(state_file.read_bytes())
        state["outage"] = "a"
        state_file.write_text(json.dumps(state), encoding="utf-8")
        outage = trial.invoke(*show, *cold)
        self.assertNotEqual(outage.returncode, 0)
        self.assertIn("unavailable", outage.stderr)

        changed = json.loads(profile.read_bytes())
        changed["generation"] = "replacement"
        profile.write_text(json.dumps(changed), encoding="utf-8")
        result = trial.invoke(*run, "--context", "lab", *selectors)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("attach profile differs", result.stderr)
        profile.unlink()
        shown = trial.require(trial.invoke("task", "show", task, *selectors))
        self.assertIn(captured["plan_id"], shown)
        self.assertIn(f"{gate}: build, requires host=macbook", shown)
        self.assertIn("Task token ceiling", shown)
        inspected = json.loads(trial.require(trial.invoke(
            "task", "show", task, "--json", *selectors)))
        self.assertEqual(inspected["attempts"], 0)
        self.assertIsNone(inspected["clock"]["started_unix_ms"])

    def check_worker_presence(self, trial, show, cold, gate, record):
        def advance(operation, worker, expected_epoch):
            request = trial.request(operation, "advance_epoch", worker=worker,
                                    expected_epoch=expected_epoch)
            success(trial.metadata("apply", "--request", str(request)))

        def advertise(worker, epoch, host, capability):
            return trial.invoke("cluster", "worker", "advertise", "--context", "lab",
                                "--worker", worker, "--epoch", str(epoch), "--host", host,
                                "--capability", capability)

        def status(expected, missing_hosts):
            current = json.loads(trial.require(trial.invoke(*show, *cold)))
            self.assertEqual(current["status"], expected)
            self.assertEqual(current["missing_hosts"], missing_hosts)
            self.assertEqual(current["confirmation"], record)

        advance("start-not-mac", "not-mac", 0)
        advance("start-other-capability", "other-capability", 0)
        advance("start-mac", "mac", 0)
        trial.require(advertise("not-mac", 1, "linux-builder", "build"))
        trial.require(advertise("other-capability", 1, "macbook", "compute"))
        status("placement_wait", {gate: "macbook"})

        trial.require(advertise("mac", 1, "macbook", "build"))
        status("compute_queued", {})
        state_file = trial.root / "curl.json"
        state = json.loads(state_file.read_bytes())
        (presence,) = (row for key, row in state["rows"].items()
                       if key.endswith("/worker-presence/mac"))
        # Expire the lease in the wire fixture without a wall-clock sleep.
        state["rows"] = {key: row for key, row in state["rows"].items()
                         if row.get("lease") != presence["lease"]}
        state["revision"] += 1
        state_file.write_text(json.dumps(state), encoding="utf-8")
        status("placement_wait", {gate: "macbook"})
        changed = advertise("mac", 1, "different", "build")
        self.assertNotEqual(changed.returncode, 0)
        self.assertIn("retry_mismatch", changed.stderr)
        trial.require(advertise("mac", 1, "macbook", "build"))
        status("compute_queued", {})

        advance("replace-mac-epoch", "mac", 1)
        stale = advertise("mac", 1, "macbook", "build")
        self.assertNotEqual(stale.returncode, 0)
        self.assertIn("stale_epoch", stale.stderr)
        status("placement_wait", {gate: "macbook"})
        trial.require(advertise("mac", 2, "macbook", "build"))
        status("compute_queued", {})

    def check_direct_execution(self, trial, task, show, cold, token_limit, mode):
        root = trial.root
        state_path = root / "curl.json"
        worker = ("cluster", "worker")

        def state():
            return json.loads(state_path.read_bytes())

        def save(data):
            state_path.write_text(json.dumps(data), encoding="utf-8")

        def row(data, suffix):
            key, = (key for key in data["rows"] if key.endswith(suffix))
            return data["rows"][key]

        def status(phase):
            receipt = json.loads(trial.require(trial.invoke(*show, *cold)))
            self.assertEqual(receipt["status"], phase, receipt)
            return receipt

        def rejected(result, reason):
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(reason, result.stderr)

        def run(machine, epoch, *args, worker_state=None, **kwargs):
            return trial.invoke(*worker, "run", task, "--context", "lab",
                                "--worker", machine, "--epoch", str(epoch), *args,
                                worker_state=worker_state or root / f"worker-{machine}", **kwargs)

        def advertise(machine, epoch, host, capability):
            trial.require(trial.invoke(*worker, "advertise", "--context", "lab",
                                      "--worker", machine, "--epoch", str(epoch),
                                      "--host", host, "--capability", capability))

        def wait_for(marker, child):
            deadline = time.monotonic() + 40
            while not marker.exists():
                if child.poll() is not None:
                    _, diagnostic = child.communicate()
                    self.fail(f"AF exited before {marker}: {diagnostic}")
                if time.monotonic() >= deadline:
                    self.fail(f"AF failed to reach {marker}")
                time.sleep(0.01)

        def wait_at(barrier, child):
            wait_for(barrier / "ready", child)

        # The eligible build host goes to sleep after the placement-only checks above.
        data = state()
        mac = row(data, "/worker-presence/mac")
        data["rows"] = {key: value for key, value in data["rows"].items()
                        if value.get("lease") != mac["lease"]}
        data["revision"] += 1
        save(data)
        status("placement_wait")

        compute = trial.request("direct-compute-start", "advance_epoch",
                                worker="compute", expected_epoch=0)
        success(trial.metadata("apply", "--request", str(compute)))
        advertise("compute", 1, "compute-host", "compute")
        barriers = root / "direct-barriers"
        def kill_at(point, epoch, challenge=None):
            barrier = barriers / f"{point}-1"
            barrier.mkdir(parents=True)

            def terminate(child):
                wait_at(barrier, child)
                if challenge is not None:
                    challenge()
                child.kill()

            with patch.dict(os.environ, {"AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers)}):
                killed = run("compute", epoch, on_start=terminate)
            self.assertEqual(killed.returncode, -9, killed.stderr)
            (barrier / "proceed").touch()

        def advance_compute(epoch):
            request = trial.request(f"direct-compute-epoch-{epoch}", "advance_epoch",
                                    worker="compute", expected_epoch=epoch)
            success(trial.metadata("apply", "--request", str(request)))
            advertise("compute", epoch + 1, "compute-host", "compute")

        recovery = mode in ("before_candidate_staging", "candidate_without_quorum")
        choice = "accept" if recovery else mode
        if recovery:
            if mode == "before_candidate_staging":
                worker_home = root / "worker-compute"
                kill_at("cluster-before-candidate-pack", 1)
                journal, = worker_home.rglob("compute-1/events.sqlite")
                self.assertFalse(list(worker_home.rglob("candidate-1*")))
                claimed = state()

                def allocated_bytes(directory):
                    return sum(path.stat().st_blocks * 512
                               for path in directory.rglob("*") if path.is_file())

                used = allocated_bytes(worker_home)
                near_ceiling = used + 4096
                created = barriers / "cluster-candidate-pending-created-1"
                created.mkdir()
                (created / "proceed").touch()

                def refuse_before_writing(epoch):
                    with patch.dict(os.environ, {
                        "AF_STORAGE__MAX_BYTES": str(near_ceiling),
                        "AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers),
                    }):
                        rejected(run("compute", epoch),
                                 "candidate checkpoint exceeds the machine storage budget")
                    self.assertFalse((created / "ready").exists())
                    self.assertFalse(list(worker_home.rglob("candidate-1*")))

                refuse_before_writing(1)
                self.assertTrue(journal.is_file())

                # A second AF process attempts to write a separate counted Task Store
                # while the checkpoint holds the headroom for the bundle and digest.
                headroom = 2 * 1024 * 1024
                admitted_ceiling = used + headroom
                floor = 1024 * 1024 * 1024

                def assert_free_floor():
                    volume = os.statvfs(worker_home)
                    self.assertGreaterEqual(volume.f_bavail * volume.f_frsize, floor)

                with patch.dict(os.environ, {
                    "AF_STORAGE__MAX_BYTES": str(admitted_ceiling),
                    "AF_STORAGE__MIN_FREE_BYTES": str(floor),
                    "AF_TEST_FREE_BYTES": str(floor + 4096),
                    "AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers),
                }):
                    rejected(run("compute", 1), "insufficient_disk")
                self.assertFalse((created / "ready").exists())

                before_rename = barriers / "cluster-before-candidate-checkpoint-1"
                before_rename.mkdir()
                (created / "proceed").unlink()
                blocked = root / "checkpoint-producer-blocked"
                producer_store = root / "concurrent-store"
                producer_home = root / "concurrent-state"

                def interrupt_packer(packer):
                    wait_at(created, packer)
                    assert_free_floor()

                    def kill_while_producer_waits(producer):
                        wait_for(blocked, producer)
                        self.assertFalse(producer_store.exists())
                        (created / "proceed").touch()
                        wait_at(before_rename, packer)
                        self.assertIsNone(producer.poll())
                        self.assertFalse(producer_store.exists())
                        self.assertLessEqual(allocated_bytes(worker_home), admitted_ceiling)
                        assert_free_floor()
                        packer.kill()

                    with patch.dict(os.environ, {"AF_TEST_STORAGE_PRODUCER_BLOCKED": str(blocked)}):
                        repo = root / "repo"
                        trial.require(trial.invoke(
                            "task", "plan", "--file", str(repo / "ticket.json"),
                            "--repo", str(repo), "--state", str(producer_store),
                            worker_state=producer_home, on_start=kill_while_producer_waits,
                        ))
                    assert_free_floor()
                    self.assertGreater(allocated_bytes(producer_store), 0)
                    registry = producer_home / "af/stores.toml"
                    self.assertIn(str(producer_store), registry.read_text(encoding="utf-8"))

                with patch.dict(os.environ, {
                    "AF_STORAGE__MAX_BYTES": str(admitted_ceiling),
                    "AF_STORAGE__MIN_FREE_BYTES": str(floor),
                    "AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers),
                }):
                    killed = run("compute", 1, on_start=interrupt_packer)
                self.assertEqual(killed.returncode, -9, killed.stderr)
                (before_rename / "proceed").touch()
                self.assertTrue((created / "ready").is_file())
                (created / "ready").unlink()
                self.assertLessEqual(allocated_bytes(worker_home) + allocated_bytes(producer_store),
                                     admitted_ceiling)
                pending, = worker_home.rglob("candidate-1.pending/bundle.json")
                packed = pending.read_bytes()
                self.assertFalse(list(worker_home.rglob("candidate-1/bundle.json")))
                self.assertTrue(journal.is_file())
                for suffix in ("/capacity", f"/direct-dispatch/{task}"):
                    self.assertEqual(row(state(), suffix), row(claimed, suffix))
                # An interrupted pack can contain arbitrary partial bytes.
                pending.write_bytes(packed[:len(packed) // 2])
            else:
                offline = [root / node / "offline" for node in ("c", "d")]
                for path in offline:
                    path.touch()
                try:
                    rejected(run("compute", 1), "missing_replica_quorum")
                finally:
                    for path in offline:
                        path.unlink()
            self.assertEqual(status("computing")["execution"]["stage"]["phase"], "computing")
            data = state()
            catalog = json.loads(base64.b64decode(row(data, "/artifact-index")["value"]))
            staged = [entry for entry in catalog["versions"].values()
                      if entry["state"]["kind"] == "staging"]
            self.assertEqual(len(staged), int(mode == "candidate_without_quorum"))
            if staged:
                version = staged[0]["object"]["version"]
                self.assertTrue((root / "a" / version).is_file())
                self.assertFalse((root / "c" / version).exists())
                self.assertFalse((root / "d" / version).exists())
            if mode == "before_candidate_staging":
                advance_compute(1)
                rejected(run("compute", 1), "stale_epoch")
                self.assertEqual(status("reconciliation_required")["execution"]["stage"]["phase"],
                                 "computing")
                compute_epoch = 2
                self.assertTrue(pending.exists())
                refuse_before_writing(compute_epoch)
            else:
                compute_epoch = 1
            wrong_digest = ("--candidate-digest", "sha256:" + "b" * 64)
            if mode == "before_candidate_staging":
                repo = root / "repo"
                origin_home = root / "origin-state"
                trial.require(trial.invoke("task", "plan", "--file", "ticket.json", cwd=repo,
                                           worker_state=origin_home))
                project = json.loads(trial.require(trial.invoke(
                    "project", "show", "--json", cwd=repo, worker_state=origin_home,
                )))
                waiting = barriers / "cluster-checkpoint-producer-wait-1"
                waiting.mkdir()
                (created / "proceed").touch()
                # Act as a storage producer that must finish an origin read before releasing
                # its shared lock. The packer must get past the same lock to save the bundle.
                producer_fd = os.open(root / ".af-fleet-cache-roots.v1", os.O_RDONLY)
                try:
                    fcntl.flock(producer_fd, fcntl.LOCK_SH)

                    def read_origin_then_release(packer):
                        wait_at(waiting, packer)
                        observed = json.loads(trial.require(trial.invoke(
                            "cluster", "origin-read", "--scope", "lab", "--origin", "project",
                            "--project", project["project_id"], "--workspace",
                            project["workspaces"][0]["label"], "--principal", "owner",
                            "--state-home", str(origin_home), worker_state=origin_home,
                            on_start=lambda reader: reader.wait(timeout=15),
                        )))
                        self.assertEqual(observed["schema"], "af/fleet-origin@1")
                        self.assertEqual(observed["origin"]["project_id"], project["project_id"])
                        fcntl.flock(producer_fd, fcntl.LOCK_UN)
                        (waiting / "proceed").touch()

                    with patch.dict(os.environ, {"AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers)}):
                        wrong = run("compute", compute_epoch, *wrong_digest,
                                    on_start=read_origin_then_release)
                finally:
                    os.close(producer_fd)
            else:
                wrong = run("compute", compute_epoch, *wrong_digest)
            rejected(wrong, "identity_mismatch")
            checkpoint, = (root / "worker-compute").rglob("candidate-1/bundle.json")
            preserved = checkpoint.read_bytes()
            if mode == "before_candidate_staging":
                self.assertEqual(preserved, packed)
                self.assertFalse(pending.exists())
            # Syntactically valid bytes with a different digest cannot replace the checkpoint.
            checkpoint.write_bytes(preserved + b"\n")
            try:
                rejected(run("compute", compute_epoch), "identity_mismatch")
            finally:
                checkpoint.write_bytes(preserved)
            kill_at("cluster-candidate-published", compute_epoch)
            self.assertFalse(checkpoint.exists())
            self.assertFalse(list((root / "worker-compute").rglob("compute-1")))
        else:
            compute_epoch = 1
            kill_at("cluster-candidate-published", compute_epoch)

        before_queue = status("placement_wait")
        stage = before_queue["execution"]["stage"]
        self.assertEqual(stage["phase"], "publishing")
        candidate = stage["candidate"]
        self.assertEqual(candidate["compute"]["worker"], "compute")
        self.assertNotEqual(candidate["snapshot"], before_queue["confirmation"]["source_snapshot_id"])
        digest = candidate["package"]["content_id"]
        catalog = success(trial.artifact("fetch", candidate["package"]["version"],
                                         str(root / "published-candidate.json")))
        self.assertEqual(catalog["object"], candidate["package"])
        self.assertEqual(candidate["compute"]["epoch"], 1)
        if recovery:
            self.assertEqual((root / "published-candidate.json").read_bytes(), preserved)
        rejected(run("not-mac", 1), "unauthorized")
        advance_compute(compute_epoch)
        finish_epoch = compute_epoch + 1
        rejected(run("compute", compute_epoch), "stale_epoch")

        advertise("mac", 2, "macbook", "build")
        copies = [root / node / candidate["package"]["version"]
                  for node in trial.plan["topology"]["replicas"]]
        originals = [replica.read_bytes() for replica in copies]
        for replica in copies:
            replica.write_bytes(b"invalid candidate bytes")
        try:
            rejected(run("mac", 2), "unreadable_bytes")
            status("artifact_wait")
            pending_work = json.loads(trial.require(trial.invoke(
                "cluster", "inbox", "--context", "lab", "--json")))
            self.assertEqual(pending_work["work"], [
                {"task_id": task, "status": "artifact_wait", "missing_hosts": {}},
            ])
        finally:
            for replica, original in zip(copies, originals, strict=True):
                replica.write_bytes(original)

        acceptance = barriers / "cluster-before-gate-acceptance-1"
        acceptance.mkdir()
        gate_args = ("--candidate-digest", digest)

        def challenge_result(child):
            wait_at(acceptance, child)
            built = status("building")
            self.assertEqual(built["execution"]["stage"]["builder"]["worker"], "mac")
            rejected(run("mac", 1, *gate_args), "stale_epoch")
            rejected(run("mac", 2, "--candidate-digest", "sha256:" + "b" * 64),
                     "identity_mismatch")

            # Change the exact candidate bound by the metadata row after the real Gate
            # finished, before acceptance. The worker submits its original candidate.
            data = state()
            dispatch = row(data, f"/direct-dispatch/{task}")
            self.original_dispatch = copy.deepcopy(dispatch)
            planted = json.loads(base64.b64decode(dispatch["value"]))
            planted["stage"]["candidate"]["package"]["content_id"] = "sha256:" + "b" * 64
            data["revision"] += 1
            dispatch.update(value=base64.b64encode(json.dumps(planted).encode()).decode(),
                            mod_revision=str(data["revision"]),
                            version=str(int(dispatch["version"]) + 1))
            save(data)
            (acceptance / "proceed").touch()

        with patch.dict(os.environ, {"AF_TEST_WAIT_OBSERVATION_BARRIER": str(barriers)}):
            rejected(run("mac", 2, *gate_args, on_start=challenge_result), "identity_mismatch")
        rejected(run("mac", 2, "--candidate-digest", "sha256:" + "b" * 64),
                 "not bound to this assignment")
        data = state()
        dispatch = row(data, f"/direct-dispatch/{task}")
        data["revision"] += 1
        dispatch.update(value=self.original_dispatch["value"], mod_revision=str(data["revision"]),
                        version=str(int(dispatch["version"]) + 1))
        save(data)
        trial.require(run("mac", 2, *gate_args))
        pending = status("awaiting_decision")
        result = pending["execution"]["stage"]["result"]
        self.assertEqual(result["candidate"], candidate)
        # This fixture simulates the host label on the local machine.
        self.assertEqual(result["builder"]["host"], "macbook")
        self.assertTrue(result["passed"])
        rejected(run("mac", 2, *gate_args), "already_assigned")

        downloaded = root / "gate-receipt.json"
        gate_package = result["package"]
        fetched = trial.artifact("fetch", gate_package["version"], str(downloaded))
        self.assertEqual(success(fetched)["object"], gate_package)
        bundle = json.loads(downloaded.read_bytes())
        objects = bundle["objects"]
        native = json.loads(base64.b64decode(objects[result["receipt"]]))
        self.assertEqual(native["type"], "af/TaskCheckReceipt@2")
        self.assertEqual(native["payload"]["snapshot_id"], candidate["snapshot"])
        check_id = native["payload"]["checks"]["pagination"]
        check = json.loads(base64.b64decode(objects[check_id]))
        self.assertEqual(check["status"], "passed")
        stdout = base64.b64decode(objects[check["stdout"]])
        self.assertIn(b"cold-gate-pid ", stdout)
        self.assertEqual(sum(
            json.loads(base64.b64decode(value)).get("type") == "af/TaskCheckReceipt@2"
            for value in objects.values()
            if base64.b64decode(value).startswith(b'{"artifact_id"')
        ), 1)

        inbox = ("cluster", "inbox", "--context", "lab", "--json")
        decision = pending["decision"]
        self.assertEqual(json.loads(trial.require(trial.invoke(*inbox)))["decisions"], [decision])
        self.assertEqual(decision["result"], result["receipt"])

        def answer(revision):
            return trial.invoke("cluster", "decision", "answer", decision["id"], "--context", "lab",
                                "--expected-revision", str(revision), "--choice", choice)

        rejected(answer(int(decision["revision"]) - 1), "conflict")
        reply = json.loads(trial.require(answer(decision["revision"])))
        rejected(answer(decision["revision"]), "conflict")
        queued = status("finish_queued")
        self.assertEqual(reply, queued["answer"])
        self.assertEqual(queued["execution"]["stage"]["result"], result)
        if mode == "accept":
            # A concurrent process in the same epoch cannot start a second execution.
            kill_at("cluster-finishing-claimed", finish_epoch,
                    lambda: rejected(run("compute", finish_epoch, worker_state=root / "other-xdg"),
                                     "already_assigned"))
            first = status("finishing")["execution"]["stage"]
            self.assertFalse(first["provider_started"])
            self.assertEqual(first["assignment"]["generation"], 1)
            # Restart twice under the same live session before trying a successor.
            kill_at("cluster-before-completion-publication", finish_epoch)
            second = status("finishing")["execution"]["stage"]
            self.assertFalse(second["provider_started"])
            self.assertEqual(second["assignment"]["generation"], 2)
            kill_at("cluster-completion-published", finish_epoch)
            third = status("finishing")["execution"]["stage"]
            self.assertEqual(third["assignment"]["generation"], 3)
            self.assertIn("completion_package", third)
            advance_compute(finish_epoch)
            rejected(run("compute", finish_epoch), "stale_epoch")
            final_epoch = finish_epoch + 1
        else:
            final_epoch = finish_epoch
        trial.require(run("compute", final_epoch, "--candidate-digest", digest))
        completed = status("completed" if choice == "accept" else "rejected")
        completion = completed["execution"]["stage"]["completion"]
        self.assertEqual(completion["accepted"], choice == "accept")
        self.assertEqual(completion["assignment"]["worker"]["epoch"], finish_epoch)
        final_package = completion["package"]
        if mode == "accept":
            self.assertEqual(final_package, third["completion_package"])
        final_file = root / "native-completion.json"
        fetched = success(trial.artifact("fetch", final_package["version"], str(final_file)))
        self.assertEqual(fetched["object"], final_package)
        final_bundle = json.loads(final_file.read_bytes())
        self.assertEqual(final_bundle["schema"], "af/cluster-direct-bundle@4")
        self.assertEqual(final_bundle["binding"]["answer"], reply)
        self.assertEqual(final_bundle["binding"]["gate"], result)
        self.assertEqual(final_bundle["events"][:len(bundle["events"])], bundle["events"])
        changes = [event["payload"]["change"]
                   for event in final_bundle["events"]
                   if event["type"] == "TaskTransition@7"]
        self.assertIn({"kind": "waiting", "reason": "needs_human"}, changes)
        self.assertNotIn({"kind": "resumed"}, changes)
        native_decision, = (event for event in final_bundle["events"]
                            if event["type"] == "TaskGateDecided@1")
        self.assertEqual(native_decision["schema"], "review.kernel/RunEvent@6")
        self.assertEqual(native_decision["payload"]["decision_id"], decision["id"])
        self.assertEqual(native_decision["payload"]["receipt_id"], result["receipt"])
        self.assertEqual(native_decision["artifact_refs"], [result["receipt"]])
        self.assertEqual(native_decision["payload"]["choice"], choice)
        finished, = (event for event in final_bundle["events"]
                     if event["payload"].get("change", {}).get("kind") == "finished")
        self.assertLess(native_decision["sequence"], finished["sequence"])
        if choice == "reject":
            self.assertFalse(any(
                event["payload"].get("change", {}).get("kind") == "execution_recorded"
                for event in final_bundle["events"][native_decision["sequence"] + 1:]))
        native_objects = final_bundle["objects"]
        native_result = json.loads(base64.b64decode(native_objects[completion["result_id"]]))
        if choice == "accept":
            self.assertEqual(native_result["payload"]["acceptance"], "satisfied")
            self.assertIn("verification", native_result["payload"]["outputs"])
        else:
            self.assertEqual(native_result["payload"]["acceptance"], "unsatisfied")
            self.assertEqual(native_result["payload"]["domain_conclusion"], "gate_rejected")
        self.assertIn(completion["report_id"], native_objects)
        rejected(run("compute", final_epoch), "already_assigned")
        self.assertEqual(reply, completed["answer"])
        self.assertEqual(completed["answer"]["result"], result["receipt"])
        self.assertIsNone(completed["decision"])
        self.assertEqual(json.loads(trial.require(trial.invoke(*inbox)))["decisions"], [])
        after = state()
        answer_row = row(after, f"/direct-answers/{task}")
        self.assertEqual(answer_row["version"], "1")
        capacity = json.loads(base64.b64decode(row(after, "/capacity")["value"]))
        self.assertEqual(capacity["budget"], 1500 - token_limit)
        self.assertEqual(capacity["slots"], 10)

    @contextmanager
    def trial(self):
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
                yield offline_trial(root)

    def test_work_and_gate_require_verified_bytes_and_fence_the_dispatch(self):
        with self.trial() as trial:
            self.exercise(trial)

    # Invoked explicitly by the fleet integration test.
    def check_mac_claim_requires_dispatch_binding_and_authenticated_epoch(self):
        with self.trial() as trial:
            self.exercise_mac_claim(trial)

    def exercise_mac_claim(self, trial):
        root = trial.root
        unpinned_plan = trial.plan["plan_id"]
        label = "1" * 64
        worker = {
            "worker_id": f"sha256:{label}", "allocation_id": "sha256:" + "2" * 64,
            "host": "macbook", "guest": "sha256:" + "3" * 64, "session": "sha256:" + "4" * 64,
            "runtime": "sha256:" + hashlib.sha256(Path(BINARY).read_bytes()).hexdigest(),
            "role": "compute", "os": "macos", "arch": "aarch64",
        }
        inventory = {"schema": "af/mac-workers@1", "scope": "fleet-fixture", "host": "macbook",
                     "workers": [{"worker": worker, "ready": True}]}
        (root / "mac-workers.json").write_text(json.dumps(inventory), encoding="utf-8")
        descriptor = root / "mac-context.json"
        descriptor.write_text(json.dumps({
            "schema": "af/fleet-context@1", "scope": "fleet-fixture", "cluster": "absent",
            "management": {"host": "mac.invalid", "port": 22, "user": "fleet",
                           "host_key": generate_key(root / "mac-host")},
        }), encoding="utf-8")
        credentials = trial.args.config / "af/fleet/credentials"
        credentials.mkdir(parents=True)
        generate_key(root / "mac-reader")
        generate_key(root / "guest-key")
        epoch_public = generate_key(root / "epoch-signer")
        (credentials / "mac-epoch").symlink_to(root / "epoch-signer")
        profile_path = trial.args.config / "af/clusters/lab.json"
        profile = json.loads(profile_path.read_text(encoding="utf-8"))
        metadata_token = root / "metadata-token"
        epoch_token = root / "epoch-token"
        dispatch_token = root / "dispatcher-token"
        for path, token in [(metadata_token, "metadata"), (epoch_token, "mac-epoch-writer"),
                            (dispatch_token, "mac-dispatcher")]:
            path.write_text(token, encoding="utf-8")
        profile["tls"]["token_file"] = str(metadata_token)
        profile["mac_epoch_key"] = epoch_public
        profile_path.write_text(json.dumps(profile), encoding="utf-8")
        gateway = root / "curl.json"
        gateway_state = json.loads(gateway.read_text(encoding="utf-8"))
        gateway_state["mac_rbac"] = True
        gateway.write_text(json.dumps(gateway_state), encoding="utf-8")
        generate_key(root / "other-worker-key")
        (credentials / "mac-reader").symlink_to(root / "mac-reader")
        trial.require(trial.invoke("infra", "connect", "--context", "lab", "--from",
                                   str(descriptor), "--credential-ref", "mac-reader"))
        trial.plan = success(trial.call("init", "--infra", "lab", "--plan"))
        refused(trial.call("init", "--infra", "lab", "--apply", unpinned_plan), "invalid_plan")
        success(trial.call("init", "--infra", "lab", "--apply", trial.plan["plan_id"]))

        def denied_epoch(request, *grant):
            before = success(trial.metadata("snapshot", "--operation", request.stem))
            refused(trial.metadata("apply", "--request", str(request), *grant), "unauthorized")
            after = success(trial.metadata("snapshot", "--operation", request.stem))
            self.assertIsNone(before["receipt"])
            for field in ("capacity", "pending", "receipt"):
                self.assertEqual(after[field], before[field])

        epoch = trial.request("start-mac", "advance_epoch", worker=label, expected_epoch=0)
        advance = trial.request("advance-mac", "advance_epoch", worker=label, expected_epoch=1)
        # A metadata client cannot pre-register the public label before the guest connects.
        denied_epoch(epoch)
        execution_key = credentials / "mac-execution"
        execution_key.symlink_to(root / "guest-key")
        epoch_grant = ("--authority-token-file", str(epoch_token))
        denied_epoch(epoch)
        initial = success(trial.metadata("apply", "--request", str(epoch), *epoch_grant))
        replay = success(trial.metadata("apply", "--request", str(epoch), *epoch_grant))
        self.assertTrue(replay["replayed"])
        self.assertEqual(replay["creation_revision"], initial["creation_revision"])
        version = "mac-input"
        trial.publish(version)
        claim = trial.request("claim-work-mac", "claim", worker=label,
                              epoch=1, assignment="work-mac", budget=1)
        ack = trial.request("ack-work-mac", "acknowledge", worker=label,
                            epoch=1, assignment="work-mac")
        # Plan a different Task with the same worker, assignment, epoch and exact object.
        # Even a valid guest key cannot authorize an unplaced Task for the reserved label.
        trial.plan_task("work", version, claim, suffix="-impostor")
        impostor_plan = trial.tasks["work-mac"][3]
        trial.no_admission("work", version, claim, "unauthorized")
        trial.plan_task("work", version, claim,
                        placement={"context": "lab", "host": "macbook", "os": "macos"})
        self.assertNotEqual(impostor_plan, trial.tasks["work-mac"][3])
        placed_task = trial.tasks["work-mac"]
        task, node, selectors, _, _ = placed_task
        binding_args = ("--task", task, "--node", node, *selectors)
        trial.no_admission("work", version, claim, "unauthorized")
        refused(trial.artifact("bind-assignment", *binding_args,
                               "--authority-token-file", str(epoch_token)), "unauthorized")
        grant = ("--authority-token-file", str(dispatch_token))
        binding = success(trial.artifact("bind-assignment", *binding_args, *grant))
        self.assertEqual(binding["bound_assignment"], "work-mac")
        self.assertEqual(success(trial.artifact("bind-assignment", *binding_args, *grant)), binding)

        # A metadata client and a guest with live proof both have their own recorded plan.
        ordinary = trial.request("start-ordinary", "advance_epoch", worker="ordinary",
                                 expected_epoch=0)
        success(trial.metadata("apply", "--request", str(ordinary)))
        ordinary_claim = trial.request("claim-ordinary", "claim", worker="ordinary",
                                       epoch=1, assignment="work-mac", budget=1)
        trial.plan_task("work", version, ordinary_claim, suffix="-ordinary")
        trial.no_admission("work", version, ordinary_claim, "unauthorized")
        trial.plan_task("work", version, claim, suffix="-different-placement",
                        placement={"context": "lab", "host": "macbook", "os": "macos"})
        task, node, selectors, _, _ = trial.tasks["work-mac"]
        refused(trial.artifact("bind-assignment", "--task", task, "--node", node, *selectors,
                               *grant), "already_assigned")
        trial.no_admission("work", version, claim, "unauthorized")
        trial.tasks["work-mac"] = placed_task

        prefix = f"/af/distributed/{profile['namespace']}/v1/"
        state = json.loads(gateway.read_text(encoding="utf-8"))
        capacity_key = prefix + "capacity"
        registration_key = prefix + "mac-workers/" + label
        capacity = json.loads(base64.b64decode(state["rows"][capacity_key]["value"]))
        registration = json.loads(base64.b64decode(state["rows"][registration_key]["value"]))
        forged = {**registration, "epoch": 2}  # Reuse the authentic signature over epoch 1.
        extra_header = root / "raw-authorization"
        extra_header.write_text("Authorization: metadata", encoding="utf-8")

        def raw_write(key, value, status):
            def encode(data):
                return base64.b64encode(data).decode("ascii")
            body = {"success": [{"request_put": {
                "key": encode(key.encode()), "value": encode(json.dumps(value).encode()),
            }}]}
            response = subprocess.run(
                [str(root / "curl"), "--disable", "--proto", "=https", "--noproxy", "*",
                 "--tlsv1.2", "--no-buffer", "--cacert", str(root / "ca"), "--capath", str(root),
                 "--cert", str(root / "certificate"), "--key", str(root / "private_key"),
                 "--header", f"@{extra_header}", "https://a.invalid:2379/v3/kv/txn"],
                input=json.dumps(body), text=True, check=True, capture_output=True, timeout=5)
            self.assertEqual(response.stdout.rsplit("\n", 1)[1], status)

        raw_write(registration_key, forged, "403")
        raw_write(prefix + "mac-assignments/work-mac", {}, "403")
        raw_write(capacity_key, {**capacity, "epochs": {**capacity["epochs"], label: 2}}, "200")
        refused(trial.metadata("snapshot"), "invalid_response")
        refused(trial.claim("work", version, claim, root / "forged.bin"), "invalid_response")

        # Inject the forged record with the fixture's privileged credential. Capacity and
        # registration now agree numerically, so only signature verification rejects them.
        extra_header.write_text("Authorization: mac-epoch-writer", encoding="utf-8")
        raw_write(registration_key, forged, "200")
        refused(trial.metadata("snapshot"), "invalid_response")
        refused(trial.claim("work", version, claim, root / "forged.bin"), "invalid_response")
        self.assertFalse((root / "forged.bin").exists())
        raw_write(registration_key, registration, "200")
        raw_write(capacity_key, capacity, "200")
        before_claim = success(trial.metadata("snapshot", "--operation", claim.stem))
        self.assertIsNone(before_claim["receipt"])
        self.assertEqual(before_claim["pending"], [])
        self.assertFalse(any(key in json.loads(gateway.read_text(encoding="utf-8"))["rows"]
                             for key in [prefix + "assignments/work-mac", prefix + "pending/work-mac"]))


        def denied(expected_receipt):
            destination = root / "denied.bin"
            refused(trial.claim("work", version, claim, destination), "unauthorized")
            self.assertFalse(destination.exists())
            actual = success(trial.metadata("snapshot", "--operation", claim.stem))["receipt"]
            self.assertEqual(actual, expected_receipt)

        # The other cluster worker has metadata and read credentials and knows the exact label.
        execution_key.unlink()
        execution_key.symlink_to(root / "other-worker-key")
        denied_epoch(advance, *epoch_grant)
        denied(None)
        execution_key.unlink()
        execution_key.symlink_to(root / "guest-key")
        binding_file = credentials.parent / "contexts/lab.json"
        original_binding = binding_file.read_text(encoding="utf-8")
        replacement = json.loads(original_binding)
        replacement["descriptor"]["management"]["host_key"] = generate_key(root / "other-host")
        binding_file.write_text(json.dumps(replacement), encoding="utf-8")
        denied_epoch(advance, *epoch_grant)
        denied(None)
        binding_file.write_text(original_binding, encoding="utf-8")
        (root / "mac-superseded").touch()
        denied_epoch(advance, *epoch_grant)
        denied(None)
        (root / "mac-superseded").unlink()

        # Live proof for a newly enrolled session cannot spend the old session's epoch.
        placed_task = trial.tasks["work-mac"]
        renewed = copy.deepcopy(inventory)
        renewed["workers"][0]["worker"]["session"] = "sha256:" + "5" * 64
        inventory_file = root / "mac-workers.json"
        inventory_file.write_text(json.dumps(renewed), encoding="utf-8")
        trial.plan_task("work", version, claim, suffix="-renewed",
                        placement={"context": "lab", "host": "macbook", "os": "macos"})
        trial.no_admission("work", version, claim, "unauthorized")
        inventory_file.write_text(json.dumps(inventory), encoding="utf-8")
        trial.tasks["work-mac"] = placed_task

        trial.admit("work", version, claim)
        receipt = success(trial.metadata("snapshot", "--operation", claim.stem))["receipt"]
        (root / "mac-superseded").touch()
        denied(receipt)
        (root / "mac-superseded").unlink()
        trial.execute("work", version, ack)
        inventory_file.write_text(json.dumps(renewed), encoding="utf-8")
        success(trial.metadata("apply", "--request", str(advance), *epoch_grant))
        snapshot = success(trial.metadata("snapshot", "--operation", advance.stem))
        self.assertEqual(snapshot["capacity"]["value"]["epochs"][label], 2)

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
        for kind in ("work", "gate"):
            claim, acknowledgement = trial.admission_requests(kind, "healthy")
            trial.plan_task(kind, version, claim)
            self.check_context(trial, kind, version, claim)
            trial.admit(kind, version, claim)
            trial.execute(kind, version, acknowledgement)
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

    def check_context(self, trial, kind, version, claim):
        assignment = f"{kind}-healthy"
        task, node, selectors, plan, witness = trial.tasks[assignment]
        ticket = trial.root / f"task-{assignment}" / "repo" / "ticket.json"
        preview = trial.require(trial.invoke("task", "plan", "--file", str(ticket),
                                             "--context", "lab", *selectors))
        self.assertIn(f"Cluster artifact {node}", preview)
        self.assertIn(trial.expected_object(version)["content_id"], preview)
        self.assertIn(plan, preview)
        self.assertIn("tokens total", preview)
        for args in (
            ("plan", "--file", str(ticket)),
            ("run", task, "--confirm-plan", plan),
            ("show", task),
        ):
            refused_context = trial.invoke("task", *args, "--context", "elsewhere", *selectors)
            self.assertNotEqual(refused_context.returncode, 0)
            self.assertIn("no exclusive captured artifact binding", refused_context.stderr)
        self.assertFalse(witness.exists())
        readback = success(trial.metadata("snapshot", "--operation", claim.stem))
        self.assertIsNone(readback["receipt"])

        # Show the exact captured bytes even if the submitting client lost its profile.
        profile = trial.args.config / "af" / "clusters" / "lab.json"
        original = profile.read_bytes()
        changed = json.loads(original)
        changed["generation"] = "replacement"
        try:
            profile.write_text(json.dumps(changed), encoding="utf-8")
            refused_context = trial.invoke("task", "run", task, "--confirm-plan", plan,
                                           "--context", "lab", *selectors)
            self.assertNotEqual(refused_context.returncode, 0)
            self.assertIn("differs from the captured cluster", refused_context.stderr)
            profile.unlink()
            shown = trial.require(trial.invoke("task", "show", task, "--context", "lab",
                                               *selectors))
            self.assertIn(f"Cluster artifact {node}", shown)
            self.assertIn(trial.expected_object(version)["content_id"], shown)
            self.assertIn(plan, shown)
            self.assertIn("Task token ceiling", shown)
        finally:
            profile.write_bytes(original)
        self.assertFalse(witness.exists())


def qualify_live_mac(argv):
    """Exercise a required Gate on an SSH-pinned, independently provisioned builder."""
    parser = argparse.ArgumentParser(description=qualify_live_mac.__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--context", required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--task", required=True)
    parser.add_argument("--compute-worker", required=True)
    parser.add_argument("--compute-epoch", type=int, required=True)
    parser.add_argument("--mac-worker", required=True)
    parser.add_argument("--mac-epoch", type=int, required=True)
    parser.add_argument("--mac-label", required=True)
    parser.add_argument("--mac-hostname", required=True)
    parser.add_argument("--mac-arch", choices=("arm64", "x86_64"), required=True)
    parser.add_argument("--mac-binary", required=True)
    parser.add_argument("--mac-config", required=True)
    parser.add_argument("--ssh-config", type=Path, required=True)
    parser.add_argument("--ssh-host", required=True)
    args = parser.parse_args(argv)
    args.binary = args.binary.resolve(strict=True)
    args.config = args.config.resolve(strict=True)

    def require(condition, message):
        if not condition:
            raise ValueError(message)

    def remote(*command):
        result = subprocess.run(
            ["ssh", "-F", str(args.ssh_config), "-o", "BatchMode=yes",
             "-o", "StrictHostKeyChecking=yes", "--", args.ssh_host, shlex.join(command)],
            text=True, capture_output=True, check=True, timeout=300,
        )
        return result.stdout.strip()

    def mac(*command):
        return remote("env", "AF_SELF_OFFLINE=1", "AF_DISPATCHED_FROM=live-mac-qualification",
                      f"XDG_CONFIG_HOME={args.mac_config}", args.mac_binary, *command)

    with args.evidence.open("x", encoding="utf-8") as evidence:
        with tempfile.TemporaryDirectory(dir=args.scratch) as scratch:
            trial = Trial(args, Path(scratch))
            record = {"mode": "live_mac"}
            try:
                alias = ("--context", args.context)
                show = ("task", "show", args.task, *alias, "--json")

                def status():
                    return json.loads(trial.require(trial.invoke(*show)))

                waiting = record["waiting"] = status()
                stage = waiting["execution"]["stage"]
                require(waiting["status"] == "placement_wait"
                        and waiting["missing_hosts"] == {NODES["gate"]: args.mac_label}
                        and stage["phase"] in {"publishing", "gate_queued"},
                        "Expected the original Task's published candidate waiting for its Mac Gate")
                package = stage["candidate"]["package"]
                identity = record["ssh_identity"] = {
                    "hostname": remote("/bin/hostname"),
                    "kernel": remote("/usr/bin/uname", "-s"),
                    "arch": remote("/usr/bin/uname", "-m"),
                }
                require(identity == {"hostname": args.mac_hostname, "kernel": "Darwin",
                                     "arch": args.mac_arch}, "SSH peer differs from the pinned Mac")
                compute_host = stage["candidate"]["compute"]["host"]
                require(identity["hostname"] != os.uname().nodename
                        and compute_host != args.mac_label
                        and args.compute_worker != args.mac_worker,
                        "Compute must use a separate provisioned worker and host")
                mac_session = ("--worker", args.mac_worker, "--epoch", str(args.mac_epoch))
                record["advertisement"] = mac("cluster", "worker", "advertise", *alias, *mac_session,
                                              "--host", args.mac_label, "--capability", "build")
                record["builder"] = mac("cluster", "worker", "run", args.task, *alias, *mac_session,
                                        "--candidate-digest", package["content_id"])
                pending = record["pending"] = status()
                require(pending["status"] == "awaiting_decision", "The Mac did not settle the Gate")
                result = pending["execution"]["stage"]["result"]
                builder = result["builder"]
                arch = "aarch64" if args.mac_arch == "arm64" else args.mac_arch
                require(result["candidate"] == stage["candidate"] and result["passed"] and
                        (builder["worker"], builder["epoch"], builder["host"],
                         builder["os"], builder["arch"]) ==
                        (args.mac_worker, args.mac_epoch, args.mac_label, "macos", arch),
                        "The accepted Gate is not bound to the intended Mac and candidate")
                gate_file = Path(scratch) / "gate.json"
                gate = result["package"]
                fetched = success(trial.artifact("fetch", gate["version"], str(gate_file)))
                gate_bytes = gate_file.read_bytes()
                require(fetched["object"] == gate and
                        receipts.content_id(gate_bytes) == gate["content_id"],
                        "Gate package identity mismatch")
                bundle = json.loads(gate_bytes)

                def read_object(digest):
                    return base64.b64decode(bundle["objects"][digest], validate=True)

                def read_blob(digest):
                    raw = read_object(digest)
                    require(receipts.content_id(raw) == digest, "Gate receipt blob identity mismatch")
                    return raw

                native = record["gate_receipt"] = json.loads(read_object(result["receipt"]))
                require(native["artifact_id"] == result["receipt"] and
                        native["type"] == "af/TaskCheckReceipt@2" and
                        native["payload"]["snapshot_id"] == result["candidate"]["snapshot"],
                        "Native Gate receipt names a different candidate")
                check = record["check"] = json.loads(read_blob(native["payload"]["checks"]["pagination"]))
                witness = f"cold-gate-host {args.mac_hostname} Darwin {args.mac_arch}"
                stdout = record["gate_stdout"] = read_blob(check["stdout"]).decode()
                require(check["status"] == "passed" and witness in stdout.splitlines(),
                        "The Gate itself did not report execution on the SSH-verified Mac")
                decision = pending["decision"]
                require(decision["result"] == result["receipt"], "Decision names a different Gate")
                record["answer"] = json.loads(trial.require(trial.invoke(
                    "cluster", "decision", "answer", decision["id"], *alias,
                    "--expected-revision", decision["revision"], "--choice", "accept",
                )))
                trial.require(trial.invoke(
                    "cluster", "worker", "run", args.task, *alias, "--worker", args.compute_worker,
                    "--epoch", str(args.compute_epoch), "--candidate-digest", package["content_id"],
                ))
                completed = record["completed"] = status()
                require(completed["status"] == "completed" and
                        completed["execution"]["stage"]["result"] == result and
                        completed["execution"]["stage"]["completion"]["accepted"],
                        "The original Task did not finish native acceptance")
            finally:
                json.dump(record, evidence, indent=2)
                evidence.write("\n")


if __name__ == "__main__":
    if len(sys.argv) >= 2 and sys.argv[1] == "--live-mac":
        qualify_live_mac(sys.argv[2:])
    else:
        unittest.main()
