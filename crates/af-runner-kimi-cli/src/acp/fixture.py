#!/usr/bin/env python3
"""One fake Kimi 2.7.2 session using only stdio and fixture sandbox paths."""

import json
import os
from pathlib import Path
import subprocess
import sys
import time


def receive():
    return json.loads(sys.stdin.readline())


def send(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def request(id, method, **params):
    frame = receive()
    assert frame == {"jsonrpc": "2.0", "id": id, "method": method, "params": params}, frame


def update(**fields):
    send(method="session/update", params={"sessionId": "fixture", "update": fields})


def permission(id, kind, expected, raw, locations=()):
    tool = {"toolCallId": str(id), "title": "fixture tool"}
    update(sessionUpdate="tool_call", **tool, kind=kind)
    update(sessionUpdate="tool_call_update", **tool, rawInput=raw)
    send(
        id=id,
        method="session/request_permission",
        params={
            "sessionId": "fixture",
            "toolCall": {**tool, "locations": [{"path": path} for path in locations]},
            "options": [
                {"kind": "allow_always", "optionId": "always"},
                {"kind": "reject_once", "optionId": "no"},
                {"kind": "allow_once", "optionId": "yes"},
            ],
        },
    )
    response = receive()
    assert response == {
        "jsonrpc": "2.0",
        "id": id,
        "result": {"outcome": {"outcome": "selected", "optionId": expected}},
    }, response


assert sys.argv[1:] == ["acp"]
cwd = Path.cwd()
home = Path(os.environ["HOME"])
profile = Path(os.environ["KIMI_CODE_HOME"])
assert profile == home / ".kimi-code"
assert profile.joinpath("config.toml").is_file()
assert not profile.joinpath("config.toml").is_symlink()
assert profile.joinpath("device_id").read_text() == "device"
assert profile.joinpath("credentials").is_symlink()
assert profile.joinpath("oauth").is_symlink()
case = os.environ["AF_FIXTURE_CASE"]
frame = receive()
assert frame["id"] == 1 and frame["method"] == "initialize"
assert frame["params"]["protocolVersion"] == 1
assert frame["params"]["clientInfo"]["name"] == "af"
assert frame["params"]["clientInfo"]["version"]
assert frame["params"]["clientCapabilities"] == {
    "fs": {"readTextFile": False, "writeTextFile": False},
    "terminal": False,
}
send(id=1, result={"protocolVersion": 1})
request(2, "session/new", cwd=str(cwd), mcpServers=[])
if case == "auth":
    send(id=2, error={"code": -32000, "message": "Authentication required", "data": "secret"})
    sys.exit(0)
send(id=2, result={"sessionId": "fixture"})
request(3, "session/set_model", sessionId="fixture", modelId="kimi-code/k3.1-pro")
send(id=3, result={})
frame = receive()
assert frame["id"] == 4 and frame["method"] == "session/prompt"
assert frame["params"]["sessionId"] == "fixture"
assert frame["params"]["prompt"][0]["type"] == "text"
assert "Worker request:\n" in frame["params"]["prompt"][0]["text"]

if case in {"timeout", "cancel"}:
    # Hold a process-group member over cancellation so successful cleanup also closes its pipes.
    subprocess.Popen(["/bin/sleep", "30"])
    Path("ready").touch()
    frame = receive()
    assert frame == {"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "fixture"}}
    Path("received-cancel").touch()
    time.sleep(30)

permission(101, "read", "yes", {"file_path": "tracked.txt", "offset": 0})
permission(102, "edit", "no", {"path": "../outside"}, ["tracked.txt"])
permission(103, "edit", "no", {"path": "tracked.txt"}, ["escape/outside"])
permission(104, "edit", "no", {"path": "tracked.txt"}, [str(home / ".kimi-code/config.toml")])
permission(105, "move", "no", {"source": "tracked.txt", "destination": "../outside"})
permission(106, "read", "no", {"path": ".kimi-code/private"})
permission(107, "read", "no", {"path": "tracked.txt", "unrecognizedPath": "/outside"})
permission(108, "execute", "no", {"command": "true", "cwd": ".."})
permission(109, "edit", "yes" if case != "checks" else "no", {"path": "new-dir/new.txt"})
permission(110, "edit", "yes" if case != "checks" else "no", {"path": "tracked.txt"})
if case != "checks":
    Path("tracked.txt").write_text("edited")
permission(111, "execute", "yes" if case != "write" else "no", {"command": "true", "cwd": str(cwd)})
if case != "write":
    subprocess.run(["/bin/sh", "-c", "printf checked > checks-ran"], check=True)

update(sessionUpdate="agent_thought_chunk", content={"type": "text", "text": "private"})
for text in ["```json\n", '{"schema":"af.worker-reply/1","outputs":{"report":[', '"answer"]}}\n```']:
    update(sessionUpdate="agent_message_chunk", content={"type": "text", "text": text})
result = {"stopReason": "end_turn"}
if case == "both":
    result["usage"] = {"inputTokens": 5, "outputTokens": 3, "totalTokens": 8}
elif case == "checks":
    result["usage"] = {"inputTokens": -1, "outputTokens": 3, "totalTokens": 2}
send(id=4, result=result)
