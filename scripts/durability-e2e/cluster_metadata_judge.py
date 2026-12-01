"""Check AF metadata histories independently of the driver and its transport."""

import argparse
import hashlib
import json
from pathlib import Path


class Rejected(ValueError):
    pass


class Incomplete(ValueError):
    pass


def require(condition, message):
    if not condition:
        raise Rejected(message)


def success(receipt, command):
    require(receipt["schema"] == "af/cluster-metadata@4", "wrong AF reply schema")
    require(receipt["command"] == command, "wrong AF command")
    outcome = receipt["outcome"]
    require(outcome["ok"] is True, f"{command} was refused")
    return outcome["value"]


def at_voter(profile, observed, voter=None):
    require(observed["voter"] in profile["voters"], "unknown voter")
    if voter is not None:
        require(observed["voter"] == voter, "wrong endpoint")
    header = observed["header"]
    require(header["cluster_id"] == profile["cluster_id"], "wrong cluster")
    require(header["member_id"] == profile["voters"][observed["voter"]]["member_id"], "wrong member")
    require(int(header["revision"]) > 0 and int(header["raft_term"]) > 0, "invalid native header")
    return observed


def value(profile, receipt, command, voter=None):
    return at_voter(profile, success(receipt, command), voter)


def refused(receipt, command, *codes):
    require(receipt["schema"] == "af/cluster-metadata@4" and receipt["command"] == command,
            "wrong refusal command")
    outcome = receipt["outcome"]
    require(outcome["ok"] is False and outcome["error"] in codes, "unexpected authority or refusal")


def immutable(record, revision, name):
    require(record["mod_revision"] == revision and record["create_revision"] == revision
            and record["version"] == "1", f"{name} was rewritten")


def distinct(profile):
    voters = list(profile["voters"].values())
    require(len(voters) == 3, "expected three voters")
    for field in ("member_id", "endpoint", "physical_host", "failure_domain"):
        require(len({v[field] for v in voters}) == 3, f"aliased voter {field}")


def claim_state(profile, snapshot, expected, creation, floor):
    action = expected["action"]
    require(snapshot["generation"] == expected["generation"], "wrong readback generation")
    require(int(snapshot["header"]["revision"]) >= floor, "readback predates predecessor")
    capacity = snapshot["capacity"]
    require(capacity["value"]["slots"] == profile["slots"] - 1
            and capacity["value"]["budget"] == profile["budget"] - action["budget"],
            "missing or double capacity debit")
    require(capacity["mod_revision"] == creation, "capacity was rewritten after claim")
    require(len(snapshot["pending"]) == 1, "extra or missing pending obligation")
    pending = snapshot["pending"][0]
    immutable(pending, creation, "pending")
    require(pending["value"] == {
        "schema": "af/cluster-dispatch@3", "operation": expected["id"],
        "assignment": action["assignment"], "worker": action["worker"],
        "epoch": action["epoch"], "budget": action["budget"],
    }, "wrong durable dispatch")


def readbacks(profile, snapshots, expected, creation, floor, missing):
    require(isinstance(snapshots, dict), "invalid cold endpoint readbacks")
    require(snapshots.keys() <= profile["voters"].keys(), "unexpected cold endpoint readback")
    if snapshots.keys() != profile["voters"].keys():
        missing.append("missing cold endpoint readback")
    final = []
    for voter, receipt in snapshots.items():
        snapshot = value(profile, receipt, "snapshot", voter)
        claim_state(profile, snapshot, expected, creation, floor)
        require(snapshot["receipt"]["value"] == expected, "wrong durable operation")
        immutable(snapshot["receipt"], creation, "operation")
        final.append(snapshot)
    return final


