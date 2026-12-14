"""Memoryx for any agent: the HTTP calls, tool definitions, and an OpenAI-compatible LLM call.

Only dependency: httpx (``pip install httpx``). No SDK, no agent framework.

Settings (environment):
    MEMORYX_URL         https://memoryx.onrender.com
    MEMORYX_KEY         lwk_…  (a service key: memory read/write, knowledge read)
    MEMORYX_PROJECT     ws_… / prj_… (Projects page → click the id), default "current"
    LLM_BASE_URL        any OpenAI-compatible endpoint (OpenAI, Azure OpenAI, Ollama,
                        vLLM, LM Studio, Groq, Together, OpenRouter, or the Memoryx
                        server's own model at $MEMORYX_URL/api/v1/llm)
    LLM_API_KEY, LLM_MODEL
"""

from __future__ import annotations

import json
import os
from typing import Any
from urllib.parse import quote

import httpx


class Memoryx:
    """The Memoryx agent API, one method per call an agent needs."""

    def __init__(self, url: str | None = None, key: str | None = None, project: str | None = None, *, transport: httpx.BaseTransport | None = None):
        url = (url or os.environ.get("MEMORYX_URL", "https://memoryx.onrender.com")).rstrip("/")
        self.project = quote(project or os.environ.get("MEMORYX_PROJECT", "current"), safe="")
        self.http = httpx.Client(
            base_url=f"{url}/api/v1/agent",
            headers={"Authorization": f"Bearer {key or os.environ['MEMORYX_KEY']}"},
            timeout=60,
            transport=transport,
        )

    def call(self, method: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any]:
        response = self.http.request(method, path, json=body)
        data = response.json() if response.content else {}
        if response.status_code >= 400 or data.get("ok") is False:
            raise RuntimeError(f"Memoryx {method} {path}: HTTP {response.status_code}: {data.get('error', response.text[:200])}")
        return data

    def _p(self, suffix: str) -> str:
        return f"/projects/{self.project}{suffix}"

    # Organisation brain
    def search_knowledge(self, query: str, top_k: int = 4) -> list[dict[str, Any]]:
        """Document passages (and graph facts) with their source file."""
        return self.call("POST", self._p("/sources/search"), {"query": query, "topK": top_k, "maxChars": 1500}).get("results", [])

    def search_org_memory(self, query: str, user_id: str = "", limit: int = 5) -> list[dict[str, Any]]:
        """Approved organisation and team memory."""
        return self.call("POST", "/org/memories/search", {"query": query, "userId": user_id, "limit": limit, "scopes": ["org", "team"]}).get("memories", [])

    def propose_org_memory(self, content: str, user_id: str = "") -> dict[str, Any]:
        """A new organisation memory; from a non-admin, a proposal an admin approves."""
        return self.call("POST", "/org/memories", {"content": content, "visibility": "org", "userId": user_id})

    # User brain
    def user_context(self, query: str, user_id: str, max_tokens: int = 800) -> str:
        """Prompt-ready text: what this user told the agent, relevant to the query."""
        body = {"query": query, "userId": user_id, "scopes": ["user"], "maxTokens": max_tokens}
        return self.call("POST", self._p("/context"), body).get("result", {}).get("context", "")

    def search_memory(self, query: str, user_id: str, limit: int = 8) -> list[dict[str, Any]]:
        return self.call("POST", self._p("/memories/search"), {"query": query, "userId": user_id, "limit": limit}).get("memories", [])

    def save_memory(self, content: str, user_id: str) -> dict[str, Any]:
        """Store one statement as written."""
        return self.call("POST", self._p("/memories"), {"content": content, "userId": user_id})

    def capture(self, user_text: str, reply: str, user_id: str) -> dict[str, Any]:
        """Store a finished turn; the server extracts what is worth remembering (in the background)."""
        messages = [{"role": "user", "content": user_text}, {"role": "assistant", "content": reply}]
        return self.call("POST", self._p("/memories"), {"messages": messages, "userId": user_id, "infer": True, "async": True})

    def forget_user(self, user_id: str) -> int:
        """Erase everything remembered about one user."""
        return int(self.call("DELETE", self._p(f"/memories?userId={quote(user_id, safe='')}")).get("deleted", 0))


