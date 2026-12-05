#!/usr/bin/env python3
import hashlib
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import sys
from urllib.parse import urlsplit


def send(payload):
    print(json.dumps({"jsonrpc": "2.0", **payload}), flush=True)


def rpc(server, method, params):
    url = urlsplit(server["url"])
    assert url.scheme == "http" and url.hostname == "127.0.0.1" and url.port
    conn = HTTPConnection(url.hostname, url.port, timeout=5)
    try:
        headers = {item["name"]: item["value"] for item in server["headers"]}
        conn.request(
            "POST", url.path,
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            {**headers, "Content-Type": "application/json"},
        )
        response = conn.getresponse()
        return response.status, json.loads(response.read())
    finally:
        conn.close()


def list_tools(server):
    status, reply = rpc(server, "tools/list", {})
    tools = reply.get("result", {}).get("tools", [])
    return {"status": status, "names": sorted(tool["name"] for tool in tools)}


def trace(method, **facts):
    with Path(__file__).with_name("vibe-probe.jsonl").open("a") as log:
        print(json.dumps({"method": method, "native": native, **facts}), file=log)


native = f"vibe-fixture-{os.getpid()}"
server = None
for line in sys.stdin:
    req = json.loads(line)
    method, params = req["method"], req.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": 1}
    elif method in {"session/new", "session/resume"}:
        (server,) = params["mcpServers"]
        auth, = [h["value"] for h in server["headers"] if h["name"].lower() == "authorization"]
        assert auth.startswith("Bearer ")
        trace(method, server=server["name"], transport=server["type"],
              endpoint=server["url"], fingerprint=hashlib.sha256(auth.encode()).hexdigest(),
              account=Path(os.environ["VIBE_HOME"]).name, catalog=list_tools(server))
        result = {"sessionId": native}
    elif method == "session/set_config_option":
        if params["configId"] == "agent":
            trace(method, agent=params["value"])
        result = {}
    elif method == "session/prompt":
        text = "\n".join(part.get("text", "") for part in params["prompt"])
        current = text.rsplit("\n\nUser message:\n", 1)[-1]
        status, session_list = rpc(server, "tools/call", {"name": "session", "arguments": {"action": "list"}})
        trace(method, session_id=params["sessionId"], catalog=list_tools(server),
              reason="The CLI tool selection changed." in text,
              ordinary_current=current.count("Vibe-Toggle-Off-19."),
              direct_call={"status": status, "is_error": session_list.get("result", {}).get("isError"),
                           "denied": "not declared" in session_list.get("error", {}).get("message", "")})
        send({"method": "session/update", "params": {"sessionId": params["sessionId"], "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Fixture answered."},
        }}})
        result = {"stopReason": "end_turn"}
    else:
        raise AssertionError(f"unexpected fixture method: {method}")
    send({"id": req["id"], "result": result})
