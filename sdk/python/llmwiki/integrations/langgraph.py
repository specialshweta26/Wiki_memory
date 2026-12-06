"""LangGraph nodes. The graph library is optional; nodes are plain functions over ``state["messages"]``.

    agent = AgentMemory(personal, org, user_id="asha", agent_id="support")
    graph.add_node("recall", recall_node(agent))      # writes state["memory"]
    graph.add_node("model", ...)                      # system = agent.instructions() + state["memory"]
    graph.add_node("tools", ToolNode(langgraph_agent_tools(agent)))
    graph.add_node("capture", capture_node(agent))
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from llmwiki.agent import AgentMemory
from llmwiki.loop import langgraph_turn, message_text

__all__ = ["capture_node", "langgraph_agent_tools", "langgraph_turn", "recall_node"]


def langgraph_agent_tools(agent: AgentMemory) -> list[Any]:
    from llmwiki.integrations.langchain import langchain_agent_tools

    return langchain_agent_tools(agent)


def recall_node(agent: AgentMemory, *, key: str = "memory") -> Callable[[dict[str, Any]], dict[str, Any]]:
    """Put the user's standing preferences and related memories in ``state[key]``."""

    def recall(state: dict[str, Any]) -> dict[str, Any]:
        return {key: agent.recall_prompt(_last_user_text(state.get("messages") or []))}

    return recall


def context_node(agent: AgentMemory, *, key: str = "memory", max_tokens: int | None = None) -> Callable[[dict[str, Any]], dict[str, Any]]:
    """Put the one-call context for the latest user message in ``state[key]``:
    profile, knowledge-graph facts, memories and earlier messages."""

    def context(state: dict[str, Any]) -> dict[str, Any]:
        return {key: agent.context_prompt(_last_user_text(state.get("messages") or []), max_tokens=max_tokens)}

    return context


def capture_node(agent: AgentMemory, *, infer: bool = True) -> Callable[[dict[str, Any]], dict[str, Any]]:
    """Store the latest user message and the final reply after the model stops calling tools."""

    def capture(state: dict[str, Any]) -> dict[str, Any]:
        messages = state.get("messages") or []
        reply = messages[-1] if messages else None
        if reply is not None and _role(reply) == "assistant" and not _tool_calls(reply):
            agent.capture(_last_user_text(messages), message_text(reply), infer=infer)
        return {}

    return capture


def _role(message: Any) -> str:
    role = message.get("role") if isinstance(message, dict) else getattr(message, "type", "")
    return {"human": "user", "ai": "assistant"}.get(role, role or "")


def _tool_calls(message: Any) -> list[Any]:
    calls = message.get("tool_calls") if isinstance(message, dict) else getattr(message, "tool_calls", None)
    return list(calls or [])


def _last_user_text(messages: list[Any]) -> str:
    for message in reversed(messages):
        if _role(message) == "user":
            return message_text(message).strip()
    return ""
