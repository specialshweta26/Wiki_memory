"""Run the Mem0 framework loop through the llmwiki client.

The desktop app is not required. This starts a local API with the same
memory routes and then runs the CrewAI, LangChain, LangGraph, and OpenAI
Agents patterns from the Mem0 integration guides.

    python examples/run_mem0_style.py
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from llmwiki import MemoryClient, chat_turn, search_memory_text, save_memory_text
from llmwiki.integrations.crewai import remember_result, user_context
from llmwiki.integrations.langchain import retrieve_context, save_interaction
from llmwiki.loop import langgraph_turn


class MemoryApi:
    """Keyword stand-in for /api/v1 memory routes. The Rust server adds embeddings."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._rows: list[dict] = []
        self._history: dict[int, list[dict]] = {}
        self._next = 1

    def add(self, project_id: str, body: dict) -> dict:
        messages = body.get("messages") or []
        infer = body.get("infer", True)
        contents: list[tuple[str, str]] = []
        if messages and infer:
            for message in messages:
                if message.get("role") == "user" and _worth_keeping(message.get("content", "")):
                    contents.append((_clean(message["content"]), _kind_for(message["content"])))
            if not contents:
                for message in messages:
                    if message.get("role") == "user" and message.get("content", "").strip():
                        contents.append((_clean(message["content"]), "fact"))
        elif body.get("content"):
            contents.append((_clean(body["content"]), body.get("kind") or "fact"))
        elif messages:
            for message in messages:
                if message.get("role") == "user" and message.get("content", "").strip():
                    contents.append((_clean(message["content"]), body.get("kind") or "fact"))
        results = []
        with self._lock:
            for content, kind in contents:
                row = {
                    "id": self._next,
                    "content": content,
                    "kind": kind,
                    "origin": "user_stated",
                    "userId": body.get("userId") or "",
                    "agentId": body.get("agentId") or "",
                    "runId": body.get("runId") or "",
                    "quote": "",
                    "sessionId": body.get("sessionId") or "",
                    "confidence": 0.9,
                    "metadata": body.get("metadata") or {},
                    "createdAt": "2026-12-02T10:00:00Z",
                    "updatedAt": "2026-12-02T10:00:00Z",
                    "projectId": project_id,
                }
                self._next += 1
                self._rows.append(row)
                self._history[row["id"]] = [{"event": "ADD", "oldContent": None, "newContent": content, "actor": "user", "at": row["createdAt"]}]
                results.append({"id": row["id"], "memory": content, "event": "ADD"})
        return {"ok": True, "projectId": project_id, "results": results}

    def search(self, project_id: str, body: dict) -> dict:
        query = body.get("query") or ""
        limit = int(body.get("limit") or 10)
        with self._lock:
            ranked = [row for row in self._rows if row["projectId"] == project_id and _scoped(row, body) and _overlap(query, row["content"]) > 0]
            ranked.sort(key=lambda row: _overlap(query, row["content"]), reverse=True)
            memories = [{**row, "score": _overlap(query, row["content"])} for row in ranked[:limit]]
        return {"ok": True, "projectId": project_id, "memories": memories, "messages": []}

    def list(self, project_id: str, query: dict[str, str]) -> dict:
        with self._lock:
            rows = [row for row in self._rows if row["projectId"] == project_id and _scoped(row, query)]
        return {"ok": True, "projectId": project_id, "memories": rows}

    def update(self, project_id: str, memory_id: int, content: str) -> dict:
        with self._lock:
            row = self._one(project_id, memory_id)
            previous = row["content"]
            row["content"] = _clean(content)
            row["updatedAt"] = "2026-12-02T10:05:00Z"
            self._history[memory_id].append({"event": "REPLACE", "oldContent": previous, "newContent": row["content"], "actor": "user", "at": row["updatedAt"]})
            return {"ok": True, "memory": row}

    def delete(self, project_id: str, memory_id: int) -> dict:
        with self._lock:
            self._one(project_id, memory_id)
            self._rows = [row for row in self._rows if row["id"] != memory_id]
            return {"ok": True, "deleted": memory_id}

    def history(self, project_id: str, memory_id: int) -> dict:
        with self._lock:
            self._one(project_id, memory_id)
            return {"ok": True, "memoryId": memory_id, "history": self._history.get(memory_id, [])}

    def _one(self, project_id: str, memory_id: int) -> dict:
        for row in self._rows:
            if row["id"] == memory_id and row["projectId"] == project_id:
                return row
        raise KeyError(memory_id)


def _clean(text: str) -> str:
    return " ".join(text.split())


def _worth_keeping(text: str) -> bool:
    lowered = text.lower()
    return any(word in lowered for word in ("i ", "i'm", "prefer", "like", "love", "always", "never"))


def _kind_for(text: str) -> str:
    lowered = text.lower()
    if any(word in lowered for word in ("prefer", "like", "love", "always", "never")):
        return "preference"
    return "fact"


def _tokens(text: str) -> set[str]:
    return {word for word in "".join(ch.lower() if ch.isalnum() else " " for ch in text).split() if len(word) > 2}


def _overlap(query: str, content: str) -> float:
    left, right = _tokens(query), _tokens(content)
    if not left or not right:
        return 0
    return len(left & right) / len(left)


def _scoped(row: dict, scope: dict) -> bool:
    for field, key in (("userId", "userId"), ("agentId", "agentId"), ("runId", "runId")):
        wanted = scope.get(key) or ""
        if wanted and row[field] != wanted:
            return False
    return True


