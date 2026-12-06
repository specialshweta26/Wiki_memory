"""OpenAI Agents SDK function tools bound to one user, agent, and run.

The tools close over the scope, so the model cannot write another user's memory
by passing a different id.
"""

from __future__ import annotations

from typing import Any

from llmwiki.agent import AgentMemory
from llmwiki.client import MemoryClient
from llmwiki.tools import save_memory_text, search_graph_text, search_memory_text, search_sources_text, search_wiki_text


def openai_agent_tools(agent: AgentMemory) -> list[Any]:
    """OpenAI Agents SDK function tools for ``AgentMemory``."""
    try:
        from agents import FunctionTool
    except ImportError as exc:
        raise ImportError("Install openai-agents to use llmwiki OpenAI Agents tools") from exc

    def make(name: str):
        async def invoke(_ctx: Any, arguments: str) -> str:
            return agent.call_tool(name, arguments)

        return invoke

    return [
        FunctionTool(
            name=spec.name,
            description=spec.description,
            params_json_schema=spec.parameters,
            on_invoke_tool=make(spec.name),
            strict_json_schema=False,
        )
        for spec in agent.tools()
    ]


def openai_memory_tools(
    client: MemoryClient,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
) -> list[Any]:
    try:
        from agents import function_tool
    except ImportError as exc:
        raise ImportError("Install openai-agents to use llmwiki OpenAI Agents tools") from exc

    scope = {"user_id": user_id, "agent_id": agent_id, "run_id": run_id}
    if project_id:
        scope["project_id"] = project_id

    @function_tool
    def search_memory(query: str) -> str:
        """Search long-term memory. Results are fallible context, not document evidence."""
        return search_memory_text(client, query, scope)

    @function_tool
    def save_memory(content: str) -> str:
        """Save a durable fact, preference, correction, or instruction to long-term memory."""
        return save_memory_text(client, content, scope)

    @function_tool
    def search_sources(query: str) -> str:
        """Search original documents and return cited passages."""
        return search_sources_text(client, query, scope)

    @function_tool
    def search_wiki(query: str) -> str:
        """Search compiled wiki summaries."""
        return search_wiki_text(client, query, scope)

    @function_tool
    def search_knowledge_graph(query: str) -> str:
        """Search typed facts extracted from source documents, with file and page citations."""
        return search_graph_text(client, query, scope)

    return [search_memory, save_memory, search_sources, search_wiki, search_knowledge_graph]


def memory_instructions(
    client: MemoryClient,
    instructions: str,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
    max_tokens: int | None = None,
):
    """Dynamic instructions for an OpenAI Agents SDK ``Agent``: your
    instructions plus the memory context for the latest user message.

    ``Agent(name=..., instructions=memory_instructions(client, "You help...", user_id=uid))``.
    The SDK calls it with the run context and the agent before each model call.
    """

    def build(run_context: Any, _agent: Any) -> str:
        query = _latest_user_text(getattr(run_context, "context", None))
        if not query:
            return instructions
        block = client.context(
            query, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id, max_tokens=max_tokens
        ).context
        return f"{instructions}\n\n# What you know\n{block}" if block else instructions

    return build


def _latest_user_text(context: Any) -> str:
    """The latest user message from a run context: a string, a dict with
    ``query`` or ``messages``, or an object with those attributes."""
    if isinstance(context, str):
        return context.strip()
    query = context.get("query") if isinstance(context, dict) else getattr(context, "query", None)
    if isinstance(query, str) and query.strip():
        return query.strip()
    messages = context.get("messages") if isinstance(context, dict) else getattr(context, "messages", None)
    for message in reversed(messages or []):
        role = message.get("role") if isinstance(message, dict) else getattr(message, "role", "")
        content = message.get("content") if isinstance(message, dict) else getattr(message, "content", "")
        if role == "user" and isinstance(content, str) and content.strip():
            return content.strip()
    return ""
