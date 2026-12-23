"""A fake ACP agent over stdio, shaped after hermes-agent v1.0.3's `hermes acp`.

One JSON-RPC message per line. A prompt's last line decides what the agent does:
  "slow"    waits for session/cancel, then ends the turn with stopReason "cancelled"
  "edit"    asks session/request_permission and says which option was picked
  "refuse"  ends the turn with stopReason "refusal"
  "exit"    closes stdout mid-turn
  "orphan"  says something and exits mid-turn, leaving a child that holds its stdout open;
            "orphan elsewhere" puts that child in a session of its own
  "error"   answers the prompt with a JSON-RPC error
  "junk"    writes a non-JSON line and a non-UTF-8 line, then echoes
  "stray"   writes JSON lines carrying the prompt's id that aren't responses, then echoes
  "env"     says the names of its environment variables, space-separated
  anything else is echoed back as one agent_message_chunk, then "end_turn"

FAKE_ACP_PROVIDER=1 advertises a provider auth method next to the terminal setup one.
FAKE_ACP_ASK=1 makes session/new first ask the client to read a file, and wait for the answer.
Like Hermes, and against ACP, resuming a session replays its history before the answer. For the
session "slow" both wait until the next message arrives. Also like Hermes, resuming a session it
doesn't know starts a new, empty one under a fresh id without an error or saying that id, and a
prompt for a session it doesn't know ends with "refusal".
FAKE_ACP_LOG names a file that gets every message received, one per line.
"""

import json
import os
import subprocess
import sys

log = open(os.environ["FAKE_ACP_LOG"], "a") if os.environ.get("FAKE_ACP_LOG") else None
pending = []
sessions = {"sess-1", "slow"}
NO_REPLY = object()


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def receive():
    if pending:
        return pending.pop(0)
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    message = json.loads(line)
    if log:
        log.write(line)
        log.flush()
    return message


def wait_for(match):
    """The next message `match` accepts; anything else waits its turn."""
    held = []
    while True:
        message = receive()
        if match(message):
            pending[:0] = held
            return message
        held.append(message)


def say(session, text):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": session,
        "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}},
    }})


def prompt(rid, params):
    session = params["sessionId"]
    if session not in sessions:
        return {"stopReason": "refusal"}
    text = "".join(b.get("text", "") for b in params["prompt"])
    # Kitchen heads a ticket with a line naming it; the last line is the instruction.
    text = text.splitlines()[-1] if text else text
    if text == "slow":
        say(session, "working")
        wait_for(lambda m: m.get("method") == "session/cancel" and m["params"]["sessionId"] == session)
        return {"stopReason": "cancelled"}
    if text == "edit":
        send({"jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission", "params": {
            "sessionId": session,
            "toolCall": {"toolCallId": "call-1", "title": "Edit notes.md"},
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
            ],
        }})
        answer = wait_for(lambda m: m.get("id") == "perm-1" and "method" not in m)
        outcome = answer["result"]["outcome"]
        say(session, "picked " + outcome.get("optionId", outcome["outcome"]))
        return {"stopReason": "end_turn"}
    if text == "refuse":
        return {"stopReason": "refusal"}
    if text == "exit":
        sys.exit(0)
    if text.startswith("orphan"):
        subprocess.Popen(["sleep", "20"], stderr=subprocess.DEVNULL, start_new_session=text != "orphan")
        say(session, "last words")
        os._exit(0)
    if text == "error":
        send({"jsonrpc": "2.0", "id": rid, "error": {"code": -32603, "message": "Internal error",
              "data": {"details": "boom"}}})
        return NO_REPLY
    if text == "env":
        say(session, " ".join(sorted(os.environ)))
        return {"stopReason": "end_turn"}
    if text == "stray":
        send({"id": rid, "message": "working"})
        send({"jsonrpc": "2.0", "id": rid, "params": {}})
    if text == "junk":
        sys.stdout.write("not json\n")
        sys.stdout.flush()
        sys.stdout.buffer.write(b"\xff\xfe\n")
        sys.stdout.buffer.flush()
    say(session, "echo: " + text)
    return {"stopReason": "end_turn"}


def handle(message):
    method, rid, params = message.get("method"), message.get("id"), message.get("params") or {}
    if method == "initialize":
        methods = [{"id": "terminal-setup", "name": "Configure Hermes provider", "type": "terminal",
                    "args": ["--setup"]}]
        if os.environ.get("FAKE_ACP_PROVIDER") == "1":
            methods.insert(0, {"id": "openrouter", "name": "openrouter runtime credentials"})
        return {"protocolVersion": 1, "authMethods": methods, "agentInfo": {"name": "hermes-agent",
                "version": "1.0.3"}, "agentCapabilities": {"loadSession": True,
                "sessionCapabilities": {"resume": {}}}}
    if method == "session/new":
        if os.environ.get("FAKE_ACP_ASK") == "1":
            send({"jsonrpc": "2.0", "id": "ask-1", "method": "fs/read_text_file",
                  "params": {"sessionId": "sess-1", "path": "notes.md"}})
            wait_for(lambda m: m.get("id") == "ask-1" and "method" not in m)
        return {"sessionId": "sess-1"}
    if method == "session/resume":
        if params["sessionId"] not in sessions:
            return {}
        if params["sessionId"] == "slow":
            pending.append(receive())
        say(params["sessionId"], "earlier reply")
        return {}
    if method == "session/prompt":
        return prompt(rid, params)
    if method == "session/cancel":
        return None
    raise KeyError(method)


while True:
    message = receive()
    try:
        result = handle(message)
    except KeyError:
        if "id" in message:
            send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "Method not found"}})
        continue
    if "id" in message and "method" in message and result is not NO_REPLY:
        send({"jsonrpc": "2.0", "id": message["id"], "result": result})
