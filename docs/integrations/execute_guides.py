"""Execute the integration guides against a running Agilitas-Mind server.

    LLM_WIKI_API_TOKEN=lwk_... LLM_WIKI_PROJECT_ID=prj_... \\
      python docs/integrations/execute_guides.py

The model call in each guide is a local function, so this run checks the memory
round trip without a second API key. Point that function at your framework model
in production. CrewAI imports on Python 3.12.
"""

from __future__ import annotations

import asyncio
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

from llmwiki import MemoryClient, chat_turn
from llmwiki.integrations.langchain import langchain_memory_tools, retrieve_context, save_interaction
from llmwiki.integrations.langgraph import langgraph_turn
from llmwiki.integrations.openai_agents import openai_memory_tools

BASE = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080")
PROJECT = os.environ["LLM_WIKI_PROJECT_ID"]
TOKEN = os.environ["LLM_WIKI_API_TOKEN"]
USER = "asha"
AGENT = "docs-guide"
created: list[int] = []


def section(title: str) -> None:
    print(f"\n== {title}")


def clip(text: str, lines: int = 8) -> str:
    body = "\n".join(text.splitlines()[:lines])
    return body


def keep(text: str) -> None:
    for line in text.splitlines():
        for part in line.split():
            if part.startswith("#") and part[1:].isdigit():
                created.append(int(part[1:]))


def travel_reply(system: str) -> str:
    if "Airbnb" in system or "beach" in system:
        return "Book an Airbnb by the beach."
    return "No stay preference stored."


def langchain_guide(client: MemoryClient) -> None:
    section("LangChain")
    tools = {tool.name: tool for tool in langchain_memory_tools(client, user_id=USER, agent_id=AGENT, project_id=PROJECT)}
    saved = tools["save_memory"].invoke({"content": "I am more of a beach person than a mountain person."})
    print(saved)
    keep(saved)
    saved = tools["save_memory"].invoke({"content": "I like Airbnb more."})
    print(saved)
    keep(saved)
    context = retrieve_context(client, "beach Airbnb", user_id=USER, agent_id=AGENT, project_id=PROJECT)
    print(clip(context, 4))
    reply = travel_reply(context)
    print("reply:", reply)
    result = save_interaction(client, "Should I stay in an Airbnb?", reply, user_id=USER, agent_id=AGENT, project_id=PROJECT)
    print("save_interaction events:", [event.id for event in result.results])
    for event in result.results:
        if event.id:
            created.append(event.id)


def langgraph_guide(client: MemoryClient) -> None:
    section("LangGraph")
    from langgraph.graph import END, START, StateGraph

    def llm(system: str, _messages: list) -> dict:
        return {"role": "assistant", "content": travel_reply(system)}

    def chatbot(state: dict) -> dict:
        return langgraph_turn(client, llm, state, instructions="You are a travel planner.")

    graph = StateGraph(dict)
    graph.add_node("chatbot", chatbot)
    graph.add_edge(START, "chatbot")
    graph.add_edge("chatbot", END)
    result = graph.compile().invoke(
        {
            "messages": [{"role": "user", "content": "Should I stay in an Airbnb?"}],
            "user_id": USER,
            "agent_id": AGENT,
            "project_id": PROJECT,
        }
    )
    print("assistant:", result["messages"][0]["content"])


def openai_guide(client: MemoryClient) -> None:
    section("OpenAI Agents SDK")
    from agents.tool_context import ToolContext

    tools = {tool.name: tool for tool in openai_memory_tools(client, user_id=USER, agent_id=AGENT, project_id=PROJECT)}

    async def call(name: str, payload: dict) -> str:
        raw = json.dumps(payload)
        ctx = ToolContext(None, tool_name=name, tool_call_id="call_docs", tool_arguments=raw)
        return await tools[name].on_invoke_tool(ctx, raw)

    print(clip(asyncio.run(call("search_memory", {"query": "Airbnb beach"})), 6))
    saved = asyncio.run(call("save_memory", {"content": "I prefer trains to flights."}))
    print(saved)
    keep(saved)


def crewai_guide(client: MemoryClient) -> None:
    from llmwiki.integrations.crewai import crewai_memory_tools, remember_result, user_context

    section("CrewAI")
    context = user_context(client, USER, "beach Airbnb", agent_id=AGENT, project_id=PROJECT)
    print(clip(context, 6))
    tools = {tool.name: tool for tool in crewai_memory_tools(client, user_id=USER, agent_id=AGENT, project_id=PROJECT)}
    saved = tools["save_memory"].run("I like late breakfasts.")
    print(saved)
    keep(saved)
    result = remember_result(client, USER, "Plan breakfast", "Keep it late.", agent_id=AGENT, project_id=PROJECT)
    print("remember_result events:", [event.id for event in result.results])
    for event in result.results:
        if event.id:
            created.append(event.id)


def mcp_guide(client: MemoryClient) -> None:
    section("MCP llm_wiki_memory")
    saved = client.add("I want aisle seats.", user_id=USER, agent_id=AGENT, project_id=PROJECT)
    print("add", [(event.event, event.id, event.memory) for event in saved.results])
    for event in saved.results:
        if event.id:
            created.append(event.id)
    found = client.search("aisle seat", user_id=USER, agent_id=AGENT, project_id=PROJECT, limit=3)
    for memory in found.memories:
        print(f"- [{memory.kind}] {memory.content}")


def chat_turn_guide(client: MemoryClient) -> None:
    section("Python chat_turn")
    turn = chat_turn(
        client,
        "Should I book an Airbnb by the beach?",
        lambda _text, system: travel_reply(system),
        user_id=USER,
        agent_id=AGENT,
        project_id=PROJECT,
    )
    print(clip(turn.system, 4))
    print("reply:", turn.reply)
    print("events:", [event.id for event in turn.events])
    for event in turn.events:
        if event.id:
            created.append(event.id)


def main() -> None:
    client = MemoryClient(api_key=TOKEN, base_url=BASE, project_id=PROJECT)
    only = {name for name in os.environ.get("LLM_WIKI_ONLY", "").split(",") if name}
    print(f"web app {BASE}  project {PROJECT}")

    def want(name: str) -> bool:
        return not only or name in only

    if want("langchain"):
        langchain_guide(client)
    if want("langgraph"):
        langgraph_guide(client)
    if want("openai"):
        openai_guide(client)
    if want("crewai"):
        try:
            crewai_guide(client)
        except ImportError as exc:
            section("CrewAI")
            print(exc)
            print("Install crewai on Python 3.12 and run this file with that interpreter.")
    if want("mcp"):
        mcp_guide(client)
    if want("chat_turn"):
        chat_turn_guide(client)
    node = ROOT / "docs" / "integrations" / "execute_node.mjs"
    if node.is_file() and want("node") and os.environ.get("LLM_WIKI_SKIP_NODE") != "1":
        section("Node guides")
        subprocess.run(["node", str(node)], cwd=str(ROOT), check=False)


if __name__ == "__main__":
    try:
        main()
    finally:
        if created and os.environ.get("LLM_WIKI_API_TOKEN") and os.environ.get("LLM_WIKI_KEEP") != "1":
            client = MemoryClient(api_key=TOKEN, base_url=BASE, project_id=PROJECT)
            deleted = []
            for memory_id in sorted(set(created)):
                try:
                    deleted.append(client.delete(memory_id))
                except Exception as exc:
                    print("delete failed", memory_id, exc)
            print("\ndeleted tracked memories", deleted)
