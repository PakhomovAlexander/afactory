"""Independent byte and signature checks for a native artifact qualification trial."""

import base64
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

CONTENT_DOMAIN = b"review.kernel/content-id/v1\0"
SIGNING_DOMAIN = "af.cluster-artifact.receipt.v1"
OBJECT_FIELDS = ("cluster", "generation", "namespace", "version", "content_id", "length")
PLACEMENT_FIELDS = ("replica", "incarnation", "host", "domain", "provider_disk",
                    "backing_uuid", "guest_device")


def content_id(payload):
    return "sha256:" + hashlib.sha256(CONTENT_DOMAIN + payload).hexdigest()


def signed_bytes(obj, placement):
    return json.dumps(
        [SIGNING_DOMAIN, {name: obj[name] for name in OBJECT_FIELDS},
         {name: placement[name] for name in PLACEMENT_FIELDS}],
        ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def verify(record, topology, payload, version):
    if record["schema"] != "af/cluster-artifact-version@1":
        raise ValueError("unexpected artifact record schema")
    obj = record["object"]
    if (obj["version"], obj["content_id"], obj["length"]) != (version, content_id(payload), len(payload)):
        raise ValueError("incorrect physical version or raw bytes")
    state = record["state"]
    if state["kind"] != "committed" or not 2 <= len(state["receipts"]) <= 3:
        raise ValueError("no durable receipt quorum")

    hosts, domains, disks, keys = set(), set(), set(), set()
    for replica, signature in state["receipts"].items():
        endpoint = topology["replicas"][replica]
        placement = endpoint["placement"]
        if placement["replica"] != replica:
            raise ValueError("receipt replica differs from its pin")
        hosts.add(placement["host"])
        domains.add(placement["domain"])
        disks.add(placement["backing_uuid"])
        keys.add(endpoint["signing_key"])
        verify_signature(endpoint["signing_key"], signature, signed_bytes(obj, placement))
    if any(len(ids) != len(state["receipts"]) for ids in (hosts, domains, disks, keys)):
        raise ValueError("aliased physical placement")


def verify_signature(key, signature, message):
    with tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        allowed = scratch / "allowed"
        allowed.write_text(f"replica {key}\n", encoding="utf-8")
        encoded = scratch / "signature"
        encoded.write_bytes(base64.b64decode(signature, validate=True))
        result = subprocess.run(["ssh-keygen", "-Y", "verify", "-n", SIGNING_DOMAIN, "-I",
                                 "replica", "-f", allowed, "-s", encoded], input=message,
                                check=False, capture_output=True, timeout=5)
    if result.returncode:
        raise ValueError("independent signature verification failed")
