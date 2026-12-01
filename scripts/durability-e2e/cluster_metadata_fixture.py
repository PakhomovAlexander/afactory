#!/usr/bin/env python3
"""Offline etcd gateway wire fixture. The native AF client calls this executable as curl."""

import base64
import fcntl
import json
from pathlib import Path
import sys
import time
from urllib.parse import urlsplit


def string(data):
    return base64.b64decode(data).decode()


def field(body, key):
    return string(body[key])


def update(state, body, header):
    rows = state["rows"]
    mutating = any("request_range" not in r for r in body.get("success", []))
    compared = [field(comparison, "key") for comparison in body.get("compare", [])]
    if state.get("expire_read_pin") and any("/operations/" in key for key in compared):
        for key in list(rows):
            if "/artifact-reads/" in key:
                del rows[key]
        state.pop("expire_read_pin")
        state["revision"] += 1
        header["revision"] = str(state["revision"])
    retire = state.get("retire_on_replay")
    if retire and not mutating and any(
        key.endswith("/operations/" + retire["operation"]) for key in compared
    ):
        for part in ("/artifact-index", "/artifact-topology", "/artifact-reads/"):
            assert any(part in key for key in compared), (part, compared)
        index = next(row for key, row in rows.items() if key.endswith("/artifact-index"))
        value = json.loads(field(index, "value"))
        value["versions"][retire["version"]]["state"] = {"kind": "retired"}
        state["revision"] += 1
        header["revision"] = str(state["revision"])
        index.update(value=base64.b64encode(json.dumps(value).encode()).decode(),
                     mod_revision=header["revision"], version=str(int(index["version"]) + 1))
        del state["retire_on_replay"]
    matched = True
    for comparison in body.get("compare", []):
        row = rows.get(field(comparison, "key"), {})
        target = {"MOD": "mod_revision", "VERSION": "version"}[comparison["target"]]
        matched &= comparison[target] == row.get(target, "0")
    if not matched:
        return {"header": header}, False

    fault = state.get("drop")
    if fault:
        targets = [field(request["request_put"], "key") for request in body.get("success", [])
                   if "request_put" in request]
        if "key_prefix" in fault:
            matches = [key for key in targets if key.startswith(fault["key_prefix"])]
        elif "key_suffix" in fault:
            matches = [key for key in targets if key.endswith(fault["key_suffix"])]
        else:
            matches = [key for key in targets if key.endswith("/operations/" + fault["operation"])]
        if not matches:
            fault = None
    if fault and not fault["commit"]:
        state["fault"] = {"operation": fault["operation"], "forwarded": False}
        return {}, True
    if mutating:
        state["revision"] += 1
        header["revision"] = str(state["revision"])
    revision = header["revision"]
    replies = []
    for request in body.get("success", []):
        if "request_range" in request:
            read = request["request_range"]
            assert not read.get("serializable", False)
            key = field(read, "key")
            if "range_end" in read:
                end = field(read, "range_end")
                candidates = [rows[k] for k in sorted(rows) if key <= k < end]
            else:
                candidates = [rows[key]] if key in rows else []
            if read.get("keys_only"):
                candidates = [{**row, "value": ""} for row in candidates]
            limit = int(read.get("limit", 0)) or len(candidates)
            replies.append({"response_range": {"header": {"revision": revision},
                                               "kvs": candidates[:limit], "more": len(candidates) > limit}})
        elif "request_put" in request:
            put = request["request_put"]
            key = field(put, "key")
            old = rows.get(key, {})
            rows[key] = {**put, "mod_revision": revision, "create_revision": old.get("create_revision", revision),
                         "version": str(int(old.get("version", "0")) + 1)}
            if "/pending/" in key:
                state.setdefault("events", []).append(rows[key])
            replies.append({"response_put": {"header": {"revision": revision}}})
        else:
            delete = request["request_delete_range"]
            key = field(delete, "key")
            del rows[key]
            state.setdefault("events", []).append({"key": delete["key"], "mod_revision": revision})
            replies.append({"response_delete_range": {"deleted": "1", "header": {"revision": revision}}})
    if fault:
        assert all(key in rows for key in matches)

        state["fault"] = {"operation": fault["operation"], "forwarded": True, "revision": revision}
        return {}, True
    return {"header": header, "succeeded": True, "responses": replies}, False


