#!/usr/bin/env python3
# A fake Antigravity CLI for the engine tests: --version and `acp`, an
# Agent Client Protocol server (JSON-RPC 2.0 on stdio). Every line it reads
# is logged to agy.log next to this script.
#
# A prompt containing "tool" asks permission to run a command first; one
# containing "slow" waits for session/cancel.
import json, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
LOG = os.path.join(HERE, "agy.log")
args = sys.argv[1:]


def log(kind, value):
    with open(LOG, "ab") as f:
        f.write((json.dumps({"kind": kind, "value": value}) + "\n").encode())


def out(obj):
    obj["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


if args == ["--version"]:
    print("agy 1.4.2")
    sys.exit(0)
if args != ["acp"]:
    sys.exit(2)

log("launch", args)
backlog = []


def read():
    if backlog:
        return backlog.pop(0)
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)
    log("in", msg)
    return msg


def wait_for(pred):
    """Read until a message matching pred; others wait their turn."""
    seen = []
    while True:
        line = sys.stdin.readline()
        if not line:
            sys.exit(0)
        msg = json.loads(line)
        log("in", msg)
        if pred(msg):
            backlog.extend(seen)
            return msg
        seen.append(msg)


def update(sid, u):
    out({"method": "session/update", "params": {"sessionId": sid, "update": u}})


SESSION = {
    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"}]},
    "configOptions": [
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "gemini-4-neon",
         "options": [{"value": "gemini-4-neon", "name": "Gemini Neon"}, {"value": "gemini-helium", "name": "Gemini Helium"}]},
        {"id": "thought_level", "name": "Thinking", "category": "thought_level", "type": "select", "currentValue": "medium",
         "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}, {"value": "high", "name": "High"}]},
    ],
}
n = 0
while True:
    msg = read()
    method, mid, p = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if method == "initialize":
        out({"id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True, "promptCapabilities": {"image": True}, "mcpCapabilities": {"http": True}}, "authMethods": []}})
    elif method == "session/new":
        n += 1
        out({"id": mid, "result": dict(SESSION, sessionId="agy-s%d" % n)})
    elif method == "session/load":
        # History replays as updates before the answer.
        update(p["sessionId"], {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old"}})
        update(p["sessionId"], {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old reply"}})
        out({"id": mid, "result": dict(SESSION)})
    elif method in ("session/set_config_option", "session/set_model", "session/set_mode"):
        out({"id": mid, "result": {}})
    elif method == "session/prompt":
        sid = p["sessionId"]
        text = " ".join(b.get("text", "") for b in p["prompt"] if b.get("type") == "text")
        update(sid, {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Thinking it over"}})
        if "slow" in text:
            wait_for(lambda m: m.get("method") == "session/cancel")
            out({"id": mid, "result": {"stopReason": "cancelled"}})
            continue
        if "tool" in text:
            update(sid, {"sessionUpdate": "tool_call", "toolCallId": "call_1", "title": "ls", "kind": "execute", "status": "pending", "rawInput": {"command": "ls"}})
            out({"id": 900, "method": "session/request_permission", "params": {"sessionId": sid, "toolCall": {"toolCallId": "call_1"},
                 "options": [{"optionId": "yes", "name": "Allow", "kind": "allow_once"}, {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}})
            answer = wait_for(lambda m: m.get("id") == 900 and "method" not in m)
            ok = answer.get("result", {}).get("outcome", {}).get("optionId") == "yes"
            update(sid, {"sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "completed" if ok else "failed",
                         "content": [{"type": "content", "content": {"type": "text", "text": "a.txt" if ok else "rejected"}}]})
        update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello from "}})
        update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Antigravity"}})
        out({"id": mid, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 12, "outputTokens": 5}}})
    elif method == "session/cancel":
        pass
    elif mid is not None:
        out({"id": mid, "error": {"code": -32601, "message": "unknown " + str(method)}})
