"""HTTP client for the Memoryx project API.

Desktop and self-hosted servers live at ``/api/v1``. A hosted key that starts
with ``lwk_`` uses ``/api/v1/agent``. ``LLM_WIKI_API_PREFIX`` overrides that.
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any

from llmwiki.errors import LlmWikiError
from llmwiki.types import (
    AddResult,
    GraphFact,
    GraphSearch,
    HistoryEntry,
    Memory,
    MemoryAnswer,
    MemoryContext,
    MemoryEvent,
    MemoryEventStatus,
    MemoryProfile,
    MemorySearch,
    PastMessage,
    SourcePassage,
    WikiHit,
)

DEFAULT_BASE_URL = "http://127.0.0.1:19828"
DESKTOP_PREFIX = "/api/v1"
SERVER_PREFIX = "/api/v1/agent"

Transport = Callable[["HttpRequest"], "HttpResponse"]


@dataclass
class HttpRequest:
    method: str
    url: str
    headers: dict[str, str]
    body: str | None


@dataclass
class HttpResponse:
    status: int
    body: str


class MemoryClient:
    """Mem0-shaped memory client, plus wiki, source, and knowledge-graph search.

    ``user_id``, ``agent_id``, and ``run_id`` match the server scope fields.
    On a hosted ``lwk_`` key the server stores memories for the key owner and
    ignores a caller-supplied ``user_id``.
    """

    def __init__(
        self,
        *,
        api_key: str | None = None,
        base_url: str | None = None,
        project_id: str | None = None,
        prefix: str | None = None,
        timeout: float = 60,
        transport: Transport | None = None,
        headers: Mapping[str, str] | None = None,
    ):
        token = _first(api_key, os.environ.get("LLM_WIKI_API_TOKEN"))
        self.api_key = token.strip() if isinstance(token, str) else ""
        raw_base = _first(base_url, os.environ.get("LLM_WIKI_API_BASE_URL"), DEFAULT_BASE_URL) or DEFAULT_BASE_URL
        self.base_url, suffix = _split_base(raw_base)
        forced = _first(prefix, os.environ.get("LLM_WIKI_API_PREFIX"))
        if isinstance(forced, str) and forced.strip():
            self.prefix = "/" + forced.strip().strip("/")
        elif suffix:
            self.prefix = suffix
        elif self.api_key.startswith("lwk_"):
            self.prefix = SERVER_PREFIX
        else:
            self.prefix = DESKTOP_PREFIX
        self.project_id = (_first(project_id, os.environ.get("LLM_WIKI_PROJECT_ID"), "current") or "current").strip() or "current"
        self.timeout = timeout
        self._transport = transport
        # Extra headers on every call (the connector worker acts as a connector's owner).
        self.headers = dict(headers or {})

    @property
    def hosted(self) -> bool:
        return self.prefix == SERVER_PREFIX

    def health(self) -> dict[str, Any]:
        return self._request("GET", "/health", auth=False, prefix=DESKTOP_PREFIX)

    def add(
        self,
        messages: list[Mapping[str, str]] | str | None = None,
        *,
        content: str | None = None,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        infer: bool | None = None,
        kind: str | None = None,
        expires_at: str | None = None,
        visibility: str | None = None,
        team: str | None = None,
        metadata: dict[str, Any] | None = None,
        session_id: str | None = None,
        timestamp: int | str | None = None,
        async_: bool = False,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> AddResult:
        """Store a statement, or extract memories from a conversation.

        Passing a string stores it as written. Passing messages extracts
        memories when ``infer`` is true (the default). ``timestamp`` is when
        it was said: unix seconds, an ISO date or time, or a written date
        ("8 May 2023"). Without it, a leading "[date]" on a message is used.
        ``async_=True`` returns at once with ``event_id``; extraction runs on
        the server and ``client.event(event_id)`` reports how it ended.
        """
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        if isinstance(messages, str) and content is None:
            content = messages
            messages = None
        turns = _messages(messages)
        text = content.strip() if isinstance(content, str) else ""
        if not text and not turns:
            raise ValueError("add requires content or messages")
        body: dict[str, Any] = {**_scope_body(scope)}
        if text:
            body["content"] = text
        if turns:
            body["messages"] = turns
            body["infer"] = True if infer is None else infer
        if kind:
            body["kind"] = kind
        if expires_at:
            body["expiresAt"] = expires_at
        if visibility:
            # "shared": the project's memory (approved by an editor). "team"
            # (with ``team``) or "org": the organisation's memory, written as
            # statements; org writes by non-admins wait for an admin.
            body["visibility"] = visibility
        if team:
            body["team"] = team
        if metadata:
            body["metadata"] = metadata
        if session_id:
            body["sessionId"] = session_id
        if timestamp is not None and str(timestamp).strip():
            body["timestamp"] = timestamp
        if async_:
            body["async"] = True
        payload = self._request("POST", self._project_path(project_id, "/memories"), body=body)
        raw = payload.get("results")
        if not isinstance(raw, list):
            raise LlmWikiError("memory add response is missing results")
        event_id = payload.get("eventId")
        return AddResult(
            project_id=_text(payload, "projectId"),
            results=[MemoryEvent.from_json(item) for item in raw if isinstance(item, dict)],
            event_id=event_id if isinstance(event_id, str) else None,
            status=_text(payload, "status") or "SUCCEEDED",
        )

    def add_episode(
        self,
        content: str | None = None,
        *,
        data: Mapping[str, Any] | None = None,
        source: str | None = None,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        infer: bool | None = None,
        session_id: str | None = None,
        timestamp: int | str | None = None,
        visibility: str | None = None,
        project_id: str | None = None,
    ) -> AddResult:
        """Store a raw event (an email, a ticket, a CRM update, a tool result)
        and extract memories from it. Pass ``content`` for text or ``data`` for
        a JSON record; ``source`` names where it came from ("Salesforce")."""
        if (content is None) == (data is None):
            raise ValueError("add_episode takes content or data, not both")
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=None)
        body: dict[str, Any] = {**_scope_body(scope)}
        if data is not None:
            body["type"], body["data"] = "json", dict(data)
        else:
            body["type"], body["content"] = "text", content
        for key, value in (("source", source), ("infer", infer), ("sessionId", session_id), ("timestamp", timestamp), ("visibility", visibility)):
            if value is not None and str(value).strip():
                body[key] = value
        payload = self._request("POST", self._project_path(project_id, "/episodes"), body=body)
        raw = payload.get("results")
        if not isinstance(raw, list):
            raise LlmWikiError("episode add response is missing results")
        return AddResult(
            project_id=_text(payload, "projectId"),
            results=[MemoryEvent.from_json(item) for item in raw if isinstance(item, dict)],
            event_id=None,
            status=_text(payload, "status") or "SUCCEEDED",
        )

    def conflicts(self, *, user_id: str = "", project_id: str | None = None) -> list[dict[str, Any]]:
        """Contradictions consolidation found that this user may see: between
        two shared memories, or a shared one and one of the user's own."""
        query = f"?userId={urllib.parse.quote(user_id, safe='')}" if user_id else ""
        payload = self._request("GET", self._project_path(project_id, "/memories/conflicts") + query)
        return [c for c in payload.get("conflicts") or [] if isinstance(c, dict)]

    def sync_documents(
        self,
        connector: str,
        *,
        table: str = "items",
        upserts: list[Mapping[str, Any]] | None = None,
        deletes: list[str] | None = None,
        run_id: str | None = None,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Sync records into the project's sources, idempotently.

        Each upsert is ``{id, title, content, url, updatedAt, folder, metadata}``;
        ``deletes`` are ids removed upstream. Unchanged records are no-ops, new and
        changed ones are written to ``raw/sources/<connector>/<table>/`` and ingested,
        deleted ones are removed with the wiki pages built from them. Returns the
        server's ``summary`` and per-record ``results``.
        """
        body: dict[str, Any] = {"table": table, "upserts": list(upserts or []), "deletes": list(deletes or [])}
        if run_id:
            body["runId"] = run_id
        connector_path = urllib.parse.quote(connector, safe="")
        return self._request("POST", self._project_path(project_id, f"/sync/{connector_path}"), body=body)

    def sync_records(
        self,
        connector: str,
        *,
        table: str = "items",
        upserts: list[Mapping[str, Any]] | None = None,
        deletes: list[str] | None = None,
        entity_type: str | None = None,
        id_column: str = "id",
        name_column: str | None = None,
        relations: list[Mapping[str, Any]] | None = None,
        value_columns: list[str] | None = None,
        run_id: str | None = None,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Sync table rows into the knowledge graph directly, no LLM.

        Each row (column -> value) becomes an entity of ``entity_type`` (default:
        the table name made singular) named by ``name_column`` (default: name,
        title, ...), each other column a fact about it, and each relation
        ``{column, table, predicate?}`` a link to the entity of the row whose id
        the column holds. Unchanged rows are no-ops; ``deletes`` are ids removed
        upstream. End a full load with ``sync_finish`` as for documents.
        """
        body: dict[str, Any] = {"table": table, "idColumn": id_column, "upserts": list(upserts or []), "deletes": list(deletes or [])}
        if entity_type:
            body["entityType"] = entity_type
        if name_column:
            body["nameColumn"] = name_column
        if relations:
            body["relations"] = [dict(r) for r in relations]
        if value_columns:
            body["valueColumns"] = list(value_columns)
        if run_id:
            body["runId"] = run_id
        connector_path = urllib.parse.quote(connector, safe="")
        return self._request("POST", self._project_path(project_id, f"/records/{connector_path}"), body=body)

    def record_tables(self, *, project_id: str | None = None) -> list[dict[str, Any]]:
        """Synced tables (records mode) with their row counts and columns."""
        return self._request("GET", self._project_path(project_id, "/records/tables")).get("tables") or []

    def query_records(
        self,
        table: str,
        *,
        connector: str | None = None,
        filters: list[Mapping[str, Any]] | None = None,
        group_by: str | None = None,
        aggregate: Mapping[str, Any] | None = None,
        order_by: str | None = None,
        desc: bool = False,
        limit: int | None = None,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Exact counts, sums and filters over synced rows.

        ``filters``: ``[{"column": "status", "op": "eq", "value": "open"}]`` (ops: eq, ne,
        gt, gte, lt, lte, contains, in, empty, not_empty). ``aggregate``: ``{"op": "sum",
        "column": "amount"}`` (count, count_distinct, sum, avg, min, max), optionally per
        ``group_by``. Without an aggregate, matching rows are returned.
        """
        body: dict[str, Any] = {"table": table, "filters": [dict(f) for f in filters or []], "desc": desc}
        for name, value in (("connector", connector), ("groupBy", group_by), ("aggregate", dict(aggregate) if aggregate else None), ("orderBy", order_by), ("limit", limit)):
            if value is not None:
                body[name] = value
        return self._request("POST", self._project_path(project_id, "/records/query"), body=body)

    def sync_finish(
        self,
        connector: str,
        *,
        table: str,
        run_id: str,
        allow_empty: bool = False,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """End a full load: the table's records not sent with ``run_id`` are removed.

        Refused (HTTP 409) when the run sent nothing, unless ``allow_empty``.
        """
        body: dict[str, Any] = {"table": table, "runId": run_id}
        if allow_empty:
            body["allowEmpty"] = True
        connector_path = urllib.parse.quote(connector, safe="")
        return self._request("POST", self._project_path(project_id, f"/sync/{connector_path}/finish"), body=body)

    def forget_messages(
        self,
        ids: list[str],
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Forget messages deleted upstream (by the ``id`` they were added with) and
        every memory extracted from them. Returns counts of each removed."""
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=None)
        body: dict[str, Any] = {"ids": [str(i) for i in ids], **_scope_body(scope)}
        return self._request("POST", self._project_path(project_id, "/memories/forget-messages"), body=body)

    def event(self, event_id: str, *, project_id: str | None = None) -> MemoryEventStatus:
        """How an ``async_=True`` add ended: PENDING, SUCCEEDED (with results) or FAILED."""
        payload = self._request("GET", self._project_path(project_id, f"/memories/events/{urllib.parse.quote(event_id, safe='')}"))
        raw = payload.get("event")
        if not isinstance(raw, dict):
            raise LlmWikiError("memory event response is missing event")
        return MemoryEventStatus.from_json(raw)

    def profile(
        self,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        refresh: bool = False,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> MemoryProfile:
        """The scope's current memories folded into one Markdown profile.

        Rebuilt by the server's model only when a memory changed since the
        last build (or with ``refresh=True``); otherwise served from cache.
        """
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        params = {k: v for k, v in _scope_body(scope).items() if v}
        if refresh:
            params["refresh"] = "true"
        path = "/memories/profile" + (f"?{urllib.parse.urlencode(params)}" if params else "")
        payload = self._request("GET", self._project_path(project_id, path))
        raw = payload.get("profile")
        if not isinstance(raw, dict):
            raise LlmWikiError("memory profile response is missing profile")
        return MemoryProfile.from_json(raw)

    def search(
        self,
        query: str,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        limit: int | None = None,
        top_k: int | None = None,
        include_replaced: bool | None = None,
        max_tokens: int | None = None,
        rerank: bool | None = None,
        scopes: list[str] | None = None,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> MemorySearch:
        """Search memories and the messages as written.

        ``include_replaced``: True returns replaced memories too (ranked
        lower unless the query asks about the past), False never; by default
        they join only for questions about the past ("before", "used to", a year).
        ``max_tokens`` caps the text returned (memories first, then messages);
        ``rerank`` reorders memories with the server's reranker, if configured.
        ``scopes`` picks what to read from ``user``, ``project``, ``team`` and
        ``org`` (default all): team and org memories are the organisation's,
        merged into the ranking.
        """
        text = query.strip()
        if not text:
            raise ValueError("query is required")
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        body: dict[str, Any] = {"query": text, **_scope_body(scope)}
        cap = limit if limit is not None else top_k
        if cap is not None:
            body["limit"] = cap
        if include_replaced is not None:
            body["includeReplaced"] = include_replaced
        if max_tokens is not None:
            body["maxTokens"] = max_tokens
        if rerank is not None:
            body["rerank"] = rerank
        if scopes is not None:
            body["scopes"] = scopes
        payload = self._request("POST", self._project_path(project_id, "/memories/search"), body=body)
        return MemorySearch(
            project_id=_text(payload, "projectId"),
            memories=_memories(payload.get("memories")),
            messages=_messages_found(payload.get("messages")),
        )

    def answer(
        self,
        question: str,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        limit: int | None = None,
        plan: bool | None = None,
        scopes: list[str] | None = None,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> MemoryAnswer:
        text = question.strip()
        if not text:
            raise ValueError("question is required")
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        body: dict[str, Any] = {"question": text, **_scope_body(scope)}
        if limit is not None:
            body["limit"] = limit
        if plan is not None:
            body["plan"] = plan
        if scopes is not None:
            body["scopes"] = scopes
        payload = self._request("POST", self._project_path(project_id, "/memories/answer"), body=body)
        result = payload.get("result")
        if not isinstance(result, dict):
            raise LlmWikiError("memory answer response is missing result")
        queries = result.get("queries")
        return MemoryAnswer(
            project_id=_text(payload, "projectId"),
            answer=_text(result, "answer"),
            queries=[item for item in queries if isinstance(item, str)] if isinstance(queries, list) else [],
            memories=_memories(result.get("memories")),
            messages=_messages_found(result.get("messages")),
        )

    def context(
        self,
        query: str,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        max_tokens: int | None = None,
        include: list[str] | None = None,
        limit: int | None = None,
        graph: bool | None = None,
        scopes: list[str] | None = None,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> MemoryContext:
        """What an agent should know before answering, as one prompt block.

        Layers, in this order: ``profile`` (cached), ``facts`` (knowledge
        graph, with sources), ``memories`` (with graph hops), ``messages``
        (earlier conversations) and ``passages`` (documents, off unless
        included). No model call on the server, so it can run on every turn.
        ``max_tokens`` caps the block (default 2,000).
        """
        text = query.strip()
        if not text:
            raise ValueError("query is required")
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        body: dict[str, Any] = {"query": text, **_scope_body(scope)}
        for key, value in (("maxTokens", max_tokens), ("include", include), ("limit", limit), ("graph", graph), ("scopes", scopes)):
            if value is not None:
                body[key] = value
        payload = self._request("POST", self._project_path(project_id, "/context"), body=body)
        result = payload.get("result")
        if not isinstance(result, dict):
            raise LlmWikiError("context response is missing result")
        profile = result.get("profile")
        return MemoryContext(
            project_id=_text(payload, "projectId"),
            context=_text(result, "context"),
            profile=profile if isinstance(profile, str) else None,
            facts=[f for f in result.get("facts") or [] if isinstance(f, dict)],
            memories=_memories(result.get("memories")),
            messages=_messages_found(result.get("messages")),
            passages=[p for p in result.get("passages") or [] if isinstance(p, dict)],
            tokens=int(result.get("tokens") or 0),
            took_ms=int(result.get("tookMs") or 0),
            skipped=[x for x in result.get("skipped") or [] if isinstance(x, str)],
        )

    # ── Core memory blocks ──────────────────────────────────────────────
    # Short named texts always in the agent's prompt (``context`` puts them
    # first). ``shared=True`` is a block for everyone in the project (with
    # ``agent_id``: that agent's own, e.g. its persona); editors only.

    def blocks(self, *, user_id: str = "", agent_id: str = "", project_id: str | None = None) -> list[dict[str, Any]]:
        """Every block that applies to this user and agent."""
        query = {"userId": user_id, "agentId": agent_id}
        payload = self._request("GET", self._project_path(project_id, "/memories/blocks"), query=query)
        return [b for b in payload.get("blocks") or [] if isinstance(b, dict)]

    def block(self, label: str, *, user_id: str = "", agent_id: str = "", shared: bool = False, project_id: str | None = None) -> dict[str, Any]:
        query = {"userId": user_id, "agentId": agent_id, "shared": "true" if shared else None}
        return self._request("GET", self._block_path(project_id, label), query=query).get("block") or {}

    def set_block(
        self,
        label: str,
        value: str,
        *,
        user_id: str = "",
        agent_id: str = "",
        shared: bool = False,
        description: str | None = None,
        limit: int | None = None,
        read_only: bool | None = None,
        expected_version: int | None = None,
        project_id: str | None = None,
    ) -> dict[str, Any]:
        """Write a block whole. Over its character limit is an error; ``expected_version``
        refuses the write when someone changed it since you read it."""
        body: dict[str, Any] = {"value": value, "userId": user_id, "agentId": agent_id, "shared": shared}
        for key, item in (("description", description), ("limit", limit), ("readOnly", read_only), ("expectedVersion", expected_version)):
            if item is not None:
                body[key] = item
        return self._request("POST", self._block_path(project_id, label), body=body).get("block") or {}

    def append_block(self, label: str, text: str, *, user_id: str = "", agent_id: str = "", shared: bool = False, project_id: str | None = None) -> dict[str, Any]:
        body = {"text": text, "userId": user_id, "agentId": agent_id, "shared": shared}
        return self._request("POST", self._block_path(project_id, label) + "/append", body=body).get("block") or {}

    def replace_block(
        self, label: str, old: str, new: str, *, user_id: str = "", agent_id: str = "", shared: bool = False, project_id: str | None = None
    ) -> dict[str, Any]:
        """Swap one exact passage (it must occur once); an empty ``new`` deletes it."""
        body = {"old": old, "new": new, "userId": user_id, "agentId": agent_id, "shared": shared}
        return self._request("POST", self._block_path(project_id, label) + "/replace", body=body).get("block") or {}

    def delete_block(self, label: str, *, user_id: str = "", agent_id: str = "", shared: bool = False, project_id: str | None = None) -> bool:
        query = {"userId": user_id, "agentId": agent_id, "shared": "true" if shared else None}
        return bool(self._request("DELETE", self._block_path(project_id, label), query=query).get("removed"))

    def block_history(self, label: str, *, user_id: str = "", agent_id: str = "", shared: bool = False, project_id: str | None = None) -> list[dict[str, Any]]:
        query = {"userId": user_id, "agentId": agent_id, "shared": "true" if shared else None}
        payload = self._request("GET", self._block_path(project_id, label) + "/history", query=query)
        return [h for h in payload.get("history") or [] if isinstance(h, dict)]

    def _block_path(self, project_id: str | None, label: str) -> str:
        return self._project_path(project_id, f"/memories/blocks/{urllib.parse.quote(label, safe='')}")

    # ── Organisation and team memory ─────────────────────────────────────

    def promote(
        self, memory_id: int, *, visibility: str, team: str | None = None, user_id: str = "", project_id: str | None = None
    ) -> Memory:
        """Make a project memory the team's (``visibility="team"``, ``team``) or the
        organisation's (``"org"``). Active at once for team members and org
        admins (the original then closes); otherwise waits for an admin."""
        body: dict[str, Any] = {"visibility": visibility}
        if team:
            body["team"] = team
        if user_id:
            body["userId"] = user_id
        payload = self._request("POST", self._project_path(project_id, f"/memories/{memory_id}/promote"), body=body)
        return Memory.from_json(payload.get("memory") or {})

    def org_add(self, content: str, *, visibility: str = "org", team: str | None = None, user_id: str = "", kind: str | None = None) -> MemoryEvent:
        """Write one team or organisation memory. Event ``PROPOSE`` means it waits for an admin."""
        text = content.strip()
        if not text:
            raise ValueError("content is required")
        body: dict[str, Any] = {"content": text, "visibility": visibility}
        for key, value in (("team", team), ("userId", user_id), ("kind", kind)):
            if value:
                body[key] = value
        payload = self._request("POST", "/org/memories", body=body)
        raw = payload.get("results") or []
        if not raw or not isinstance(raw[0], dict):
            raise LlmWikiError("org memory add response is missing results")
        return MemoryEvent.from_json(raw[0])

    def org_search(self, query: str, *, user_id: str = "", limit: int | None = None, scopes: list[str] | None = None) -> list[Memory]:
        """Search only the organisation's and the caller's teams' memories."""
        body: dict[str, Any] = {"query": query.strip()}
        for key, value in (("userId", user_id), ("limit", limit), ("scopes", scopes)):
            if value:
                body[key] = value
        return _memories(self._request("POST", "/org/memories/search", body=body).get("memories"))

    def org_memories(
        self, *, status: str = "active", visibility: str | None = None, team: str | None = None, user_id: str = "", limit: int | None = None
    ) -> list[Memory]:
        """List organisation memories; ``status="proposed"`` lists what waits for an admin."""
        query = {"status": status, "visibility": visibility, "team": team, "userId": user_id, "limit": limit}
        return _memories(self._request("GET", "/org/memories", query=query).get("memories"))

    def org_approve(self, memory_id: int, *, content: str | None = None, user_id: str = "") -> Memory:
        body: dict[str, Any] = {}
        if content:
            body["content"] = content
        if user_id:
            body["userId"] = user_id
        return Memory.from_json(self._request("POST", f"/org/memories/{memory_id}/approve", body=body).get("memory") or {})

    def org_reject(self, memory_id: int, *, user_id: str = "") -> bool:
        body = {"userId": user_id} if user_id else {}
        return bool(self._request("POST", f"/org/memories/{memory_id}/reject", body=body).get("removed"))

    def org_delete(self, memory_id: int, *, user_id: str = "") -> bool:
        return bool(self._request("DELETE", f"/org/memories/{memory_id}", query={"userId": user_id}).get("removed"))

    def org_forget_user(self, user_id: str) -> int:
        """Erase a person from the organisation's memory and its teams."""
        return int(self._request("DELETE", "/org/memories", query={"userId": user_id}).get("deleted") or 0)

    def teams(self, *, user_id: str = "") -> list[dict[str, Any]]:
        return [t for t in self._request("GET", "/org/teams", query={"userId": user_id}).get("teams") or [] if isinstance(t, dict)]

    def team_members(self, team: str, *, user_id: str = "") -> list[dict[str, Any]]:
        path = f"/org/teams/{urllib.parse.quote(team, safe='')}/members"
        return [m for m in self._request("GET", path, query={"userId": user_id}).get("members") or [] if isinstance(m, dict)]

    def add_team_member(self, team: str, member_id: str, *, role: str = "member", user_id: str = "") -> dict[str, Any]:
        """Add ``member_id`` to ``team`` (org admins, or the team's lead). ``role``: member or lead."""
        body: dict[str, Any] = {"memberId": member_id, "role": role}
        if user_id:
            body["userId"] = user_id
        return self._request("POST", f"/org/teams/{urllib.parse.quote(team, safe='')}/members", body=body).get("member") or {}

    def remove_team_member(self, team: str, member_id: str, *, user_id: str = "") -> bool:
        path = f"/org/teams/{urllib.parse.quote(team, safe='')}/members/{urllib.parse.quote(member_id, safe='')}"
        return bool(self._request("DELETE", path, query={"userId": user_id}).get("removed"))

    def link_memories(self, *, project_id: str | None = None) -> int:
        """Link memories written before graph links existed to their graph entities."""
        payload = self._request("POST", self._project_path(project_id, "/memories/link"), body={})
        return int(payload.get("linked") or 0)

    def list(
        self,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        limit: int | None = None,
        include_replaced: bool = False,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> list[Memory]:
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        query = _scope_body(scope)
        if limit is not None:
            query["limit"] = limit
        if include_replaced:
            query["includeReplaced"] = "true"
        payload = self._request("GET", self._project_path(project_id, "/memories"), query=query)
        return _memories(payload.get("memories"))

    def get(self, memory_id: int, *, user_id: str = "", project_id: str | None = None) -> Memory:
        """With a service key, pass ``user_id``: the call then fails (404) unless the
        memory is that user's or shared. The same for update, delete and history."""
        payload = self._request("GET", self._project_path(project_id, f"/memories/{memory_id}"), query={"userId": user_id.strip()})
        memory = payload.get("memory")
        if not isinstance(memory, dict):
            raise LlmWikiError("memory response is missing memory")
        return Memory.from_json(memory)

    def update(self, memory_id: int, content: str, *, user_id: str = "", project_id: str | None = None) -> Memory:
        text = content.strip()
        if not text:
            raise ValueError("content is required")
        body = {"content": text}
        if user_id.strip():
            body["userId"] = user_id.strip()
        payload = self._request("PATCH", self._project_path(project_id, f"/memories/{memory_id}"), body=body)
        memory = payload.get("memory")
        if not isinstance(memory, dict):
            raise LlmWikiError("memory update response is missing memory")
        return Memory.from_json(memory)

    def delete(self, memory_id: int, *, user_id: str = "", project_id: str | None = None) -> int:
        payload = self._request("DELETE", self._project_path(project_id, f"/memories/{memory_id}"), query={"userId": user_id.strip()})
        deleted = payload.get("deleted")
        if isinstance(deleted, bool) or not isinstance(deleted, (int, float)):
            raise LlmWikiError("memory delete response is missing deleted")
        return int(deleted)

    def delete_all(
        self,
        *,
        user_id: str = "",
        agent_id: str = "",
        run_id: str = "",
        all: bool = False,
        project_id: str | None = None,
        filters: Mapping[str, str] | None = None,
    ) -> int:
        scope = _scope(user_id=user_id, agent_id=agent_id, run_id=run_id, filters=filters)
        query = _scope_body(scope)
        if all:
            query["all"] = "true"
        payload = self._request("DELETE", self._project_path(project_id, "/memories"), query=query)
        deleted = payload.get("deleted")
        if isinstance(deleted, bool) or not isinstance(deleted, (int, float)):
            raise LlmWikiError("memory delete response is missing deleted")
        return int(deleted)

    def history(self, memory_id: int, *, user_id: str = "", project_id: str | None = None) -> list[HistoryEntry]:
        payload = self._request("GET", self._project_path(project_id, f"/memories/{memory_id}/history"), query={"userId": user_id.strip()})
        raw = payload.get("history")
        if not isinstance(raw, list):
            raise LlmWikiError("memory history response is missing history")
        return [HistoryEntry.from_json(item) for item in raw if isinstance(item, dict)]

    def search_wiki(
        self,
        query: str,
        *,
        top_k: int | None = None,
        include_content: bool | None = None,
        project_id: str | None = None,
    ) -> list[WikiHit]:
        text = query.strip()
        if not text:
            raise ValueError("query is required")
        body: dict[str, Any] = {"query": text}
        if top_k is not None:
            body["topK"] = top_k
        if include_content is not None:
            body["includeContent"] = include_content
        payload = self._request("POST", self._project_path(project_id, "/search"), body=body)
        raw = payload.get("results")
        if not isinstance(raw, list):
            return []
        return [WikiHit.from_json(item) for item in raw if isinstance(item, dict)]

    def search_sources(
        self,
        query: str,
        *,
        top_k: int | None = None,
        prefer_paths: list[str] | None = None,
        max_chars: int | None = None,
        project_id: str | None = None,
    ) -> list[SourcePassage]:
        text = query.strip()
        if not text:
            raise ValueError("query is required")
        body: dict[str, Any] = {"query": text}
        if top_k is not None:
            body["topK"] = top_k
        if prefer_paths:
            body["preferPaths"] = prefer_paths
        if max_chars is not None:
            body["maxChars"] = max_chars
        payload = self._request("POST", self._project_path(project_id, "/sources/search"), body=body)
        raw = payload.get("results")
        if not isinstance(raw, list):
            return []
        return [SourcePassage.from_json(item) for item in raw if isinstance(item, dict)]

    def search_graph(
        self,
        query: str,
        *,
        max_facts: int | None = None,
        project_id: str | None = None,
    ) -> GraphSearch:
        text = query.strip()
        if not text:
            raise ValueError("query is required")
        body: dict[str, Any] = {"query": text}
        if max_facts is not None:
            body["maxFacts"] = max_facts
        payload = self._request("POST", self._project_path(project_id, "/kg/search"), body=body)
        entities = payload.get("entities")
        facts = payload.get("facts")
        return GraphSearch(
            project_id=_text(payload, "projectId"),
            entities=[item for item in entities if isinstance(item, str)] if isinstance(entities, list) else [],
            facts=[GraphFact.from_json(item) for item in facts if isinstance(item, dict)] if isinstance(facts, list) else [],
            note=_optional_text(payload, "note"),
        )

    # ── Webhooks ────────────────────────────────────────────────────────
    # Memory changes pushed to your HTTPS endpoint, signed (verify_webhook).

    def webhooks(self) -> list[dict[str, Any]]:
        return [w for w in self._request("GET", "/webhooks").get("webhooks") or [] if isinstance(w, dict)]

    def create_webhook(self, url: str, *, project_id: str | None = None, events: list[str] | None = None, description: str = "") -> dict[str, Any]:
        """Returns ``{"webhook": {...}, "secret": "whsec_…"}``; the secret is shown only now.

        ``project_id``: the project (default the client's), or ``"org"`` for
        organisation memory. ``events``: e.g. ``["memory.added"]`` (default all).
        """
        body: dict[str, Any] = {"url": url, "projectId": project_id or self.project_id or "current"}
        if events:
            body["events"] = events
        if description:
            body["description"] = description
        return self._request("POST", "/webhooks", body=body)

    def delete_webhook(self, webhook_id: str) -> bool:
        return bool(self._request("DELETE", f"/webhooks/{urllib.parse.quote(webhook_id, safe='')}").get("deleted"))

    def test_webhook(self, webhook_id: str) -> dict[str, Any]:
        return self._request("POST", f"/webhooks/{urllib.parse.quote(webhook_id, safe='')}/test", body={})

    def _project_path(self, project_id: str | None, suffix: str) -> str:
        project = (project_id or self.project_id).strip() or "current"
        return f"/projects/{urllib.parse.quote(project, safe='')}{suffix}"

    def _request(
        self,
        method: str,
        path: str,
        *,
        body: dict[str, Any] | None = None,
        query: dict[str, Any] | None = None,
        auth: bool = True,
        prefix: str | None = None,
    ) -> dict[str, Any]:
        url = self.base_url + (prefix or self.prefix) + path
        if query:
            encoded = urllib.parse.urlencode({key: value for key, value in query.items() if value is not None and value != ""})
            if encoded:
                url = f"{url}?{encoded}"
        headers = {"Accept": "application/json", **self.headers}
        if auth and self.api_key:
            headers["Authorization"] = f"Bearer {self.api_key}"
        raw_body = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            raw_body = json.dumps(body, ensure_ascii=False)
        request = HttpRequest(method=method, url=url, headers=headers, body=raw_body)
        response = self._send(request)
        try:
            payload = json.loads(response.body) if response.body else {}
        except json.JSONDecodeError as exc:
            raise LlmWikiError(
                f"Memoryx API returned non-JSON response ({response.status}): {response.body[:300]}",
                response.status,
            ) from exc
        if not isinstance(payload, dict):
            raise LlmWikiError(f"Memoryx API returned a non-object response ({response.status})", response.status)
        if response.status >= 400 or payload.get("ok") is False:
            message = payload.get("error")
            detail = message if isinstance(message, str) and message else f"HTTP {response.status}"
            raise LlmWikiError(f"Memoryx API {response.status}: {detail}", response.status)
        return payload

    def _send(self, request: HttpRequest) -> HttpResponse:
        if self._transport is not None:
            return self._transport(request)
        http_request = urllib.request.Request(request.url, data=request.body.encode() if request.body else None, headers=request.headers, method=request.method)
        try:
            with urllib.request.urlopen(http_request, timeout=self.timeout) as response:
                return HttpResponse(status=response.status, body=response.read().decode())
        except urllib.error.HTTPError as exc:
            return HttpResponse(status=exc.code, body=exc.read().decode())
        except urllib.error.URLError as exc:
            where = f"llm-wiki-server at {self.base_url}" if self.hosted else "the desktop app"
            raise LlmWikiError(f"Memoryx API request failed. Is {where} running? {exc.reason}") from exc


def _first(*values: str | None) -> str | None:
    for value in values:
        if isinstance(value, str) and value.strip():
            return value
    return None


def _split_base(base_url: str) -> tuple[str, str | None]:
    raw = base_url.strip().rstrip("/") or DEFAULT_BASE_URL
    for suffix in (SERVER_PREFIX, DESKTOP_PREFIX):
        if raw.endswith(suffix):
            return raw[: -len(suffix)], suffix
    return raw, None


def _scope(*, user_id: str, agent_id: str, run_id: str, filters: Mapping[str, str] | None) -> dict[str, str]:
    filters = filters or {}

    def pick(explicit: str, *keys: str) -> str:
        if explicit.strip():
            return explicit.strip()
        for key in keys:
            value = filters.get(key)
            if isinstance(value, str) and value.strip():
                return value.strip()
        return ""

    return {
        "userId": pick(user_id, "user_id", "userId"),
        "agentId": pick(agent_id, "agent_id", "agentId"),
        "runId": pick(run_id, "run_id", "runId"),
    }


def _scope_body(scope: dict[str, str]) -> dict[str, str]:
    return {key: value for key, value in scope.items() if value}


def _messages(messages: list[Mapping[str, str]] | None) -> list[dict[str, str]]:
    if not messages:
        return []
    turns = []
    for message in messages:
        role = message.get("role")
        content = message.get("content")
        if not isinstance(role, str) or not isinstance(content, str) or not role.strip() or not content.strip():
            raise ValueError("each message needs a role and content")
        turn = {"role": role.strip(), "content": content.strip()}
        # Upstream message id: lets forget_messages remove it and what was learned from it.
        if message.get("id") not in (None, ""):
            turn["id"] = str(message.get("id"))
        turns.append(turn)
    return turns


def _memories(raw: Any) -> list[Memory]:
    if not isinstance(raw, list):
        return []
    return [Memory.from_json(item) for item in raw if isinstance(item, dict)]


def _messages_found(raw: Any) -> list[PastMessage]:
    if not isinstance(raw, list):
        return []
    return [PastMessage.from_json(item) for item in raw if isinstance(item, dict)]


def _text(data: dict[str, Any], key: str) -> str:
    value = data.get(key)
    return value if isinstance(value, str) else ""


def _optional_text(data: dict[str, Any], key: str) -> str | None:
    value = data.get(key)
    return value if isinstance(value, str) else None
