"""Qualify AF's native replica commands on a separately authorized disposable cluster."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib

import artifact_receipts


FIXTURE = Path(__file__).resolve().parents[2] / "fixtures/task-runtime/pagination"
NODES = {"work": "root.nodes.implement", "gate": "root.nodes.check"}

def install_curl_fixture(destination):
    """Install the offline etcd wire fixture using an isolated -IS Python shebang when possible."""
    source = Path(__file__).with_name("cluster_metadata_fixture.py").read_text(encoding="utf-8")
    python = Path(sys.executable).resolve(strict=True)
    shebang = f"#!{python} -IS\n"
    if len(shebang.encode()) <= 127 and not any(c.isspace() for c in str(python)):
        _, _, rest = source.partition("\n")
        source = shebang + rest
    destination.write_text(source, encoding="utf-8")
    destination.chmod(0o700)


def copy_task_fixture(repo):
    shutil.copytree(FIXTURE, repo)
    # copytree preserves the read-only modes of AF's check inputs. Make only
    # the private checkout writable, retaining the fixture's executable bits.
    for directory, _, files in os.walk(repo):
        directory = Path(directory)
        directory.chmod(directory.stat().st_mode | 0o700)
        for name in files:
            path = directory / name
            path.chmod(path.stat().st_mode | 0o600)

def success(reply):
    if reply["outcome"]["ok"] is not True:
        raise ValueError(f"AF refused: {reply}")
    return reply["outcome"]["value"]


def refused(reply, *errors):
    outcome = reply["outcome"]
    if outcome.get("ok") is not False or outcome.get("error") not in errors:
        raise ValueError(f"expected {errors}, received {reply}")


class Trial:
    def __init__(self, args, root):
        self.args = args
        self.root = root
        self.results = []
        self.tasks = {}
        self.payload = bytes(range(256)) * 512
        self.source = root / "source"
        self.source.write_bytes(self.payload)
        self.plan = success(self.call("init", "--infra", args.context, "--plan"))
        if self.plan["backend"] != "native-filesystem+etcd":
            raise ValueError("expected a configured artifact topology")

    def invoke(self, *words, cwd=None, git=False, on_start=None, worker_state=None):
        with tempfile.TemporaryDirectory(dir=self.root) as cold:
            env = {
                **os.environ,
                "AF_DISPATCHED_FROM": "cluster-artifact-durability",
                "AF_SELF_OFFLINE": "1",
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_CONFIG_NOSYSTEM": "1",
                "HOME": cold,
                "TMPDIR": str(self.root),
                "XDG_STATE_HOME": str(worker_state or Path(cold) / "state"),
                "XDG_CACHE_HOME": str(Path(cold) / "cache"),
                "XDG_CONFIG_HOME": str(self.args.config),
                "XDG_DATA_HOME": str(Path(cold) / "data"),
            }
            argv = ["git" if git else self.args.binary, *words]
            if on_start is None:
                return subprocess.run(argv, cwd=cwd or cold, env=env, timeout=300,
                                      check=False, capture_output=True, text=True)
            with subprocess.Popen(argv, cwd=cwd or cold, env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True) as child:
                try:
                    on_start(child)
                    stdout, stderr = child.communicate(timeout=300)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.wait()
                return subprocess.CompletedProcess(argv, child.returncode, stdout, stderr)


    def call(self, *words):
        result = self.invoke("cluster", *words)
        reply = json.loads(result.stdout)
        schema = "af/cluster-metadata@4" if words[0] == "metadata" else "af/cluster-artifacts@5"
        if reply["schema"] != schema or result.returncode not in (0, 1):
            raise ValueError(f"invalid native artifact result: {reply}")
        if reply["outcome"]["ok"] != (result.returncode == 0):
            raise ValueError(f"exit code disagrees with outcome: {reply}")
        self.results.append({"command": words, "receipt": reply})
        return reply

    def artifact(self, operation, *words, context=None):
        return self.call("artifacts", "--context", context or self.args.context, operation, *words)

    def metadata(self, verb, *args):
        return self.call("metadata", verb, "--context", self.args.context, *args)

    def request(self, operation, kind, *, worker="trial-worker", **fields):
        path = self.root / f"{operation}.json"
        path.write_text(json.dumps({
            "schema": "af/cluster-operation@1", "id": operation,
            "generation": self.plan["profile"]["generation"],
            "action": {"kind": kind, "worker": worker, **fields},
        }), encoding="utf-8")
        return path

    def admission_requests(self, kind, suffix):
        assignment = f"{kind}-{suffix}"
        return (
            self.request(f"claim-{assignment}", "claim", epoch=1, assignment=assignment, budget=1),
            self.request(f"ack-{assignment}", "acknowledge", epoch=1, assignment=assignment),
        )

    def control(self, action, case, **target):
        if self.args.hook is None:
            raise ValueError(f"case {case} requires an explicitly authorized lab hook")
        request = {"case": case, "action": action, "context": self.args.context, **target}
        response = subprocess.run([self.args.hook], input=json.dumps(request), text=True,
                                  check=True, capture_output=True, timeout=120)
        evidence = json.loads(response.stdout)
        if evidence.get("request") != request or evidence.get("confirmed") is not True:
            raise ValueError(f"fault hook did not confirm the exact request: {evidence}")
        self.results.append({"fault": evidence})

    @contextmanager
    def fault(self, case, **target):
        self.control("arm", case, **target)
        try:
            yield
        finally:
            self.control("restore", case, **target)

    def expected_object(self, version):
        profile = self.plan["profile"]
        return {
            "cluster": profile["cluster_id"], "generation": profile["generation"],
            "namespace": profile["namespace"], "version": version,
            "content_id": artifact_receipts.content_id(self.payload), "length": len(self.payload),
        }

    def publish(self, version, replayed=False):
        value = success(self.artifact("publish", version, str(self.source)))
        record = value["record"]
        if record["object"] != self.expected_object(version):
            raise ValueError("published object disagrees with the planned namespace or version")
        if value.get("replayed", False) is not replayed:
            raise ValueError("publication did not establish the expected commit or exact replay")
        artifact_receipts.verify(record, self.plan["topology"], self.payload, version)
        return record

    def fetch(self, version, suffix):
        destination = self.root / f"download-{suffix}"
        value = success(self.artifact("fetch", version, str(destination)))
        identity = self.verify_download(destination, value["object"], version)
        self.results.append({"fetched": suffix, "content_id": identity})

    def verify_download(self, destination, observed, version):
        downloaded = destination.read_bytes()
        identity = artifact_receipts.content_id(downloaded)
        expected = self.expected_object(version)
        if (observed != expected
                or (identity, len(downloaded)) != (expected["content_id"], expected["length"])):
            raise ValueError("artifact identity disagrees with independently read raw bytes")
        return identity

    def plan_task(self, kind, version, claim, *, gate_fails=False, placement=None, suffix=""):
        operation = json.loads(claim.read_text(encoding="utf-8"))
        assignment = operation["action"]["assignment"]
        root = self.root / f"task-{assignment}{suffix}"
        repo, state, witness = root / "repo", root / "state", root / "witness"
        copy_task_fixture(repo)
        task_id = f"artifact-{assignment}{suffix}"
        ticket = repo / "ticket.json"
        task = json.loads(ticket.read_text(encoding="utf-8"))
        task.update(task_id=task_id)
        if placement is not None:
            task["placement"] = placement
        task["limits"].update(wall_ms=180_000)
        task["limits"]["verification"].update(wall_ms=40_000)
        ticket.write_text(json.dumps(task), encoding="utf-8")
        node = NODES[kind]
        declared = {
            "context": self.args.context, "kind": kind,
            "object": self.expected_object(version), "assignment": assignment,
            "acknowledge": f"ack-{assignment}", "worker": operation["action"]["worker"],
            "epoch": operation["action"]["epoch"],
        }
        (repo / ".af/cluster-task-inputs.json").write_text(json.dumps({
            "schema": "af/cluster-task-inputs@1", "tasks": {task_id: {node: declared}},
        }), encoding="utf-8")
        # An exclusive witness makes a second launch observable. The assigned operation also
        # verifies the raw AF identity before continuing with the original fixture behavior.
        witness_code = f"""
