"""A local control-api transport fixture with the broker's observed JSON wire shapes."""
import json
import os
from pathlib import Path
import sys
import time


def reply(body, status=200):
    reply_raw(json.dumps(body), status)


def reply_raw(raw_body, status=200):
    print(raw_body)
    print(status, end="")


def write(path, value):
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(value))
    temp.replace(path)


def main():
    root = Path(sys.argv[1])
    if sys.argv[2] == "--disk-proof":
        assert sys.argv[3:] == ["600", "task-600", "d"]
        if not (root / "disk-observable").exists():
            raise SystemExit(75)
        print((root / "backing-disk.json").read_text())
        return
    assert sys.argv[3:7] == ["--noproxy", "*", "--write-out", r"\n%{http_code}"]
    route = sys.argv[2].removeprefix("http://localhost")
    args = sys.argv[7:]
    state = root / "broker-state.json"
    saved = json.loads(state.read_text()) if state.exists() else {}
    with (root / "wire.log").open("a") as log:
        log.write(route + " " + " ".join(args) + "\n")

    if route == "/pools":
        assert not args
        reply({"static": [], "dynamic": ["task-600"] if saved else [],
               "release": "explicit",
               "available": [{"node": "a", "cpu_ids": [0], "ram_gib": 2, "ssd_gib": 8}]})
    elif route == "/dynamic/allocations" and not args:
        reply([saved["vm"]] if saved else [])
    elif route == "/dynamic/plan":
        assert args == ["--request", "POST", "--header", "Content-Type: application/json",
                        "--data-binary", "@-"]
        spec = json.load(sys.stdin)
        assert set(spec) == {"task", "vcpus", "ram_gib", "ssd_gib"}
        assert (spec["vcpus"], spec["ram_gib"], spec["ssd_gib"]) == (1, 2, 8)
        reply({**spec, "node": "a", "cpu_ids": [0]})
    elif route == "/dynamic/allocations":
        assert args[0] == "--header" and args[1].startswith("Idempotency-Key: ")
        key = args[1].split(": ", 1)[1]
        assert args[2:] == ["--request", "POST", "--header", "Content-Type: application/json",
                            "--data-binary", "@-"]
        spec = json.load(sys.stdin)
        assert set(spec) == {"task", "vcpus", "ram_gib", "ssd_gib"}
        assert spec["task"] == key
        journal = json.loads((root / "journal/journal.json").read_text())
        record, = journal["allocations"].values()
        assert record["broker_key"] == key and record["phase"] == "create_pending"
        assert record["approved_by"] == "first" and record["lifecycle_owner"] == "pve-fixture"
        if saved:
            if key != saved["key"]:
                reply({"error": "Unsettled provisioning operation requires inspection"}, 409)
            elif spec != saved["spec"]:
                reply({"error": "Key already used with another request"}, 409)
            else:
                if (root / "uncertain").exists():
                    body = {**saved["vm"], "state": "needs-review", "power": "running"}
                    write(root / "uncertain-reply.json", {"status": 200, "body": body})
                    reply(body)
                elif (raw := root / "create-response.raw.json").exists():
                    reply_raw(raw.read_text())
                else:
                    fields = root / "create-response-fields.json"
                    body = {**saved["vm"], **(json.loads(fields.read_text()) if fields.exists() else {})}
                    if (root / "incomplete-create-identity").exists():
                        del body["vmid"]
                    reply(body)
        else:
            # Actual placement may drift between the plan and create.
            vm = {"vmid": 600, "name": "task-600", "node": "d", "power": "running",
                  "state": "allocated", "task": spec["task"]}
            write(root / "backing-disk.json", {"vmid": 600, "name": "task-600", "retained_disk_gib": 8})
            write(state, {"vm": vm, "key": key, "spec": spec})
            with (root / "create-effects.log").open("a") as effects:
                effects.write(json.dumps(vm) + "\n")
            (root / "create-committed").touch()
            limit = time.monotonic() + 8
            while (root / "hold-create").exists() and time.monotonic() < limit:
                time.sleep(0.02)
            raise SystemExit(75)  # First create reply is lost.
    elif route == "/dynamic/allocations/600":
        assert not args
        hold = root / "hold-observation"
        if hold.exists():
            write(root / "observing-controller.json", os.getppid())
            limit = time.monotonic() + 8
            while hold.exists() and time.monotonic() < limit:
                time.sleep(0.02)
            raise SystemExit(75)
        vm = saved["vm"]
        if (root / "foreign-identity").exists():
            vm["task"] = "another-operation"
        dimensions = root / "observed-dimensions.json"
        if dimensions.exists():
            vm.update(json.loads(dimensions.read_text()))
        reply(vm)
    elif route == "/dynamic/allocations/600/release":
        assert args == ["--request", "POST"]
        journal = json.loads((root / "journal/journal.json").read_text())
        record, = journal["allocations"].values()
        assert record["phase"] == "release_pending"
        assert record["release"]["approved_by"] == "second"
        assert saved["vm"]["state"] == "allocated"
        saved["vm"].update(power="stopped", state="released")
        write(state, saved)
        raise SystemExit(75)  # Persist shutdown before simulating a lost reply.
    else:
        raise AssertionError(route)


if __name__ == "__main__":
    main()