def client(state, argv, body):
    # The shim verifies restrictive transport arguments. It simulates gateway responses, not TLS.
    assert argv[0] == "--disable"
    for option, expected in [("--proto", "=https"), ("--noproxy", "*"), ("--tlsv1.2", "--no-buffer")]:
        assert argv[argv.index(option) + 1] == expected
    for option in ["--cacert", "--cert", "--key"]:
        assert Path(argv[argv.index(option) + 1]).exists()
    assert Path(argv[argv.index("--capath") + 1]).is_dir()
    endpoint = urlsplit(argv[-1])
    endpoints = state["voters"]
    voter = next(name for name, v in endpoints.items() if v["endpoint"] == f"https://{endpoint.netloc}")
    header = {"cluster_id": state["cluster_id"], "member_id": endpoints[voter]["member_id"],
              "revision": str(state["revision"]), "raft_term": str(state["term"])}
    if state.get("outage") and state["outage"] != voter:
        return {}, True
    path = endpoint.path
    if path == "/v3/maintenance/status":
        outcome = {"header": header, "version": "3.7.4"}
        if state.get("outage") is None:
            outcome["leader"] = endpoints[state["leader"]]["member_id"]
        return outcome, False
    if state.get("outage") or state.get("isolated") == voter:
        return {}, True
    if path == "/v3/cluster/member/list":
        assert body["linearizable"]
        del header["revision"]  # The etcd v3.7.4 membership RPC omits the KV revision.
        return {"header": header, "members": [
            {"ID": v["member_id"], "name": name, "clientURLs": [v["endpoint"]], "peerURLs": [v["peer_endpoint"]]}
            for name, v in endpoints.items()
        ]}, False
    if path == "/v3/watch":
        start = int(body["create_request"]["start_revision"])
        assert field(body["create_request"], "key").endswith("/pending/")
        if start < state["compact"]:
            identity = {key: value for key, value in header.items() if key != "revision"}
            return {"result": {"header": identity, "canceled": True, "compact_revision": str(state["compact"])}}, False
        events = [{"kv": row} for row in state.get("events", []) if int(row["mod_revision"]) >= start]
        return {"result": {"header": header, "created": True, "events": events}}, False
    if path == "/v3/lease/grant":
        lease = state.get("last_lease", 0) + 1
        state["last_lease"] = lease
        return {"header": header, "ID": str(lease), "TTL": str(body["TTL"])}, False
    if path == "/v3/lease/revoke":
        for key, row in list(state["rows"].items()):
            if row.get("lease") == body["ID"]:
                del state["rows"][key]
                state["revision"] += 1
        return {"header": {**header, "revision": str(state["revision"])}}, False
    assert path == "/v3/kv/txn"
    if state.get("mac_rbac"):
        token = next(
            (Path(arg[1:]).read_text(encoding="utf-8").strip()
             for i, arg in enumerate(argv) if i and argv[i - 1] == "--header"
             and arg.startswith("@")), "",
        )
        for request in body.get("success", []):
            for operation, row in request.items():
                if operation == "request_range":
                    continue
                key = field(row, "key")
                if "/mac-workers/" in key and token != "Authorization: mac-epoch-writer":
                    return {"message": "permission denied"}, "403"
                if "/mac-assignments/" in key and token != "Authorization: mac-dispatcher":
                    return {"message": "permission denied"}, "403"
    return update(state, body, header)


def control(state, step, body):
    if step == "arm_reply_loss":
        state["drop"] = body
    elif step == "disarm_reply_loss":
        state.pop("drop")
        return state.pop("fault")
    elif step == "stop_two":
        state["outage"] = body["survivor"]
    elif step == "restore":
        state.pop("outage", None)
        state.pop("isolated", None)
    elif step == "sample":
        return {"observed_ns": time.time_ns(), "voters": {
            name: {"host": v["physical_host"], "boot_id": f"boot-{name}",
                   "running": name == state["outage"], "activation": f"fixture-activation-{name}"}
            for name, v in state["voters"].items()
        }}
    elif step == "isolate_leader":
        state["isolated"] = body["voter"]
        state["term"] += 1
        state["leader"] = next(v for v in state["voters"] if v != body["voter"])
    elif step == "compact":
        state["compact"] = int(body["revision"])
    else:
        raise ValueError(step)
    return {}


def main():
    path = Path(sys.argv[0]).resolve().with_suffix(".json")
    body = json.load(sys.stdin)
    with path.open("r+", encoding="utf-8") as stream:
        fcntl.flock(stream, fcntl.LOCK_EX)
        state = json.load(stream)
        if sys.argv[1].startswith("--"):
            result, timeout = client(state, sys.argv[1:], body)
        else:
            result, timeout = control(state, sys.argv[1], body), False
        stream.seek(0)
        json.dump(state, stream)
        stream.truncate()
    if sys.argv[1].startswith("--"):
        if timeout == "403":
            print(json.dumps(result) + "\n403", end="")
            return 0
        if timeout:
            print("\n000", end="")
            return 28
        print(json.dumps(result) + "\n200", end="")
    else:
        print(json.dumps(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
