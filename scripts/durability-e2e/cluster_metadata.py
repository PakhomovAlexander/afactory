"""Exercise the native AF metadata CLI on an explicitly selected disposable deployment."""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def offline_trial(binary, root):
    """Start a cold client of the disposable three-voter etcd wire fixture."""
    root.mkdir(mode=0o700, exist_ok=True)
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
    return Trial(binary, "trial", root / "run", root / "config", curl,
                 executable_path=f"{root}{os.pathsep}/usr/local/bin:/usr/bin:/bin")


class Trial:
    def __init__(self, binary, context, root, config, hook=None, *, executable_path=None):
        self.binary, self.context, self.root, self.hook = binary, context, root, hook
        self.build = self.digest()
        self.root.mkdir(mode=0o700)
        self.env = {
            **os.environ,
            "HOME": str(root),
            "AF_TEST_WAKE_ACCOUNT_HOME": str(root),
            "XDG_CONFIG_HOME": str(config),
            "XDG_STATE_HOME": str(root / "state"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "XDG_DATA_HOME": str(root / "data"),
            "AF_DISPATCHED_FROM": "cluster-durability",
        }
        if executable_path is not None:
            self.env["PATH"] = executable_path
        self.plan = self.call("init", "--infra", context, "--plan")["outcome"]["value"]
        self.profile = self.plan["profile"]
        self.voters = tuple(self.profile["voters"])
        if self.profile["slots"] != 1 or self.profile["budget"] >= 2**64 - 1:
            raise ValueError("use a fresh qualification profile with exactly one slot and budget below u64::MAX")

    def digest(self):
        with self.binary.open("rb") as stream:
            return hashlib.file_digest(stream, "sha256").hexdigest()

    def call(self, *args):
        process = subprocess.run([self.binary, "cluster", *args], env=self.env, cwd=self.root,
                                 capture_output=True, check=False, timeout=45)
        reply = json.loads(process.stdout)
        if process.returncode != (0 if reply["outcome"]["ok"] else 1):
            raise ValueError("AF exit code disagrees with its receipt")
        return reply

    def metadata(self, verb, voter=None, *flags):
        selector = ("--voter", voter) if voter else ()
        return self.call("metadata", verb, "--context", self.context, *selector, *flags)

    def operation(self, id, kind, **fields):
        return {"schema": "af/cluster-operation@1", "id": id, "generation": self.profile["generation"],
                "action": {"kind": kind, **fields}}

    def apply(self, operation, voter=None, basename=None):
        path = self.root / f"{basename or operation['id']}.json"
        path.write_text(json.dumps(operation), encoding="utf-8")
        return self.metadata("apply", voter, "--request", str(path))

    def snapshot(self, voter=None, operation=None):
        flags = ("--operation", operation) if operation else ()
        return self.metadata("snapshot", voter, *flags)

    def control(self, step, **arguments):
        if self.hook is None:
            raise ValueError(f"unsupported condition without a configured supervisor hook: {step}")
        packet = {"context": self.context, "voters": self.voters, **arguments}
        response = subprocess.run([self.hook, step], input=json.dumps(packet), text=True,
                                  capture_output=True, check=True, timeout=90)
        return json.loads(response.stdout)

    def cold(self, operation):
        return {voter: self.snapshot(voter, operation["id"]) for voter in self.voters}

    def run(self, case, expected_replay):
        first, second, _ = self.voters
        attach = self.call("init", "--infra", self.context, "--apply", self.plan["plan_id"])
        if attach["outcome"].get("value", {}).get("created") is not True:
            raise ValueError("qualification requires an unused disposable namespace")
        status = self.call("status", "--context", self.context)
        if status["outcome"].get("value", {}).get("metadata") != "ready":
            raise ValueError("metadata status is not ready")
        history = {"case": case, "profile": self.profile, "attach": attach, "status": status}
        if case == "watch":
            history["prior"] = self.snapshot(first)
        for worker in ("worker-a", "worker-b"):
            reply = self.apply(self.operation(f"epoch-{worker}", "advance_epoch", worker=worker, expected_epoch=0))
            if not reply["outcome"]["ok"]:
                raise ValueError("could not establish worker epoch")
        operation = self.operation("claim-a", "claim", worker="worker-a", epoch=1,
                                   assignment="task-a", budget=self.profile["budget"])
        history["request"] = operation

        if case == "race":
            history["budget"] = self.apply(self.operation(
                "over-budget", "claim", worker="worker-a", epoch=1, assignment="too-big",
                budget=self.profile["budget"] + 1))
            newer = self.apply(self.operation("fence", "advance_epoch", worker="worker-b", expected_epoch=1))
            if not newer["outcome"]["ok"]:
                raise ValueError("could not fence old epoch")
            history["stale"] = self.apply(self.operation(
                "stale", "claim", worker="worker-b", epoch=1, assignment="stale", budget=1))
            challenger = self.operation("claim-b", "claim", worker="worker-b", epoch=2,
                                        assignment="task-b", budget=self.profile["budget"])
            def contender(request, voter):
                start = time.monotonic_ns()
                reply = self.apply(request, voter)
                return {"request": request, "reply": reply, "voter": voter, "started_ns": start,
                        "ended_ns": time.monotonic_ns()}

            with ThreadPoolExecutor(max_workers=2) as pool:
                a = pool.submit(contender, operation, first)
                b = pool.submit(contender, challenger, second)
                history["contenders"] = [a.result(), b.result()]
            winners = [attempt["request"] for attempt in history["contenders"] if attempt["reply"]["outcome"]["ok"]]
            if len(winners) == 1:
                operation = winners[0]
        elif case == "reply-loss":
            try:
                self.control("arm_reply_loss", voter=first, operation=operation["id"], commit=expected_replay)
                history["unanswered"] = self.apply(operation, first)
            finally:
                history["fault"] = self.control("disarm_reply_loss", voter=first)
        elif case == "outage":
            try:
                self.control("stop_two", survivor=first)
                history["survivor"] = first
                history["samples"] = [self.control("sample", survivor=first)]
                history["before_requests_ns"] = time.time_ns()
                history["reachable"] = self.metadata("probe", first)
                history["unanswered"] = self.apply(operation, first)
                history["outage_read"] = self.snapshot(first, operation["id"])
                history["after_requests_ns"] = time.time_ns()
                history["samples"].append(self.control("sample", survivor=first))
            finally:
                self.control("restore")
        elif case == "leader":
            probes = [self.metadata("probe", voter)["outcome"]["value"] for voter in self.voters]
            leaders = [p["voter"] for p in probes if p["leader"] == p["header"]["member_id"]]
            if len(leaders) != 1:
                raise ValueError("could not find exactly one old leader")
            old = leaders[0]
            history["before"] = self.metadata("probe", old)
            try:
                self.control("isolate_leader", voter=old)
                history["isolated_grant"] = self.apply(operation, old)
                history["isolated_read"] = self.snapshot(old, operation["id"])
                for voter in self.voters:
                    if voter == old:
                        continue
                    probe = self.metadata("probe", voter)
                    p = probe["outcome"].get("value", {})
                    if p and p["leader"] == p["header"]["member_id"]:
                        history["after"] = probe
                        history["grant"] = self.apply(operation, voter)
                        break
            finally:
                self.control("restore")
        elif case == "watch":
            cursor = history["prior"]["outcome"]["value"]["header"]["revision"]
            history["grant"] = self.apply(operation, second)
            revision = history["grant"]["outcome"]["value"]["creation_revision"]
            self.control("compact", voter=second, revision=revision)
            history["rebuild"] = self.metadata("reconcile", first, "--after", cursor)

        if case in {"reply-loss", "outage"}:
            if case == "reply-loss":
                history["expected_replay"] = expected_replay
            history["retry"] = self.apply(operation, second)
            mismatch = {**operation, "action": {**operation["action"], "assignment": "other-task"}}
            history["mismatch"] = self.apply(mismatch, first, basename="mismatched-retry")

        history["cold"] = self.cold(operation)
        if case == "watch":
            rebuilt = history["rebuild"]["outcome"]["value"]
            after = rebuilt["readback"]["header"]["revision"]
            claim = operation["action"]
            ack = self.operation("ack-a", "acknowledge", worker=claim["worker"],
                                 epoch=claim["epoch"], assignment=claim["assignment"])
            history["ack"] = self.apply(ack, second)
            history["suffix"] = self.metadata("reconcile", first, "--after", after)
            history["ack_replay"] = self.apply(ack, first)
            history["ack_final"] = self.snapshot(first, operation["id"])
        if self.digest() != self.build:
            raise ValueError("AF binary changed during qualification")
        history["binary_sha256"] = self.build
        # Endpoint and identity evidence belongs in private scratch. Omit even credential paths.
        history["profile"] = {k: v for k, v in self.profile.items() if k != "tls"}
        (self.root / "history.json").write_text(json.dumps(history, indent=2) + "\n", encoding="utf-8")
        return history


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("context")
    parser.add_argument("config", type=Path, help="explicit XDG_CONFIG_HOME containing profile and TLS references")
    parser.add_argument("output", type=Path, help="new private trial directory")
    parser.add_argument("--case", required=True, choices=["race", "reply-loss", "outage", "leader", "watch"])
    parser.add_argument("--fault-hook", type=Path, help="operator-provided disposable-lab supervisor hook")
    parser.add_argument("--expect-replay", action="store_true")
    args = parser.parse_args()
    if args.case != "race" and args.fault_hook is None:
        print(json.dumps({"case": args.case, "verdict": "unsupported", "reason": "missing supervisor fault hook"}))
        return 2
    if args.expect_replay and args.case != "reply-loss":
        parser.error("--expect-replay applies to --case reply-loss")
    trial = Trial(args.binary.resolve(), args.context, args.output.resolve(), args.config.resolve(),
                  args.fault_hook.resolve() if args.fault_hook else None)
    trial.run(args.case, args.expect_replay)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
