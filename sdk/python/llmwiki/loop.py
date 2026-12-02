"""The recall → answer → capture loop used by every framework adapter."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from llmwiki.client import MemoryClient
from llmwiki.prompt import evidence_prompt, format_memory_prompt
from llmwiki.types import ChatTurn, Memory, MemoryEvent


def message_text(message: Any) -> str:
    """Text of a string, a ``{role, content}`` dict, or an object with ``content``."""
    if message is None:
        return ""
    if isinstance(message, str):
        return message
    content = message.get("content") if isinstance(message, dict) else getattr(message, "content", "")
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for block in content:
            if isinstance(block, str):
                parts.append(block)
            elif isinstance(block, dict):
                text = block.get("text") or block.get("content") or ""
                if isinstance(text, str) and text:
                    parts.append(text)
        return "\n".join(parts)
    return str(content or "")


def chat_turn(
    client: MemoryClient,
    user_input: str,
    generate: Callable[[str, str], str],
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
    capture: bool = True,
) -> ChatTurn:
    """Search memory, call ``generate(user_input, system)``, then store the turn.

    ``system`` is empty when nothing relevant is stored. ``generate`` receives
    that block so the framework can put it in its own system message.
    """
    text = user_input.strip()
    if not text:
        raise ValueError("user_input is required")
    memories = recall_memories(client, text, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id)
    system = format_memory_prompt(memories)
    reply = generate(text, system)
    events: list[MemoryEvent] = []
    if capture:
        saved = client.add(
            [
                {"role": "user", "content": text},
                {"role": "assistant", "content": reply},
            ],
            user_id=user_id,
            agent_id=agent_id,
            run_id=run_id,
            project_id=project_id,
        )
        events = saved.results
    return ChatTurn(reply=reply, system=system, memories=memories, events=events)


STANDING_KINDS = frozenset({"preference", "correction", "procedure"})


def recall_memories(
    client: MemoryClient,
    query: str,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
    standing_limit: int = 10,
    top_k: int | None = None,
) -> list[Memory]:
    """Standing preferences and corrections, then memories related to ``query``.

    A preference such as "answer in three bullets" rarely matches the words of
    the next question, so search alone drops it.
    """
    scope = {"user_id": user_id, "agent_id": agent_id, "run_id": run_id, "project_id": project_id}
    standing = [memory for memory in client.list(limit=50, **scope) if memory.kind in STANDING_KINDS][:standing_limit]
    related = client.search(query, top_k=top_k, **scope).memories if query.strip() else []
    return list({memory.id: memory for memory in standing + related}.values())


def gather_evidence(
    client: MemoryClient,
    query: str,
    *,
    project_id: str | None = None,
    top_k: int | None = None,
    max_facts: int | None = None,
) -> str:
    """Cited wiki pages, source passages, and knowledge-graph facts for one question."""
    passages = client.search_sources(query, top_k=top_k, project_id=project_id)
    wiki = client.search_wiki(query, top_k=top_k, project_id=project_id)
    graph = client.search_graph(query, max_facts=max_facts, project_id=project_id)
    return evidence_prompt(passages=passages, wiki=wiki, graph=graph)


def langgraph_turn(client: MemoryClient, llm: Callable[[str, list[Any]], Any], state: dict[str, Any], *, instructions: str = "") -> dict[str, Any]:
    """One LangGraph node: recall, call ``llm(system, messages)``, capture, return ``{messages: [reply]}``.

    State uses ``messages`` plus ``user_id`` (or ``mem0_user_id``), and optional
    ``agent_id``, ``run_id``, and ``project_id``.
    """
    messages = list(state.get("messages") or [])
    if not messages:
        raise ValueError("state.messages is required")
    user_text = message_text(messages[-1]).strip()
    if not user_text:
        raise ValueError("the latest message has no text")
    user_id = str(state.get("user_id") or state.get("mem0_user_id") or "")
    agent_id = str(state.get("agent_id") or "")
    run_id = str(state.get("run_id") or "")
    project_id = state.get("project_id")
    project = project_id if isinstance(project_id, str) else None

    def generate(_text: str, system: str) -> str:
        prelude = instructions.strip()
        full_system = "\n\n".join(part for part in (prelude, system) if part)
        return message_text(llm(full_system, messages)).strip()

    turn = chat_turn(
        client,
        user_text,
        generate,
        user_id=user_id,
        agent_id=agent_id,
        run_id=run_id,
        project_id=project,
    )
    return {"messages": [{"role": "assistant", "content": turn.reply}]}
