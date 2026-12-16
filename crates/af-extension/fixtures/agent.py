"""Synthetic process fixture for the host's closed transport."""
import array
import json
import os
import socket
import struct
import sys
import time

mode = sys.argv[1]
channel = None
if mode.startswith("suspend_"):
    assert sys.argv[2:] == ["--rpc-fd", "0"]
    reader = writer = os.fdopen(0, "r+b", buffering=0)
elif sys.argv[2:] == ["--rpc-fd", "0"]:
    channel = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM, 0, fileno=0)
    wire = os.fdopen(os.dup(channel.fileno()), "r+b", buffering=0)
    reader = writer = wire
else:
    reader, writer = sys.stdin.buffer, sys.stdout.buffer


def read():
    size = struct.unpack(">I", read_exact(4))[0]
    return json.loads(read_exact(size))


def read_exact(size):
    data = bytearray()
    while len(data) < size:
        chunk = reader.read(size - len(data))
        assert chunk
        data.extend(chunk)
    return data


def write(method, params):
    body = json.dumps({"method": method, "params": params}).encode()
    packet = memoryview(struct.pack(">I", len(body)) + body)
    while packet:
        packet = packet[writer.write(packet):]
    writer.flush()


hello = read()["params"]
if mode == "wrong_nonce":
    hello["launch_nonce"] = "wrong"
write("hello", hello)
request = read()
if mode.startswith("suspend_"):
    assert request["method"] == ("call" if mode == "suspend_sync" else "suspend/initiate")
    if mode != "suspend_sync":
        assert request["params"] == {
            "call": {"operation": "fixture.read@1", "arguments": {}, "mounts": [], "permits": []},
            "host_wait_token": "wt1-fixture",
            "idempotency_key": "fixture-effect",
            "deadline_anchor_utc_hi_ms": 1234,
        }
    if mode == "suspend_complete":
        write("result", "completed")
    elif mode == "suspend_invalid":
        write("result", 42)
    else:
        write("suspend/pending", None)
    sys.exit(0)
call = request["params"]
if mode == "timeout":
    time.sleep(60)
if mode == "error":
    print("Authorization: Bearer ghp_synthetic", file=sys.stderr)
    write("error", "Authorization: Bearer ghp_synthetic")
    sys.exit(1)
if mode in ("descriptor", "benchmark"):
    mount, = call["mounts"]
    assert mount["transport"] == {
        "kind": "unix_scm_rights_fd", "ancillary_index": 0, "verified_ro": True,
    }
    descriptors = array.array("i")
    marker, control, flags, _ = channel.recvmsg(1, socket.CMSG_SPACE(descriptors.itemsize))
    assert marker == b"M" and not flags & socket.MSG_CTRUNC
    (level, kind, data), = control
    assert (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
    descriptors.frombytes(data)
    fd, = descriptors
    try:
        try:
            os.write(fd, b"unapproved write")
        except OSError:
            pass
        else:
            raise AssertionError("mounted descriptor allowed a write")
        write("result", os.pread(fd, mount["size_bytes"], 0).decode())
    finally:
        os.close(fd)
elif mode == "mount":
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
elif mode.startswith("watch_"):
    outcome = {
        "watch_completed": {"status": "completed", "value": "original value"},
        "watch_failed": {"status": "read_failed"},
        "watch_invalid": {"status": "completed", "value": 42},
        "watch_malformed": {"status": "read_failed", "value": 42},
    }[mode]
    write("watch.result@1", {"outcome": outcome, "usage": {"cost_microusd": 4, "tokens": 2}})
elif mode == "durable_completed":
    assert request["method"] == "afl/connector-reconcile@1"
    write("afl/connector-completed@1", {
        "identity": request["params"]["identity"],
        "result": "original value",
        "usage": {"cost_microusd": 17, "tokens": 12},
    })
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
# Benchmark evaluators exit after emitting the result.
if mode != "benchmark":
    assert not reader.read(1)
