"""Synthetic process fixture for the host's closed transport."""
import json
import struct
import sys
import time


def read():
    size = struct.unpack(">I", sys.stdin.buffer.read(4))[0]
    return json.loads(sys.stdin.buffer.read(size))


def write(method, params):
    body = json.dumps({"method": method, "params": params}).encode()
    sys.stdout.buffer.write(struct.pack(">I", len(body)) + body)
    sys.stdout.buffer.flush()


hello = read()["params"]
mode = sys.argv[1]
if mode == "wrong_nonce":
    hello["launch_nonce"] = "wrong"
write("hello", hello)
call = read()["params"]
if mode == "timeout":
    time.sleep(60)
if mode == "error":
    print("Authorization: Bearer ghp_synthetic", file=sys.stderr)
    write("error", "Authorization: Bearer ghp_synthetic")
    sys.exit(1)
if mode == "mount":
    mount, = call["mounts"]
    assert mount["transport"]["kind"] == "broker_artifact_stream"
    reference = mount["transport"]["artifact_ref"]
    write("req.read_artifact", "unadmitted")
    assert read()["params"] == {"status": "denied"}
    write("req.read_artifact", reference)
    reply = read()["params"]
    assert reply["status"] == "ok"
    write("result", bytes(reply["bytes"]).decode())
elif mode == "invalid":
    write("result", 42)
else:
    assert call["operation"] == "fixture.read@1"
    write("req.consume_permit", "forged")
    assert read()["params"] == {"status": "denied"}
    token, = call["permits"]
    write("req.consume_permit", token)
    allowed = read()["params"]
    write("req.consume_permit", token)
    assert read()["params"] == {"status": "denied"}
    write("result", allowed["body"])
assert not sys.stdin.buffer.read(1)