import hashlib, os
from pathlib import Path
with Path({str(witness)!r}).open("xb") as stream:
    data = Path(os.environ["AF_CLUSTER_ARTIFACT_INPUT"]).read_bytes()
    stream.write(data)
    assert len(data) == {declared["object"]["length"]}
    assert hashlib.sha256({artifact_receipts.CONTENT_DOMAIN!r} + data).hexdigest() == {declared["object"]["content_id"][7:]!r}
"""
        if kind == "work":
            catalog = repo / ".af/task-catalog.toml"
            text = catalog.read_text(encoding="utf-8")
            package = tomllib.loads(text)["packages"]["fixture/implementer"]
            worker_dir = repo / package["path"]
            worker = worker_dir / "worker.py"
            worker.write_text(witness_code + worker.read_text(encoding="utf-8"), encoding="utf-8")
            digest = self.require(self.invoke("catalog", "digest", str(worker_dir))).strip()
            catalog.write_text(text.replace(package["digest"], digest), encoding="utf-8")
        else:
            gate = repo / "cluster_gate.py"
            fixture_check = "import pagination; assert pagination.paginate(list(range(7)),2,3) == [2,3,4]"
            gate.write_text(witness_code + fixture_check + "\n"
                            + ("raise SystemExit(7)\n" if gate_fails else ""), encoding="utf-8")
            policy = repo / ".af/code-policy.toml"
            text = policy.read_text(encoding="utf-8").split('value = "-c"', 1)[0]
            policy.write_text(text + 'value = "cluster_gate.py"\nprovenance = "literal"\n', encoding="utf-8")
        self.commit_task_fixture(repo)
        selectors = ("--repo", str(repo), "--state", str(state))
        plan = json.loads(self.require(self.invoke(
            "task", "plan", "--file", str(ticket), "--context", self.args.context,
            "--json", *selectors,
        )))
        self.tasks[assignment] = (task_id, node, selectors, plan["plan_id"], witness)

    def commit_task_fixture(self, repo):
        for words in (
            ("init", "-q", "-b", "main"),
            ("add", "-A"),
            ("-c", "user.name=Artifact trial", "-c", "user.email=artifact-trial@example.invalid",
             "commit", "-qm", "Cluster Task fixture"),
        ):
            self.require(self.invoke(*words, cwd=repo, git=True))

    @staticmethod
    def require(result):
        if result.returncode:
            raise ValueError(f"AF failed ({result.returncode}): {result.stderr} {result.stdout}")
        return result.stdout

    def claim(self, kind, version, request, destination):
        operation = json.loads(request.read_text(encoding="utf-8"))
        task, node, selectors, _, _ = self.tasks[operation["action"]["assignment"]]
        return self.artifact(f"admit-{kind}", version, str(destination),
                             "--request", str(request), "--task", task, "--node", node, *selectors)

    def admit(self, kind, version, request, *, replayed=False):
        destination = self.root / f"{request.stem}-{'replay' if replayed else 'input'}.bin"
        value = success(self.claim(kind, version, request, destination))
        identity = self.check_admission(kind, version, request, destination, value, replayed)
        self.results.append({"admitted": kind, "operation": request.stem, "content_id": identity})

    def check_admission(self, kind, version, request, destination, value, replayed):
        operation = json.loads(request.read_text(encoding="utf-8"))
        assignment = operation["action"]["assignment"]
        binding = value["input"]
        _, node, _, plan, _ = self.tasks[assignment]
        if (binding["kind"] != kind or value["operation"] != operation["id"]
                or value["assignment"] != assignment or value["replayed"] is not replayed
                or binding["target"]["plan"] != plan or binding["target"]["node"] != node
                or binding["target"]["acknowledge"] != f"ack-{assignment}"):
            raise ValueError("admission receipt did not bind the requested dispatch")
        identity = self.verify_download(destination, binding["object"], version)
        after = success(self.metadata("snapshot", "--operation", operation["id"]))
        receipt = after["receipt"]
        matching = [row["value"] for row in after["pending"]
                    if row["value"]["assignment"] == assignment]
        if (receipt["value"] != operation or receipt["create_revision"] != value["creation_revision"]
                or (operation["action"]["kind"] == "claim"
                    and (len(matching) != 1 or matching[0].get("artifact_input") != binding))
                or (operation["action"]["kind"] == "acknowledge" and matching)):
            raise ValueError("metadata readback disagrees with the artifact-bound dispatch")
        return identity

    def execute(self, kind, version, request, *, error=None, gate_fails=False, replayed=False):
        operation = json.loads(request.read_text(encoding="utf-8"))
        task, node, selectors, plan, witness = self.tasks[operation["action"]["assignment"]]
        exists = witness.exists()
        context = ("--context", self.args.context)
        result = self.invoke("task", "run", task, "--confirm-plan", plan, *context,
                             "--json", *selectors)
        if error is not None:
            if not result.returncode or error not in result.stderr or witness.exists():
                raise ValueError(f"expected pre-launch {error}: {result.stderr} {result.stdout}")
            return
        shown = json.loads(self.require(self.invoke("task", "show", task, *context,
                                                   "--json", *selectors)))
        conclusion = "changes_requested" if gate_fails else "verified"
        gate = "failed" if gate_fails else "passed"
        if (shown["plan_id"] != plan
                or shown.get("result", {}).get("domain_conclusion") != conclusion
                or shown.get("gate", {}).get("status") != gate
                or (result.returncode == 0) == gate_fails or exists != replayed):
            raise ValueError(f"unexpected native Task result: {result.stderr} {result.stdout}")
        identity = self.verify_download(witness, self.expected_object(version), version)
        snapshot = success(self.metadata("snapshot", "--operation", operation["id"]))
        if (snapshot["receipt"]["value"] != operation or
                any(row["value"]["assignment"] == operation["action"]["assignment"]
                    for row in snapshot["pending"])):
            raise ValueError("Task result did not settle its exact assignment")
        self.results.append({"executed": kind, "node": node, "task": shown, "content_id": identity})
        return shown

    def no_admission(self, kind, version, request, error):
        before = success(self.metadata("snapshot", "--operation", request.stem))
        destination = self.root / f"refused-{request.stem}.bin"
        refused(self.claim(kind, version, request, destination), error)
        after = success(self.metadata("snapshot", "--operation", request.stem))
        if (os.path.lexists(destination) or before["receipt"] is not None
                or any(after[key] != before[key] for key in ("capacity", "pending", "receipt"))):
            raise ValueError("a refused admission produced bytes or changed the dispatch")

    def admit_pair(self, version, suffix):
        for kind in ("work", "gate"):
            claim, acknowledgement = self.admission_requests(kind, suffix)
            self.plan_task(kind, version, claim)
            self.admit(kind, version, claim)
            self.execute(kind, version, acknowledgement)

    def no_execution(self, kind, version, request, error):
        before = success(self.metadata("snapshot", "--operation", request.stem))
        self.execute(kind, version, request, error=error)
        after = success(self.metadata("snapshot", "--operation", request.stem))
        if any(after[key] != before[key] for key in ("capacity", "pending", "receipt")):
            raise ValueError("a refused execution changed the dispatch")

    def no_fetch(self, version, error, context=None):
        destination = self.root / "refused-download"
        refused(self.artifact("fetch", version, str(destination), context=context), *error)
        if destination.exists():
            raise ValueError("a refused fetch exposed an output file")

    def run(self):
        case = self.args.case
        success(self.call("init", "--infra", self.args.context, "--apply", self.plan["plan_id"]))
        before = success(self.call("status", "--context", self.args.context))
        expected = self.plan["topology"]["replicas"]
        placement = before["placement"]
        if (before["versions"] or len(expected) != 3 or placement.keys() != expected.keys()
                or not all(item["verified"] is True and item["endpoint"] == expected[name]
                           for name, item in placement.items())):
            raise ValueError("qualification requires a fresh namespace and three verified endpoints")

        version = "trial-version"
        if case in {"before_sync", "after_sync_before_ack", "after_ack_before_commit",
                    "after_commit_before_reply", "publisher_partition"}:
            with self.fault(case, version=version):
                errors = ("ambiguous",) if case == "after_commit_before_reply" else (
                    "ambiguous", "missing_replica_quorum", "unavailable", "not_attached")
                refused(self.artifact("publish", version, str(self.source)), *errors)
            if case == "after_commit_before_reply":
                self.fetch(version, "before-retry")
            else:
                self.no_fetch(version, ("not_attached",))
            self.publish(version, replayed=case == "after_commit_before_reply")
            self.fetch(version, "retry")
            return
        if case == "publish_gc_race":
            with ThreadPoolExecutor(max_workers=1) as worker:
                with self.fault(case, version=version):
                    publishing = worker.submit(self.publish, version)
                    self.control("checkpoint", case, version=version)
                    refused(self.artifact("collect", version), "conflict")
                publishing.result()
            self.fetch(version, "after-collector")
            return

        record = self.publish(version)
        self.fetch(version, "initial")
        if case in {"baseline", "host_loss", "missing_bytes"}:
            # The foundation retains capacity after acknowledgement. Host loss tries all three.
            required = {"host_loss": 6, "missing_bytes": 4, "baseline": 2}[case]
            if min(self.plan["profile"]["slots"], self.plan["profile"]["budget"]) < required:
                raise ValueError(f"case {case} requires at least {required} slots and budget units")
            epoch = self.request("start-worker", "advance_epoch", expected_epoch=0)
            success(self.metadata("apply", "--request", str(epoch)))
        if case == "baseline":
            self.admit_pair(version, "healthy")
        elif case == "cross_project":
            if self.args.other_context in (None, self.args.context):
                raise ValueError("provide an independently attached foreign namespace")
            foreign_plan = success(self.call("init", "--infra", self.args.other_context, "--plan"))
            foreign_status = success(self.call("status", "--context", self.args.other_context))
            if (foreign_status["backend"] != "native-filesystem+etcd"
                    or foreign_plan["profile"]["namespace"] == self.plan["profile"]["namespace"]):
                raise ValueError("cross-Project qualification requires a distinct attached namespace")
            self.no_fetch(version, ("not_attached", "unauthorized"), self.args.other_context)
        elif case == "host_loss":
            for replica in expected:
                with self.fault(case, replica=replica, version=version):
                    self.fetch(version, f"without-{replica}")
                    self.admit_pair(version, f"without-{replica}")
        elif case in {"corruption", "missing_bytes"}:
            replicas = sorted(record["state"]["receipts"])
            count = len(replicas) if case == "missing_bytes" else 1
            pending = {}
            if case == "missing_bytes":
                for kind in ("work", "gate"):
                    claim, acknowledgement = self.admission_requests(kind, "awaiting-input")
                    self.plan_task(kind, version, claim)
                    self.admit(kind, version, claim)
                    pending[kind] = acknowledgement
            with self.fault(case, replicas=replicas[:count], version=version):
                if case == "corruption":
                    self.fetch(version, "survivor")
                    repaired = success(self.artifact("repair", version))["record"]
                    artifact_receipts.verify(repaired, self.plan["topology"], self.payload, version)
                    if (repaired["object"] != record["object"]
                            or replicas[0] not in repaired["state"]["receipts"]):
                        raise ValueError("no fresh acknowledgement from the repaired replica")
                    self.fetch(version, "after-repair")
                else:
                    inventory = success(self.call("status", "--context", self.args.context))
                    if not any(row["record"] == record for row in inventory["versions"]):
                        raise ValueError("fault changed the exact committed catalog record")
                    self.no_fetch(version, ("unreadable_bytes",))
                    for kind, acknowledgement in pending.items():
                        claim, _ = self.admission_requests(kind, "unreadable")
                        self.plan_task(kind, version, claim)
                        self.no_admission(kind, version, claim, "unreadable_bytes")
                        self.no_execution(kind, version, acknowledgement, "unreadable_bytes")
            for kind, acknowledgement in pending.items():
                self.execute(kind, version, acknowledgement)
        elif case == "catalog_loss":
            with self.fault(case, version=version):
                self.no_fetch(version, ("unavailable",))
            self.fetch(version, "restored-quorum")
        elif case == "delayed_delete":
            success(self.artifact("release", version))
            with self.fault(case, version=version):
                refused(self.artifact("collect", version), "unavailable", "identity_mismatch")
                self.publish("new-version")
            success(self.artifact("collect", version))
            self.fetch("new-version", "after-old-delete")
            self.no_fetch(version, ("not_attached",))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--context", required=True)
    parser.add_argument("--other-context")
    parser.add_argument("--hook", type=Path)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--case", required=True, choices=(
        "baseline", "cross_project", "host_loss", "corruption", "missing_bytes", "catalog_loss",
        "before_sync", "after_sync_before_ack", "after_ack_before_commit",
        "after_commit_before_reply", "publisher_partition", "publish_gc_race", "delayed_delete"))
    args = parser.parse_args()
    for name in ("binary", "config", "hook"):
        value = getattr(args, name)
        if value is not None:
            setattr(args, name, value.resolve(strict=True))
    with args.evidence.open("x", encoding="utf-8") as evidence:
        with args.binary.open("rb") as binary:
            binary_sha256 = hashlib.file_digest(binary, "sha256").hexdigest()
        with tempfile.TemporaryDirectory(prefix="af-artifact-trial-") as root:
            trial = Trial(args, Path(root))
            try:
                trial.run()
            finally:
                json.dump({"schema": "af/cluster-artifact-trial@1", "case": args.case,
                           "binary_sha256": binary_sha256, "results": trial.results},
                          evidence, indent=2)
                evidence.write("\n")


if __name__ == "__main__":
    main()
