"""Plain-text memory tools shared by LangChain, CrewAI, and the OpenAI Agents SDK."""

from __future__ import annotations

from typing import Any

from llmwiki.client import MemoryClient
from llmwiki.prompt import format_graph, format_memory_prompt, format_sources, format_wiki


def search_memory_text(client: MemoryClient, query: str, scope: dict[str, Any] | None = None) -> str:
    found = client.search(query, **_scope_kwargs(scope))
    if not found.memories and not found.messages:
        return "No relevant memories found."
    parts: list[str] = []
    block = format_memory_prompt(found.memories)
    if block:
        parts.append(block)
    if found.messages:
        parts.append("Past messages:")
        for message in found.messages:
            parts.append(f"- {message.speaker}: {message.content}")
    return "\n".join(parts)


def save_memory_text(client: MemoryClient, content: str, scope: dict[str, Any] | None = None, *, kind: str | None = None) -> str:
    saved = client.add(content, infer=False, kind=kind, **_scope_kwargs(scope))
    if not saved.results:
        return "Nothing saved."
    return "Saved: " + "; ".join(f"{event.event} #{event.id} {event.memory}" for event in saved.results)


def search_sources_text(client: MemoryClient, query: str, scope: dict[str, Any] | None = None) -> str:
    passages = client.search_sources(query, **_project_kwargs(scope))
    return format_sources(passages) or "No source passages matched."


def search_wiki_text(client: MemoryClient, query: str, scope: dict[str, Any] | None = None) -> str:
    hits = client.search_wiki(query, **_project_kwargs(scope))
    return format_wiki(hits) or "No wiki pages matched."


def search_graph_text(client: MemoryClient, query: str, scope: dict[str, Any] | None = None) -> str:
    graph = client.search_graph(query, **_project_kwargs(scope))
    return format_graph(graph) or "No knowledge graph facts matched."


def _scope_kwargs(scope: dict[str, Any] | None) -> dict[str, Any]:
    scope = scope or {}
    kwargs: dict[str, Any] = {}
    for key in ("user_id", "agent_id", "run_id", "project_id"):
        value = scope.get(key)
        if isinstance(value, str) and value.strip():
            kwargs[key] = value.strip()
    return kwargs


def _project_kwargs(scope: dict[str, Any] | None) -> dict[str, Any]:
    scope = scope or {}
    project_id = scope.get("project_id")
    if isinstance(project_id, str) and project_id.strip():
        return {"project_id": project_id.strip()}
    return {}
