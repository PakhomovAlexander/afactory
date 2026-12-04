"""Serve the offline artifact and Mac SSH fixture without loading the trial judge."""

import base64
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
import artifact_receipts as receipts  # noqa: E402


def sign(private, domain, message):
    signed = subprocess.run(["ssh-keygen", "-Y", "sign", "-n", domain, "-f", private, "-"],
                            input=message, timeout=5, check=True, capture_output=True)
    return base64.b64encode(signed.stdout).decode("ascii")


def replica_wire(root, args):
    """SSH substitute for client testing. Physical placement and fsync are live lab evidence."""
    if args[-2] == "mac.invalid":
        return mac_wire(root, Path(args[args.index("-i") + 1]), args[-1])
    assert args[-3] == "--" and args[-1] == "af-artifact-v1"
    assert "StrictHostKeyChecking=yes" in args and "IdentitiesOnly=yes" in args
    node = args[-2].split(".")[0]
    volume = root / node
    assert args[:2] == ["-F", "/dev/null"]
    assert "GlobalKnownHostsFile=/dev/null" in args and "HostKeyAlias=af-artifact-target" in args
    known_hosts = next(arg for arg in args if arg.startswith('UserKnownHostsFile="'))
    host_key = " ".join((volume / "host.pub").read_text(encoding="utf-8").split()[:2])
    assert Path(known_hosts.removeprefix('UserKnownHostsFile="').removesuffix('"')).read_text(
        encoding="utf-8") == f"af-artifact-target {host_key}\n"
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


def mac_wire(root, identity, command):
    inventory = json.loads((root / "mac-workers.json").read_text(encoding="utf-8"))
    if identity.read_bytes() == (root / "mac-reader").read_bytes():
        replies = {
            "control-api http://localhost/pools": {
                "static": [], "dynamic": [], "release": "explicit", "available": [],
            },
            "control-api http://localhost/dynamic/allocations": [],
            "af cluster mac-status-v1": inventory,
        }
        if command in replies:
            print(json.dumps(replies[command]))
            return 0
    if (command != "af cluster mac-execution-v1"
            or identity.read_bytes() != (root / "guest-key").read_bytes()):
        return 77
    request = json.load(sys.stdin)
    worker = inventory["workers"][0]["worker"]
    if (request["schema"] != "af/mac-execution-request@1"
            or request["scope"] != inventory["scope"]
            or request["worker"] != worker
            or (root / "mac-superseded").exists()):
        return 77
    print(json.dumps(inventory))
    return 0


if __name__ == "__main__":
    raise SystemExit(replica_wire(Path(sys.argv[1]), sys.argv[2:]))