def witness(samples, profile, survivor, before, after, missing):
    require(isinstance(samples, list), "invalid outage service-state witnesses")
    require(len(samples) <= 2, "extra outage service-state witness")
    for sample in samples:
        require(sample["voters"].keys() == profile["voters"].keys(), "missing voter witness")
        boots = set()
        for name, entry in sample["voters"].items():
            require(entry["host"] == profile["voters"][name]["physical_host"], "wrong witnessed host")
            require(entry["boot_id"] and entry["boot_id"] not in boots, "reused guest boot")
            boots.add(entry["boot_id"])
            require(entry["running"] is (name == survivor), "incorrect outage state")
            require(isinstance(entry["activation"], str) and entry["activation"], "missing service activation")
    require(before <= after, "outage not bracketed")
    if samples:
        require(samples[0]["observed_ns"] <= before, "outage not bracketed")
    else:
        missing.append("missing service-state witness before_outage_requests")
    if len(samples) == 2:
        require(after <= samples[1]["observed_ns"], "outage not bracketed")
        require(samples[0]["voters"] == samples[1]["voters"], "service state changed during outage")
    else:
        missing.append("missing service-state witness after_outage_requests")


def check(history):
    missing = []
    profile = history["profile"]
    distinct(profile)
    attach = success(history["attach"], "attach")
    status = success(history["status"], "status")
    require(attach["created"] is True and status["metadata"] == "ready", "metadata setup was not ready")
    initial = at_voter(profile, attach["readback"])
    ready = at_voter(profile, status["readback"])
    require(initial["generation"] == ready["generation"] == profile["generation"], "wrong setup generation")
    require(int(ready["header"]["revision"]) >= int(initial["header"]["revision"]),
            "status predates attachment")
    require(initial["capacity"] == ready["capacity"] and initial["pending"] == ready["pending"] == []
            and ready["capacity"]["value"]["slots"] == profile["slots"]
            and ready["capacity"]["value"]["budget"] == profile["budget"]
            and ready["capacity"]["value"]["epochs"] == {}, "metadata setup did not start empty")
    case = history["case"]
    if case == "race":
        refused(history["budget"], "apply", "budget_exhausted")
        refused(history["stale"], "apply", "stale_epoch")
        require(len(history["contenders"]) == 2, "missing concurrent contender")
        first, second = history["contenders"]
        require(first["voter"] in profile["voters"] and second["voter"] in profile["voters"]
                and first["voter"] != second["voter"], "claimants share an endpoint")
        require(first["request"]["action"]["worker"] != second["request"]["action"]["worker"],
                "claimants share a worker")
        require(first["started_ns"] < second["ended_ns"] and second["started_ns"] < first["ended_ns"],
                "last-slot claims did not overlap")
        successes = [entry for entry in history["contenders"] if entry["reply"]["outcome"]["ok"]]
        require(len(successes) == 1, "expected exactly one last-slot winner")
        winner = successes[0]
        for loser in history["contenders"]:
            if loser is not winner:
                refused(loser["reply"], "apply", "capacity_exhausted")
        operation = winner["request"]
        applied = value(profile, winner["reply"], "apply", winner["voter"])
        require(applied["replayed"] is False, "first grant is a replay")
    elif case in {"reply-loss", "outage"}:
        if case == "outage":
            probe = value(profile, history["reachable"], "probe", history["survivor"])
            require(probe["build"] == profile["etcd_version"], "unexpected server build")
            refused(history["unanswered"], "apply", "ambiguous", "unavailable")
            refused(history["outage_read"], "snapshot", "unavailable")
            witness(history.get("samples", []), profile, history["survivor"],
                    history["before_requests_ns"], history["after_requests_ns"], missing)
        else:
            refused(history["unanswered"], "apply", "ambiguous")
            fault = history["fault"]
            require(fault["operation"] == history["request"]["id"]
                    and fault["forwarded"] is history["expected_replay"], "lost reply fault was not witnessed")
        refused(history["mismatch"], "apply", "retry_mismatch")
        operation = history["request"]
        applied = value(profile, history["retry"], "apply")
        require(type(applied["replayed"]) is bool, "missing retry outcome")
        if case == "reply-loss":
            require(applied["replayed"] is history["expected_replay"], "wrong unanswered proposal outcome")
            if fault["forwarded"]:
                require(fault["revision"] == applied["creation_revision"], "retry changed witnessed revision")
    elif case == "leader":
        before = value(profile, history["before"], "probe")
        require(before["leader"] == before["header"]["member_id"], "fault target was not the old leader")
        refused(history["isolated_grant"], "apply", "unavailable", "ambiguous")
        refused(history["isolated_read"], "snapshot", "unavailable")
        after = value(profile, history["after"], "probe")
        require(int(after["header"]["raft_term"]) > int(before["header"]["raft_term"])
                and after["leader"] == after["header"]["member_id"]
                and after["leader"] != before["leader"], "no independently observed new leader")
        operation = history["request"]
        applied = value(profile, history["grant"], "apply", after["voter"])
        require(int(applied["header"]["raft_term"]) >= int(after["header"]["raft_term"]),
                "grant predates failover")
    elif case == "watch":
        operation = history["request"]
        applied = value(profile, history["grant"], "apply")
        prior = value(profile, history["prior"], "snapshot")
        rebuild = success(history["rebuild"], "reconcile")
        snapshot = at_voter(profile, rebuild["readback"], prior["voter"])
        require(rebuild["wake"] == "compacted"
                and rebuild["watch_start"] == int(prior["header"]["revision"]) + 1
                and rebuild["compact_revision"] > rebuild["watch_start"], "missing compaction cancellation")
        require(rebuild["next_watch_revision"] == int(snapshot["header"]["revision"]) + 1,
                "wrong suffix cursor")
        ack = value(profile, history["ack"], "apply")
        ack_replay = value(profile, history["ack_replay"], "apply")
        require(ack["operation"]["action"]["kind"] == "acknowledge"
                and ack["replayed"] is False and ack_replay["replayed"] is True
                and ack["operation"] == ack_replay["operation"]
                and ack["creation_revision"] == ack_replay["creation_revision"],
                "acknowledgement was applied more than once")
        suffix = success(history["suffix"], "reconcile")
        suffix_state = at_voter(profile, suffix["readback"], prior["voter"])
        require(suffix["watch_start"] == rebuild["next_watch_revision"] and suffix["wake"] == "changed",
                "suffix watch missed a durable change")
        final = value(profile, history["ack_final"], "snapshot")
        require(int(suffix_state["header"]["revision"]) >= int(ack["creation_revision"]),
                "suffix readback predates acknowledgement")
        require(final["pending"] == suffix_state["pending"] == []
                and final["capacity"] == suffix_state["capacity"] == snapshot["capacity"],
                "dispatch acknowledgement changed exposure")
    else:
        raise Rejected("unknown case")

    creation = applied["creation_revision"]
    read_revision = int(applied["header"]["revision"])
    require(applied["generation"] == operation["generation"] == profile["generation"]
            and applied["operation"] == operation and 0 < int(creation) <= read_revision,
            "grant has wrong operation or revision")
    if applied["replayed"] is False:
        require(int(creation) == read_revision, "first grant has a different creation revision")
    cold = readbacks(profile, history.get("cold", {}), operation, creation, read_revision, missing)
    if case == "leader":
        require(all(int(s["header"]["raft_term"]) >= int(after["header"]["raft_term"]) for s in cold),
                "cold read predates new leader")
    if case == "watch":
        claim_state(profile, snapshot, operation, creation, read_revision)
        require(all(snapshot["pending"] == readback["pending"] for readback in cold),
                "cold rebuild lost pending work without another event")
    if missing:
        raise Incomplete("; ".join(missing))
    return {"case": case, "creation_revision": creation, "voters": sorted(profile["voters"])}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("history", type=Path)
    args = parser.parse_args()
    raw = args.history.read_bytes()
    try:
        result = check(json.loads(raw))
    except Incomplete as error:
        print(json.dumps({"verdict": "incomplete", "reason": str(error)}))
        return 1
    except (ValueError, KeyError, TypeError) as error:
        print(json.dumps({"verdict": "rejected", "reason": str(error)}))
        return 1
    print(json.dumps({"verdict": "passed", "history_sha256": hashlib.sha256(raw).hexdigest(), **result}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
