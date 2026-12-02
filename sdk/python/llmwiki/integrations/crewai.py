"""CrewAI helpers: put recalled memory in the task, then store the outcome."""

from __future__ import annotations

from typing import Any

from llmwiki.agent import AgentMemory
from llmwiki.client import MemoryClient
from llmwiki.integrations.langchain import retrieve_context, save_interaction
from llmwiki.tools import save_memory_text, search_graph_text, search_memory_text, search_sources_text


def crewai_agent_tools(agent: AgentMemory) -> list[Any]:
    """CrewAI tools for ``AgentMemory``. Put ``agent.recall_prompt(task)`` in the task description."""
    try:
        from crewai.tools import BaseTool
    except ImportError as exc:
        raise ImportError("Install crewai to use llmwiki CrewAI tools") from exc
    from pydantic import PrivateAttr

    from llmwiki.integrations._schema import args_model, runner

    class AgentMemoryTool(BaseTool):
        _call: Any = PrivateAttr()

        def _run(self, **kwargs: Any) -> str:
            return self._call(**kwargs)

    tools = []
    for spec in agent.tools():
        tool = AgentMemoryTool(name=spec.name, description=spec.description, args_schema=args_model(spec))
        tool._call = runner(spec)
        tools.append(tool)
    return tools


def user_context(client: MemoryClient, user_id: str, query: str, *, agent_id: str = "", run_id: str = "", project_id: str | None = None) -> str:
    """Memory block for a CrewAI task description."""
    return retrieve_context(client, query, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id)


def remember_result(
    client: MemoryClient,
    user_id: str,
    user_input: str,
    result: str,
    *,
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
):
    return save_interaction(
        client,
        user_input,
        result,
        user_id=user_id,
        agent_id=agent_id,
        run_id=run_id,
        project_id=project_id,
    )


def crewai_memory_tools(
    client: MemoryClient,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
) -> list[Any]:
    try:
        from crewai.tools import BaseTool
    except ImportError as exc:
        raise ImportError("Install crewai to use llmwiki CrewAI tools") from exc

    scope = {"user_id": user_id, "agent_id": agent_id, "run_id": run_id}
    if project_id:
        scope["project_id"] = project_id

    class SearchMemoryTool(BaseTool):
        name: str = "search_memory"
        description: str = "Search long-term memory. Results are fallible context, not document evidence."

        def _run(self, query: str) -> str:
            return search_memory_text(client, query, scope)

    class SaveMemoryTool(BaseTool):
        name: str = "save_memory"
        description: str = "Save one durable fact, preference, correction, or instruction."

        def _run(self, content: str) -> str:
            return save_memory_text(client, content, scope)

    class SearchSourcesTool(BaseTool):
        name: str = "search_sources"
        description: str = "Search original source documents and return cited passages."

        def _run(self, query: str) -> str:
            return search_sources_text(client, query, scope)

    class SearchKnowledgeGraphTool(BaseTool):
        name: str = "search_knowledge_graph"
        description: str = "Search typed facts extracted from source documents, with citations."

        def _run(self, query: str) -> str:
            return search_graph_text(client, query, scope)

    return [SearchMemoryTool(), SaveMemoryTool(), SearchSourcesTool(), SearchKnowledgeGraphTool()]
