"""LangChain tools and the retrieve-then-save helpers from the Mem0 LangChain guide."""

from __future__ import annotations

from typing import Any

from llmwiki.agent import AgentMemory
from llmwiki.client import MemoryClient
from llmwiki.tools import save_memory_text, search_graph_text, search_memory_text, search_sources_text, search_wiki_text
from llmwiki.types import AddResult


def retrieve_context(
    client: MemoryClient,
    query: str,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
    max_tokens: int | None = None,
) -> str:
    """The context block for ``query``: profile, graph facts, memories and
    earlier messages (``MemoryClient.context``), ready for a prompt."""
    block = client.context(
        query, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id, max_tokens=max_tokens
    ).context
    return block or "No relevant memories found."


def save_interaction(
    client: MemoryClient,
    user_input: str,
    assistant_response: str,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
) -> AddResult:
    return client.add(
        [
            {"role": "user", "content": user_input},
            {"role": "assistant", "content": assistant_response},
        ],
        user_id=user_id,
        agent_id=agent_id,
        run_id=run_id,
        project_id=project_id,
    )


def langchain_memory_tools(
    client: MemoryClient,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
) -> list[Any]:
    """``search_memory``, ``save_memory``, ``search_sources``, ``search_wiki``, and ``search_knowledge_graph``."""
    try:
        from langchain_core.tools import tool
    except ImportError as exc:
        raise ImportError("Install langchain-core to use llmwiki LangChain tools") from exc

    scope = _scope(user_id, agent_id, run_id, project_id)

    @tool
    def search_memory(query: str) -> str:
        """Search long-term memory for this user. Memories are fallible context, not document evidence."""
        return search_memory_text(client, query, scope)

    @tool
    def save_memory(content: str) -> str:
        """Save one durable fact, preference, correction, or instruction to long-term memory."""
        return save_memory_text(client, content, scope)

    @tool
    def search_sources(query: str) -> str:
        """Search original source documents and return cited passages."""
        return search_sources_text(client, query, scope)

    @tool
    def search_wiki(query: str) -> str:
        """Search compiled wiki pages. These are summaries, not the original documents."""
        return search_wiki_text(client, query, scope)

    @tool
    def search_knowledge_graph(query: str) -> str:
        """Search typed facts extracted from source documents, each cited to a file and page."""
        return search_graph_text(client, query, scope)

    return [search_memory, save_memory, search_sources, search_wiki, search_knowledge_graph]


def langchain_agent_tools(agent: AgentMemory) -> list[Any]:
    """LangChain tools for ``AgentMemory``: memory search/save/correct/forget, plus document,
    knowledge-graph, and wiki search when the agent has organizational knowledge."""
    try:
        from langchain_core.tools import StructuredTool
    except ImportError as exc:
        raise ImportError("Install langchain-core to use llmwiki LangChain tools") from exc
    from llmwiki.integrations._schema import args_model, runner

    return [
        StructuredTool.from_function(func=runner(spec), name=spec.name, description=spec.description, args_schema=args_model(spec))
        for spec in agent.tools()
    ]


def _scope(user_id: str, agent_id: str, run_id: str, project_id: str | None) -> dict[str, str]:
    scope = {"user_id": user_id, "agent_id": agent_id, "run_id": run_id}
    if project_id:
        scope["project_id"] = project_id
    return scope
