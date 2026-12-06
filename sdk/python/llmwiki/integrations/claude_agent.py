"""Claude Agent SDK helpers: memory in the system prompt, the memory MCP
server as a tool, and the turn stored afterwards.

The Claude Agent SDK is not imported here; these return plain values you pass
to its options yourself::

    from llmwiki.integrations.claude_agent import memory_system_prompt, memory_mcp_server, remember_turn

    system = memory_system_prompt(client, question, "You help with travel plans.", user_id=uid)
    servers = {"memory": memory_mcp_server(client)}
    # ... run the agent with that system prompt and those MCP servers ...
    remember_turn(client, question, reply, user_id=uid)
"""

from __future__ import annotations

from typing import Any

from llmwiki.client import AddResult, MemoryClient
from llmwiki.integrations.langchain import save_interaction


def memory_system_prompt(
    client: MemoryClient,
    query: str,
    instructions: str = "",
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
    max_tokens: int | None = None,
) -> str:
    """Your instructions plus what memory holds for ``query`` (one ``/context`` call, no model call)."""
    block = ""
    if query.strip():
        block = client.context(
            query, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id, max_tokens=max_tokens
        ).context
    if not block:
        return instructions
    return f"{instructions}\n\n# What you know\n{block}".strip()


def memory_mcp_server(
    client: MemoryClient,
    *,
    command: str = "npx",
    args: list[str] | None = None,
) -> dict[str, Any]:
    """A stdio MCP server entry for the Agilitas-Mind MCP server, pointed at
    the same server and token as ``client``. Its ``llm_wiki_memory`` tool lets
    the agent search, save and read context itself."""
    env = {"LLM_WIKI_API_BASE_URL": client.base_url}
    if client.api_key:
        env["LLM_WIKI_API_TOKEN"] = client.api_key
    return {"type": "stdio", "command": command, "args": args if args is not None else ["-y", "llm-wiki-mcp-server"], "env": env}


def remember_turn(
    client: MemoryClient,
    user_input: str,
    reply: str,
    *,
    user_id: str = "",
    agent_id: str = "",
    run_id: str = "",
    project_id: str | None = None,
) -> AddResult:
    """Store one exchange; memories are extracted from what the person said."""
    return save_interaction(client, user_input, reply, user_id=user_id, agent_id=agent_id, run_id=run_id, project_id=project_id)
