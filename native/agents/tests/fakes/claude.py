#!/usr/bin/env python3
# A fake Claude Code CLI for the engine tests: answers --version, auth status
# and the stream-json protocol; any other one-shot call is logged as "title"
# so the tests can tell none was made. Every launch and
# every line it reads is logged to claude.log next to this script.
import json, os, sys, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
LOG = os.path.join(HERE, "claude.log")
args = sys.argv[1:]


def log(kind, value):
    line = (json.dumps({"kind": kind, "value": value}) + "\n").encode()
    if os.name != "nt":
        # Small appends land whole here.
        with open(LOG, "ab") as f:
            f.write(line)
        return
    # Windows doesn't keep appends from different processes apart, and
    # workers share this log: one whole line per write, under a lock. A
    # fake that was stopped mid-write can leave the lock behind: past a
    # second it's stale.
    lock = LOG + ".lock"
    fd = None
    for _ in range(500):
        try:
            fd = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
            break
        except FileExistsError:
            try:
                if time.time() - os.path.getmtime(lock) > 1:
                    os.remove(lock)
                    continue
            except OSError:
                pass
            time.sleep(0.01)
    try:
        with open(LOG, "ab") as f:
            f.write(line)
    finally:
        if fd is not None:
            os.close(fd)
            try:
                os.remove(lock)
            except OSError:
                pass


