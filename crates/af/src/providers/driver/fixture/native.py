#!/usr/bin/python3
"""Local CLI fixture for registration, app-server probes, and one typed Task reply."""

import json
import pathlib
import sys

args = sys.argv[1:]
if args == ["exec", "--help"]:
    print(HELP_FLAGS)
elif args == ["--version"]:
    print("fixture-cli 1.0.0")
elif args == ["login", "status"]:
    print("Logged in using ChatGPT", file=sys.stderr)
elif args == ["app-server"]:
    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request:
            continue
        result = {
            "initialize": {},
            "account/read": {"account": {"type": "chatgpt", "email": "fixture@example.test"}},
            "model/list": {"data": [{
                "id": "gpt-6.2-sol",
                "supportedReasoningEfforts": [{"reasoningEffort": "medium"}],
            }]},
        }[request["method"]]
        print(json.dumps({"id": request["id"], "result": result}), flush=True)
elif args[0] == "exec":
    request = sys.stdin.read()
    if request == ADMISSION_PROBE:
        message = "OK"
    else:
        captured = json.loads(request)
        if "$defs" in captured["output_schemas"]["capitalized"]:
            assert "--output-schema" not in args
        else:
            schema = pathlib.Path(args[args.index("--output-schema") + 1])
            assert "capitalized" in json.loads(schema.read_text())["properties"]["outputs"]["properties"]
        note = captured["inputs"]["note"][0]
        message = json.dumps({
            "schema": "af.worker-reply/1",
            "outputs": {"capitalized": [{
                "source_artifact_ids": [note["artifact_id"]],
                "text": note["payload"]["text"].upper(),
            }]},
        })
    pathlib.Path(args[args.index("-o") + 1]).write_text(message)
    print(json.dumps({"type": "thread.started", "thread_id": "fixture"}))
    print(json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": message}}))
    print(json.dumps({"type": "turn.completed", "usage": {
        "input_tokens": 3,
        "cached_input_tokens": 0,
        "output_tokens": 2,
    }}))
else:
    sys.exit(64)