def serve(api: MemoryApi) -> tuple[ThreadingHTTPServer, int]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args) -> None:
            return

        def do_GET(self) -> None:
            self._handle()

        def do_POST(self) -> None:
            self._handle()

        def do_PATCH(self) -> None:
            self._handle()

        def do_DELETE(self) -> None:
            self._handle()

        def _handle(self) -> None:
            parsed = urlparse(self.path)
            parts = [part for part in parsed.path.split("/") if part]
            body = {}
            length = int(self.headers.get("Content-Length") or 0)
            if length:
                body = json.loads(self.rfile.read(length))
            query = {key: values[0] for key, values in parse_qs(parsed.query).items()}
            try:
                payload = route(api, self.command, parts, body, query)
                status = 200
            except KeyError:
                payload = {"ok": False, "error": "Unknown memory"}
                status = 404
            except ValueError as exc:
                payload = {"ok": False, "error": str(exc)}
                status = 400
            raw = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, server.server_address[1]


def route(api: MemoryApi, method: str, parts: list[str], body: dict, query: dict[str, str]) -> dict:
    # /api/v1/projects/{id}/memories...
    if len(parts) < 4 or parts[0] != "api" or parts[2] != "projects":
        raise ValueError(f"unknown route /{'/'.join(parts)}")
    project_id = parts[3]
    tail = parts[4:]
    if tail == ["memories"] and method == "POST":
        return api.add(project_id, body)
    if tail == ["memories", "search"] and method == "POST":
        if not str(body.get("query") or "").strip():
            raise ValueError("query is required")
        return api.search(project_id, body)
    if tail == ["memories"] and method == "GET":
        return api.list(project_id, query)
    if len(tail) == 2 and tail[0] == "memories" and method == "PATCH":
        return api.update(project_id, int(tail[1]), body["content"])
    if len(tail) == 2 and tail[0] == "memories" and method == "DELETE":
        return api.delete(project_id, int(tail[1]))
    if len(tail) == 3 and tail[0] == "memories" and tail[2] == "history" and method == "GET":
        return api.history(project_id, int(tail[1]))
    if tail == ["sources", "search"]:
        return {"ok": True, "results": []}
    if tail == ["search"]:
        return {"ok": True, "results": []}
    if tail == ["kg", "search"]:
        return {"ok": True, "entities": [], "facts": [], "note": "This project has no knowledge graph yet. Build it first."}
    raise ValueError(f"unknown route {method} /{'/'.join(parts)}")


def section(title: str) -> None:
    print(f"\n== {title}")


def main() -> None:
    api = MemoryApi()
    server, port = serve(api)
    client = MemoryClient(base_url=f"http://127.0.0.1:{port}", project_id="current")
    try:
        print(f"llmwiki client -> http://127.0.0.1:{port}/api/v1  (desktop :19828 is not running)")

        section("CrewAI guide: store preferences, retrieve, then remember the plan")
        conversation = [
            {"role": "user", "content": "Hi there! I'm planning a vacation and could use some advice."},
            {"role": "assistant", "content": "What kind of destination do you prefer?"},
            {"role": "user", "content": "I am more of a beach person than a mountain person."},
            {"role": "assistant", "content": "Do you like hotels or Airbnb?"},
            {"role": "user", "content": "I like Airbnb more."},
        ]
        stored = client.add(conversation, user_id="crew_user_1", infer=True)
        for event in stored.results:
            print(f"add  {event.event} #{event.id}  {event.memory}")
        context = user_context(client, "crew_user_1", "beach Airbnb stay")
        print("context for the planning task:")
        print(context)
        plan = "Stay in an Airbnb near Ocean Beach. Skip the mountain lodges."
        remembered = remember_result(client, "crew_user_1", "Planned a trip to San Francisco.", plan)
        print(f"remember_result  {remembered.results[0].event} #{remembered.results[0].id}")

        section("LangChain guide: retrieve_context, answer, save_interaction")
        retrieved = retrieve_context(client, "beach Airbnb", user_id="crew_user_1")
        print(retrieved)
        reply = "Book an Airbnb by the beach, since that is what you prefer."
        saved = save_interaction(client, "Where should I stay?", reply, user_id="crew_user_1")
        print(f"save_interaction  {saved.results[0].event} #{saved.results[0].id}  {saved.results[0].memory}")

        section("LangGraph node")

        def llm(system: str, messages: list) -> dict:
            print("system passed to the model:")
            print(system)
            return {"role": "assistant", "content": "Use an Airbnb on the beach."}

        result = langgraph_turn(
            client,
            llm,
            {"messages": [{"role": "user", "content": "Should I stay in an Airbnb or a hotel?"}], "mem0_user_id": "crew_user_1"},
            instructions="You are a travel planner.",
        )
        print("assistant:", result["messages"][0]["content"])

        section("OpenAI Agents tools: search_memory and save_memory")
        print(search_memory_text(client, "Italian food", {"user_id": "alice"}))
        print(save_memory_text(client, "I love Italian food and I'm planning a trip to Rome next month", {"user_id": "alice", "agent_id": "assistant"}))
        print(search_memory_text(client, "Italian food Rome", {"user_id": "alice"}))
        listed = client.list(user_id="alice")
        print(f"list alice: {len(listed)} memory")
        updated = client.update(listed[0].id, "I love Italian food, especially in Rome.")
        print(f"update #{updated.id}: {updated.content}")
        print("history:", ", ".join(entry.event for entry in client.history(updated.id)))

        section("chat_turn, the loop every Mem0 page uses")
        turn = chat_turn(
            client,
            "Give me some recommendations for food",
            lambda _text, system: "Rome: try the Italian places you already like." if "Italian" in system else "What kind of food do you like?",
            user_id="alice",
            agent_id="assistant",
        )
        print("reply:", turn.reply)
        print(f"captured {len(turn.events)} memory from the turn")
    finally:
        server.shutdown()


if __name__ == "__main__":
    main()
