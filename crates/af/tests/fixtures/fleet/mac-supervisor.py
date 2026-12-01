"""Disposable supervisor wire fixture for the Apple silicon CLI integration case."""

import hashlib
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
request = json.load(sys.stdin)
command = request["command"]
journal = root / "controller" / "mac-journal.json"
guest_file = root / "guest.json"
kind = command["kind"]
assert request["schema"] == "af/mac-supervisor-request@2"
(root / "supervisor-request.json").write_text(json.dumps(request))
if kind == "verify":
    (root / "supervisor-verify-request.json").write_text(json.dumps(request))


def sha(character):
    return "sha256:" + character * 64


def archived(allocation):
    assert allocation.startswith("sha256:")
    digest = allocation.removeprefix("sha256:")
    assert len(digest) == 64 and all(ch in "0123456789abcdef" for ch in digest)
    return root / ("released-" + digest + ".json")


if kind == "check":
    outcome = {"kind": "unavailable"} if guest_file.exists() else {
        "kind": "ready", "spec": dict(command["spec"], storage_identity=sha("d")),
    }
elif kind == "ensure":
    allocation = command["allocation"]
    record = json.loads(journal.read_text())["allocations"][allocation]
    assert record["phase"] == "create_pending"
    assert record["spec"] == command["spec"]
    assert not guest_file.exists(), "create ran twice"
    assert not archived(allocation).exists(), "create resurrected a released guest"
    guest_file.write_text(json.dumps({
        "id": allocation, "guest": "sha256:" + hashlib.sha256(allocation.encode()).hexdigest(),
    }))
    # The state change reached the fixture and the acknowledgement was lost.
    sys.exit(97)
elif kind in ("observe", "verify") and not (root / "unavailable").exists():
    archive = archived(command["allocation"])
    released = archive.exists()
    source = archive if released else guest_file
    guest = json.loads(source.read_text()) if source.exists() else None
    if (guest is None or command["allocation"] != guest["id"]
            or (kind == "verify" and (released or (root / "wrong-boot").exists()
                                     or command["boot_digest"] != (root / "boot-digest").read_text()))):
        print(json.dumps({
            "schema": "af/mac-supervisor-response@1", "outcome": {"kind": "unavailable"},
        }))
        sys.exit(0)
    spec = json.loads(journal.read_text())["allocations"][guest["id"]]["spec"]
    session = {
        "id": sha("f") if (root / "superseded").exists() else sha("e"),
        "os": "linux" if (root / "wrong-os").exists() else "macos",
        "arch": "aarch64",
        "runtime": (root / "runtime-digest").read_text(),
    }
    outcome = {"kind": "observed", "observation": {
        "allocation": guest["id"], "guest": guest["guest"],
        **{key: spec[key] for key in (
            "host", "policy", "storage_identity", "image_digest", "hardware_model_digest",
            "guest_disk_bytes", "auxiliary_bytes", "staging_bytes",
        )},
        "vcpu": spec["footprint"]["vcpu"], "ram_bytes": spec["footprint"]["ramGiB"] << 30,
        "disk_used_bytes": 3 << 30, "running": not released, "released": released,
        "session": None if released else session,
    }}
elif kind == "stop":
    archive = archived(command["allocation"])
    source = archive if archive.exists() else guest_file
    guest = json.loads(source.read_text())
    assert command["allocation"] == guest["id"] and command["guest"] == guest["guest"]
    record = json.loads(journal.read_text())["allocations"][guest["id"]]
    assert record["phase"] == "release_pending"
    if source == guest_file:
        guest_file.rename(archive)
        sys.exit(97)
    outcome = {"kind": "accepted"}
else:
    outcome = {"kind": "unavailable"}

print(json.dumps({"schema": "af/mac-supervisor-response@1", "outcome": outcome}))
