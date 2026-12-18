#!/usr/bin/env python3
"""Memoryx capture: send each finished turn of an AI tool to your Memoryx memory.

One script for every tool and device; it posts to Memoryx's capture call
(POST /api/v1/agent/capture), which extracts memories in the background and
logs the turn under Admin console -> Agent activity, grouped by conversation.

Set up once per device (Memoryx -> Settings -> Connect a client writes these):
  ~/.memoryx/config.json  {"url": "https://<your memoryx>", "key": "lwk_..."}
  (or the MEMORYX_URL and MEMORYX_KEY environment variables)

How each tool calls it:
  Claude Code  Stop hook:   python3 ~/.memoryx/memoryx-capture.py claude-code
               (reads the hook payload on stdin and the turn from the transcript)
  Codex CLI    notify:      notify = ["python3", "/Users/<you>/.memoryx/memoryx-capture.py", "codex"]
               (Codex appends the turn as one JSON argument)
  Anything     stdin JSON:  echo '{"user": "...", "assistant": "...", "conversationId": "..."}' \
                              | python3 ~/.memoryx/memoryx-capture.py my-tool

MEMORYX_CAPTURE=off pauses it; MEMORYX_PROJECT picks a project (default: your
own). It never fails or slows the tool: errors go to ~/.memoryx/capture.log.
Standard library only.
"""
import json
import os
import re
import sys
import urllib.request

HOME = os.path.expanduser("~/.memoryx")
LIMIT = 8000  # characters kept per message


def log(message):
    try:
        os.makedirs(HOME, exist_ok=True)
        with open(os.path.join(HOME, "capture.log"), "a") as f:
            f.write(message.rstrip() + "\n")
    except OSError:
        pass


def settings():
    url, key = os.environ.get("MEMORYX_URL", ""), os.environ.get("MEMORYX_KEY", "")
    if not (url and key):
        try:
            with open(os.path.join(HOME, "config.json")) as f:
                saved = json.load(f)
            url, key = url or saved.get("url", ""), key or saved.get("key", "")
        except (OSError, ValueError):
            pass
    return url.rstrip("/"), key


def text_of(content):
    """A message's own words: no reminders, tool results or notifications."""
    if isinstance(content, str):
        parts = [content]
    elif isinstance(content, list):
        parts = [b.get("text", "") for b in content if isinstance(b, dict) and b.get("type") in ("text", "input_text", "output_text")]
    else:
        parts = []
    kept = []
    for part in parts:
        part = re.sub(r"<system-reminder>.*?</system-reminder>", "", part or "", flags=re.S).strip()
        if part and not part.startswith(("<task-notification>", "<side-sessions-event>", "<ci-monitor-event>", "[SYSTEM NOTIFICATION")):
            kept.append(part)
    return "\n\n".join(kept)


def claude_code_turn(hook):
    """The last real prompt in a Claude Code transcript and the text replies after it."""
    entries = []
    with open(hook["transcript_path"]) as f:
        for line in f:
            try:
                entries.append(json.loads(line))
            except ValueError:
                pass
    start = None
    for i, e in enumerate(entries):
        if e.get("type") == "user" and not e.get("isMeta") and text_of(e.get("message", {}).get("content")):
            start = i
    if start is None:
        return None
    said = text_of(entries[start]["message"]["content"])
    replies = [text_of(e.get("message", {}).get("content")) for e in entries[start + 1:] if e.get("type") == "assistant"]
    session = hook.get("session_id", "")
    return {"user": said, "assistant": "\n\n".join(r for r in replies if r), "conversationId": session}


def codex_turn(payload):
    """Codex `notify`: {"type": "agent-turn-complete", "input-messages": [...], "last-assistant-message": "..."}."""
    if payload.get("type") not in (None, "agent-turn-complete"):
        return None
    said = payload.get("input-messages") or []
    said = "\n\n".join(m if isinstance(m, str) else text_of(m.get("content")) for m in said if m)
    conversation = payload.get("thread-id") or payload.get("session-id") or payload.get("conversation-id") or ""
    return {"user": said, "assistant": payload.get("last-assistant-message") or "", "conversationId": conversation}


def send(client, turn):
    url, key = settings()
    if not (url and key):
        log("memoryx-capture: no url/key; run the setup from Memoryx -> Settings -> Connect a client")
        return
    body = {
        "client": client,
        "conversationId": turn.get("conversationId", ""),
        "user": (turn.get("user") or "")[:LIMIT],
        "assistant": (turn.get("assistant") or "")[:LIMIT],
        "projectId": os.environ.get("MEMORYX_PROJECT", "current"),
    }
    if not (body["user"] or body["assistant"]):
        return
    req = urllib.request.Request(
        f"{url}/api/v1/agent/capture",
        data=json.dumps(body).encode(),
        method="POST",
        headers={"Authorization": f"Bearer {key}", "Content-Type": "application/json"},
    )
    urllib.request.urlopen(req, timeout=60).read()


def main():
    if os.environ.get("MEMORYX_CAPTURE", "").lower() == "off":
        return
    client = sys.argv[1] if len(sys.argv) > 1 else "agent"
    if client == "codex":
        # Codex waits for nothing, but keep it instant: send from a child process.
        raw = sys.argv[2] if len(sys.argv) > 2 else sys.stdin.read()
        turn = codex_turn(json.loads(raw))
        if turn and hasattr(os, "fork") and os.fork() != 0:
            return
    elif client == "claude-code":
        turn = claude_code_turn(json.load(sys.stdin))
    else:
        turn = json.load(sys.stdin)
    if turn:
        send(client, turn)


if __name__ == "__main__":
    try:
        main()
    except Exception as err:  # never fail the tool
        log(f"memoryx-capture: {err}")
    sys.exit(0)
