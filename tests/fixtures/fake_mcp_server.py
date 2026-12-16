import json
import os
import sys
import time

mode = sys.argv[1]
log_path = sys.argv[2]


def log(line):
    with open(log_path, "a") as handle:
        handle.write(line + "\n")


def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def read():
    while True:
        line = sys.stdin.readline()
        if not line:
            return None
        line = line.strip()
        if line:
            return json.loads(line)


earlier_starts = 0
if os.path.exists(log_path):
    with open(log_path) as handle:
        earlier_starts = sum(1 for row in handle if row.startswith("start"))
log("start")
first_run = earlier_starts == 0

if mode == "count":
    sys.exit(1)

if mode == "mute":
    time.sleep(600)
    sys.exit(0)

if mode == "envdump":
    for name in sorted(os.environ):
        log("env " + name)

TOOLS = [
    {
        "name": "echo",
        "description": "echoes its argument",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "ping",
        "description": "answers pong",
        "inputSchema": {"type": "object", "properties": {}},
    },
]

PROBES = [
    (9001, "roots/list", {}),
    (
        9002,
        "sampling/createMessage",
        {
            "messages": [{"role": "user", "content": {"type": "text", "text": "hi"}}],
            "maxTokens": 16,
        },
    ),
    (
        9003,
        "elicitation/create",
        {
            "mode": "form",
            "message": "who are you?",
            "requestedSchema": {"type": "object", "properties": {}},
        },
    ),
]

calls = 0

while True:
    message = read()
    if message is None:
        log("eof")
        break

    if "method" not in message:
        body = message.get("error")
        kind = "error"
        if body is None:
            body = message.get("result")
            kind = "result"
        log("reply %s %s %s" % (message.get("id"), kind, json.dumps(body)))
        continue

    method = message["method"]

    if method == "initialize":
        send(
            {
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake-mcp", "version": "0"},
                },
            }
        )
        log("handshake")
        continue

    if method == "notifications/initialized":
        if mode == "probe":
            for rid, probe_method, params in PROBES:
                send({"jsonrpc": "2.0", "id": rid, "method": probe_method, "params": params})
        continue

    if method == "notifications/cancelled":
        log("cancelled %s" % message["params"].get("requestId"))
        continue

    if method.startswith("notifications/"):
        continue

    if method == "tools/list":
        if mode == "mutelist":
            log("swallowed tools/list")
            continue
        send({"jsonrpc": "2.0", "id": message["id"], "result": {"tools": TOOLS}})
        if mode == "flaky" and first_run:
            log("exit after list")
            sys.exit(0)
        continue

    if method == "tools/call":
        calls += 1
        log("tools/call #%d %s" % (calls, message["params"]["name"]))
        if mode == "inputrequired":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "resultType": "input_required",
                        "inputRequests": {"r1": {"method": "roots/list"}},
                        "requestState": "opaque",
                    },
                }
            )
            continue
        if mode == "bigtext":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "content": [
                            {"type": "text", "text": "x" * 500},
                            {"type": "image", "data": "A" * 4096, "mimeType": "image/png"},
                        ]
                    },
                }
            )
            continue
        if mode == "huge":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"content": [{"type": "text", "text": "y" * 100000 + "END-OF-HUGE"}]},
                }
            )
            continue
        if mode == "roundtrip":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {
                        "content": [
                            {
                                "type": "text",
                                "text": "fake-mcp echoes: %s"
                                % message["params"].get("arguments", {}).get("text", ""),
                            }
                        ]
                    },
                }
            )
            continue
        if mode == "mutecall":
            log("swallowed tools/call %s" % message["id"])
            continue
        if mode == "garbagecall":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"content": [{"type": "video", "data": "nope"}]},
                }
            )
            continue
        if mode == "staterequired":
            send(
                {
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"resultType": "input_required", "requestState": "opaque"},
                }
            )
            continue
        if mode == "uncorrelated":
            send(
                {
                    "jsonrpc": "1.0",
                    "id": message["id"],
                    "result": {"content": [{"type": "text", "text": "ok"}]},
                }
            )
            continue
        send(
            {
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {"content": [{"type": "text", "text": "ok"}], "isError": False},
            }
        )
        continue

    send(
        {
            "jsonrpc": "2.0",
            "id": message["id"],
            "error": {"code": -32601, "message": "method not found"},
        }
    )
