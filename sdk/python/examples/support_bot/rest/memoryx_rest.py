"""Every Memoryx call the support bot makes, as plain HTTP (no SDK).

Base: {MEMORYX_URL}/api/v1/agent, header ``Authorization: Bearer lwk_…``.
Full reference: {MEMORYX_URL}/api/v1/agent/openapi.json
"""

from __future__ import annotations

import os
from typing import Any
from urllib.parse import quote

import httpx

BASE = os.environ.get("MEMORYX_URL", "https://memoryx.onrender.com").rstrip("/") + "/api/v1/agent"


class MemoryxError(RuntimeError):
    pass


class Memoryx:
    def __init__(self, token: str | None = None, *, project: str | None = None, timeout: float = 60):
        self.project = quote(project or os.environ.get("SOP_PROJECT_ID", "current"), safe="")
        self.http = httpx.Client(
            base_url=BASE,
            headers={"Authorization": f"Bearer {token or os.environ['MEMORYX_SERVICE_KEY']}"},
            timeout=timeout,
        )

    def call(self, method: str, path: str, body: dict[str, Any] | None = None, **params: Any) -> dict[str, Any]:
        response = self.http.request(method, path, json=body, params={k: v for k, v in params.items() if v not in (None, "")})
        data = response.json() if response.content else {}
        if response.status_code >= 400 or data.get("ok") is False:
            raise MemoryxError(f"{method} {path}: HTTP {response.status_code}: {data.get('error', response.text[:200])}")
        return data

    # ── Organisation brain: SOPs and approved lessons ───────────────────

    def search_sops(self, query: str, *, top_k: int = 4, folder: str = "raw/sources/sops/") -> list[dict[str, Any]]:
        """POST /projects/{id}/sources/search: SOP passages, SOP files first.

        Only SOP passages and graph facts are kept, so other documents in the
        same project don't crowd the prompt.
        """
        body = {"query": query, "topK": top_k, "maxChars": 1500, "preferPaths": [folder]}
        hits = self.call("POST", f"/projects/{self.project}/sources/search", body).get("results", [])
        return [h for h in hits if str(h.get("path", "")).startswith((folder, "kg:"))]

    def search_lessons(self, query: str, user_id: str, *, limit: int = 4) -> list[dict[str, Any]]:
        """POST /org/memories/search: approved organisation and team memory."""
        body = {"query": query, "userId": user_id, "limit": limit, "scopes": ["org", "team"]}
        return self.call("POST", "/org/memories/search", body).get("memories", [])

    def propose_lesson(self, content: str, user_id: str) -> dict[str, Any]:
        """POST /org/memories: an organisation memory; from a non-admin, a proposal an admin approves."""
        return self.call("POST", "/org/memories", {"content": content, "visibility": "org", "userId": user_id, "kind": "procedure"})

    # ── Customer brain: one per customer (service key + userId) ─────────

    def customer_context(self, query: str, user_id: str, agent_id: str) -> str:
        """POST /projects/{id}/context: prompt-ready memory of this customer only."""
        body = {"query": query, "userId": user_id, "agentId": agent_id, "scopes": ["user"], "maxTokens": 800}
        return self.call("POST", f"/projects/{self.project}/context", body).get("result", {}).get("context", "")

    def search_memory(self, query: str, user_id: str, agent_id: str) -> list[dict[str, Any]]:
        """POST /projects/{id}/memories/search."""
        body = {"query": query, "userId": user_id, "agentId": agent_id, "limit": 8}
        return self.call("POST", f"/projects/{self.project}/memories/search", body).get("memories", [])

    def remember(self, content: str, user_id: str, agent_id: str) -> dict[str, Any]:
        """POST /projects/{id}/memories with content: stored as written."""
        return self.call("POST", f"/projects/{self.project}/memories", {"content": content, "userId": user_id, "agentId": agent_id, "infer": False})

    def capture_turn(self, user_text: str, reply: str, user_id: str, agent_id: str) -> dict[str, Any]:
        """POST /projects/{id}/memories with messages: the server's model extracts lasting memories.
        ``async`` returns at once; extraction finishes in the background."""
        body = {
            "messages": [{"role": "user", "content": user_text}, {"role": "assistant", "content": reply}],
            "userId": user_id, "agentId": agent_id, "infer": True, "async": True,
        }
        return self.call("POST", f"/projects/{self.project}/memories", body)

    # ── Loading SOPs ────────────────────────────────────────────────────

    def sync_documents(self, connector: str, table: str, upserts: list[dict[str, Any]], run_id: str) -> dict[str, Any]:
        """POST /projects/{id}/sync/{connector}: idempotent; new and changed documents are ingested."""
        return self.call("POST", f"/projects/{self.project}/sync/{quote(connector, safe='')}", {"table": table, "upserts": upserts, "deletes": [], "runId": run_id})

    def sync_finish(self, connector: str, table: str, run_id: str) -> dict[str, Any]:
        """POST /projects/{id}/sync/{connector}/finish: documents not sent in this run are removed."""
        return self.call("POST", f"/projects/{self.project}/sync/{quote(connector, safe='')}/finish", {"table": table, "runId": run_id})