# ── Tools, in a neutral form (name, description, JSON Schema) ─────────────

TOOLS: list[dict[str, Any]] = [
    {
        "name": "search_knowledge",
        "description": "Search the organisation's documents (policies, SOPs, manuals, data). Returns passages with their source file. Use for any question about the company.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
    },
    {
        "name": "search_org_memory",
        "description": "Search the organisation's approved shared memory: decisions, facts and lessons everyone should know.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
    },
    {
        "name": "search_memory",
        "description": "Search what this user told you in earlier conversations: preferences, facts about them, corrections.",
        "parameters": {"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]},
    },
    {
        "name": "save_memory",
        "description": "Remember one lasting thing about this user (a preference, a goal, a fact about them). One short statement.",
        "parameters": {"type": "object", "properties": {"content": {"type": "string"}}, "required": ["content"]},
    },
    {
        "name": "propose_org_memory",
        "description": "Propose one lasting fact or decision for the whole organisation. An admin approves it before others see it. Never put personal details here.",
        "parameters": {"type": "object", "properties": {"content": {"type": "string"}}, "required": ["content"]},
    },
]


def openai_tools(tools: list[dict[str, Any]] = TOOLS) -> list[dict[str, Any]]:
    """OpenAI Chat Completions / any OpenAI-compatible API (``tools=``)."""
    return [{"type": "function", "function": t} for t in tools]


def anthropic_tools(tools: list[dict[str, Any]] = TOOLS) -> list[dict[str, Any]]:
    """Anthropic Messages API (``tools=``)."""
    return [{"name": t["name"], "description": t["description"], "input_schema": t["parameters"]} for t in tools]


def gemini_tools(tools: list[dict[str, Any]] = TOOLS) -> list[dict[str, Any]]:
    """Google Gemini API (``tools=[{"function_declarations": …}]``)."""
    return [{"function_declarations": [dict(t) for t in tools]}]


def run_tool(mx: Memoryx, user_id: str, name: str, arguments: str | dict[str, Any] | None) -> str:
    """Run one tool call from any model; the result is text for the model."""
    args = json.loads(arguments) if isinstance(arguments, str) else dict(arguments or {})
    if name == "search_knowledge":
        hits = mx.search_knowledge(args["query"])
        return "\n\n".join(f"[{h.get('path')}]\n{h.get('snippet', '')}" for h in hits) or "Nothing found."
    if name == "search_org_memory":
        return "\n".join(f"- {m['content']}" for m in mx.search_org_memory(args["query"], user_id)) or "Nothing found."
    if name == "search_memory":
        return "\n".join(f"- {m['content']}" for m in mx.search_memory(args["query"], user_id)) or "Nothing remembered about that."
    if name == "save_memory":
        mx.save_memory(args["content"], user_id)
        return "Saved."
    if name == "propose_org_memory":
        results = mx.propose_org_memory(args["content"], user_id).get("results", [])
        return "Waiting for an admin's approval." if any(r.get("event") == "PROPOSE" for r in results) else "Saved to organisation memory."
    return f"Unknown tool: {name}"


# ── Any OpenAI-compatible chat model ──────────────────────────────────────

def chat(messages: list[dict[str, Any]], tools: list[dict[str, Any]] | None = None) -> dict[str, Any]:
    """One chat completion; returns the assistant message (with ``tool_calls`` if any)."""
    base = os.environ.get("LLM_BASE_URL", "https://api.openai.com/v1").rstrip("/")
    body: dict[str, Any] = {"model": os.environ.get("LLM_MODEL", "gpt-4o-mini"), "messages": messages}
    if tools:
        body["tools"] = tools
    response = httpx.post(f"{base}/chat/completions", json=body, headers={"Authorization": f"Bearer {os.environ.get('LLM_API_KEY', '')}"}, timeout=120)
    response.raise_for_status()
    return response.json()["choices"][0]["message"]