def out(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


if args == ["--version"]:
    print("2.1.332 (Claude Code)")
    sys.exit(0)
if args[:2] == ["auth", "status"]:
    print(json.dumps({"loggedIn": True, "authMethod": "claude.ai"}))
    sys.exit(0)
if "--output-format" in args and args[args.index("--output-format") + 1] == "json":
    log("title", args)
    sys.exit(1)

log("launch", args)
log("cwd", os.getcwd())
session = "sess-1"
if "--resume" in args:
    session = args[args.index("--resume") + 1]
turns = 0
announced = False


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    msg = json.loads(line)
    log("in", msg)
    return msg


def wait_response(request_id):
    while True:
        msg = read()
        if msg.get("type") == "control_response" and msg["response"].get("request_id") == request_id:
            return msg["response"]


def finish(ok=True, queued=0):
    if ok:
        out({"type": "result", "subtype": "success", "is_error": False, "result": "", "total_cost_usd": 0.0123,
             "usage": {"input_tokens": 10, "cache_read_input_tokens": 5, "output_tokens": 7}, "queued_turn_count": queued})
    else:
        out({"type": "result", "subtype": "error_during_execution", "is_error": True, "errors": []})


def say(msg_id, text):
    out({"type": "stream_event", "event": {"type": "message_start", "message": {"id": msg_id}}})
    out({"type": "stream_event", "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}})
    half = len(text) // 2
    for part in (text[:half], text[half:]):
        out({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": part}}})
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"id": msg_id, "content": [{"type": "text", "text": text}]}})


def billable_url():
    if "--mcp-config" not in args:
        return None
    cfg = json.loads(args[args.index("--mcp-config") + 1])
    return cfg["mcpServers"].get("billable", {}).get("url")


rpc_id = 0


def rpc(method, params=None):
    """MCP over HTTP to Billable's own server, as Claude Code would."""
    global rpc_id
    body = {"jsonrpc": "2.0", "method": method}
    if not method.startswith("notifications/"):
        rpc_id += 1
        body["id"] = rpc_id
    if params is not None:
        body["params"] = params
    req = urllib.request.Request(billable_url(), data=json.dumps(body).encode(), method="POST",
                                 headers={"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(req, timeout=120) as r:
        raw = r.read().decode()
    answer = json.loads(raw) if raw else None
    log("rpc", {"method": method, "params": params, "answer": answer})
    return answer


def tool(mid, name, arguments):
    """Call a billable tool, showing it in the stream like Claude Code does."""
    use_id = "toolu_%s_%s" % (mid, name)
    out({"type": "assistant", "parent_tool_use_id": None, "message": {"id": mid + name, "content": [
        {"type": "tool_use", "id": use_id, "name": "mcp__billable__" + name, "input": arguments}]}})
    answer = rpc("tools/call", {"name": name, "arguments": arguments})
    result = answer["result"]
    text = result["content"][0]["text"]
    out({"type": "user", "parent_tool_use_id": None, "message": {"content": [
        {"type": "tool_result", "tool_use_id": use_id, "content": [{"type": "text", "text": text}], "is_error": result["isError"]}]}})
    return json.loads(text) if not result["isError"] else text


def orchestrate(mid, hang):
    rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake", "version": "1"}})
    rpc("notifications/initialized")
    rpc("tools/list", {})
    if hang:
        workers = [{"title": "Hang %d" % n, "task": "wait forever %d" % n} for n in (1, 2)]
    else:
        workers = [{"title": "Slow %d" % n, "task": "Quick lookup, low effort. slow task %d" % n, "effort": "low"} for n in range(1, 6)]
    started = tool(mid, "start_agents", {"agents": workers})
    tool(mid, "list_agents", {})
    waited = tool(mid, "wait_for_agents", {"timeoutSeconds": 60})
    say(mid, "Summary: " + ", ".join("%s %s" % (w["title"], w["status"]) for w in waited))
    finish()


def listen(mid):
    # The person writes while the lead waits: the wait lets go at once.
    rpc("tools/list", {})
    tool(mid, "start_agents", {"agents": [{"title": "Hang 1", "task": "wait forever 1"}]})
    waited = tool(mid, "wait_for_agents", {"timeoutSeconds": 60})
    nxt = read()
    while nxt.get("type") != "user":
        nxt = read()
    say(mid + "b", "Heard %s; %d still working; told: %s" % (nxt["message"]["content"], waited["stillWorking"], waited["note"][:24]))
    tool(mid, "stop_agents", {})
    finish()


def each(mid):
    # Mode "each" comes back as the first job lands, then again for the rest.
    rpc("tools/list", {})
    tool(mid, "start_agents", {"agents": [{"title": "Quick", "task": "Quick lookup, low effort. slow task 1", "effort": "low"},
                                          {"title": "Hang", "task": "wait forever 2"}]})
    first = tool(mid, "wait_for_agents", {"timeoutSeconds": 60, "mode": "each"})
    titles = {j["id"]: j["title"] for j in first["jobs"]}
    say(mid + "a", "Landed %s, %d still working" % (", ".join(titles[i] for i in first["new"]), first["stillWorking"]))
    tool(mid, "stop_agents", {})
    finish()


def plan(mid):
    rpc("tools/list", {})
    decided = tool(mid, "propose_plan", {"summary": "Build it in two parts", "agents": [
        {"title": "Find the files", "task": "Quick read. lookup task", "kind": "lookup", "effort": "low", "reason": "A quick read"},
        {"title": "Build part 1", "task": "Everyday work. review task 1", "reason": "Everyday"},
        {"title": "Build part 2", "task": "Everyday work. review task 2"}]})
    waited = tool(mid, "wait_for_agents", {"timeoutSeconds": 60})
    say(mid, "Plan: %s; %s" % (decided["approved"], ", ".join("%s %s %s" % (w["title"], w["kind"], w["status"]) for w in waited)))
    finish()


def ask(mid, question):
    answer = tool(mid, "ask_person", {"question": question, "detail": "Either works.", "options": [{"label": "Teal", "detail": "Calm"}, {"label": "Orange"}], "recommended": 0})
    say(mid, "You chose %s" % (answer["label"] if isinstance(answer, dict) else answer))
    finish()


while True:
    msg = read()
    if msg.get("type") == "control_request":
        sub = msg["request"]["subtype"]
        if sub == "initialize":
            out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {
                "models": [{"value": "opus", "displayName": "Opus", "supportsEffort": True, "supportedEffortLevels": ["low", "medium", "high"]}]}}})
        elif sub == "interrupt":
            out({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"], "response": {}}})
            finish(ok=False)
        continue
    if msg.get("type") != "user":
        continue
    turns += 1
    text = msg["message"]["content"]
    # Only the new message decides what to do, not the handoff before it.
    asked = text.split("</feedhq-handoff>")[-1]
    if not announced:
        out({"type": "system", "subtype": "init", "session_id": session})
        announced = True
    mid = "msg_%d" % turns
    if "edit the file" in asked:
        # An agent that changes the folder it runs in.
        with open("a.txt", "w", newline="\n") as f:
            f.write("one\nTWO\nthree\n")
        with open("new.txt", "w", newline="\n") as f:
            f.write("made by the agent\n")
        say(mid, "Edited")
        finish()
        continue
    if "copy job" in asked and billable_url():
        rpc("tools/list", {})
        started = tool(mid, "start_agents", {"agents": [{"title": "Edit in a copy", "task": "edit the file", "copy": True}]})
        tool(mid, "wait_for_agents", {"timeoutSeconds": 60})
        brought = tool(mid, "bring_in", {"id": started[0]["id"]})
        say(mid + "a", "Brought in " + ", ".join(brought["files"]) + " from " + started[0]["copy"]["branch"].split("-")[0])
        finish()
        continue
    if "listen while waiting" in asked and billable_url():
        listen(mid)
        continue
    if "report each" in asked and billable_url():
        each(mid)
        continue
    if "orchestrate" in asked and billable_url():
        orchestrate(mid, "hang" in asked)
        continue
    if "coordinate with a plan" in asked:
        plan(mid)
        continue
    if "ask me" in asked:
        ask(mid, "Pick a colour?")
        continue
    if "remember this" in asked:
        kept = tool(mid, "remember", {"note": "Keep posts under 200 words"})
        say(mid, "Saved: " + kept["memory"].replace("\n", " | "))
        finish()
        continue
    if "review task" in asked:
        tool(mid, "ready_for_review", {"summary": "Part ready to check"})
        say(mid, "Built " + asked.split(". ")[-1])
        finish()
        continue
    if "lookup task" in asked:
        say(mid, "Found it")
        finish()
        continue
    if "slow task" in asked:
        time.sleep(1)
        say(mid, "Finished " + asked.split(". ")[-1])
        finish()
        continue
    if "steer me" in asked:
        # A message sent mid-turn is folded into the running turn.
        say(mid, "Working on it")
        nxt = read()
        while nxt.get("type") != "user":
            nxt = read()
        say(mid + "b", "Noted: " + nxt["message"]["content"])
        finish()
        continue
    if "queue me" in asked:
        # One it couldn't fold in runs straight after, in the same session.
        say(mid, "Working on it")
        nxt = read()
        while nxt.get("type") != "user":
            nxt = read()
        finish(queued=1)
        say(mid + "b", "Next: " + nxt["message"]["content"])
        finish()
        continue
    if "wait forever" in asked:
        say(mid, "Working on it")
        continue
    if "use a tool" in asked:
        out({"type": "assistant", "parent_tool_use_id": None, "message": {"id": mid + "a", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls", "description": "List files"}}]}})
        out({"type": "control_request", "request_id": "perm-1", "request": {"subtype": "can_use_tool", "tool_name": "Bash",
             "input": {"command": "ls"}, "tool_use_id": "toolu_1", "permission_suggestions": []}})
        answer = wait_response("perm-1")
        allowed = answer["response"]["behavior"] == "allow"
        out({"type": "user", "parent_tool_use_id": None, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt" if allowed else "declined", "is_error": not allowed}]}})
    reply = "Handoff received" if "<feedhq-handoff>" in text else "Hello there"
    say(mid, reply)
    finish()
