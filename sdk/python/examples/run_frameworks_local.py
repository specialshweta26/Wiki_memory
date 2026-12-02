"""Run every framework adapter against the local web app.

    LLM_WIKI_API_TOKEN=lwk_... LLM_WIKI_PROJECT_ID=prj_... \\
      python examples/run_frameworks_local.py

The token is a personal key from the web app at http://127.0.0.1:8080.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from llmwiki import MemoryClient
from llmwiki.integrations.langchain import langchain_memory_tools
from llmwiki.integrations.langgraph import langgraph_turn
from llmwiki.integrations.crewai import crewai_memory_tools
from llmwiki.integrations.openai_agents import openai_memory_tools

BASE = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080")
PROJECT = os.environ["LLM_WIKI_PROJECT_ID"]
TOKEN = os.environ["LLM_WIKI_API_TOKEN"]
created: list[int] = []


def section(title: str) -> None:
    print(f"\n== {title}")


def keep(text: str) -> None:
    for line in text.splitlines():
        if line.startswith("Saved:") or line.startswith("add "):
            for part in line.split():
                if part.startswith("#") and part[1:].isdigit():
                    created.append(int(part[1:]))


def main() -> None:
    client = MemoryClient(api_key=TOKEN, base_url=BASE, project_id=PROJECT)
    print(f"web app {BASE}  project {PROJECT}")

    section("LangChain tools")
    scope = dict(user_id="shweta", agent_id="travel-agent", project_id=PROJECT)
    tools = {tool.name: tool for tool in langchain_memory_tools(client, **scope)}
    saved = tools["save_memory"].invoke({"content": "I am more of a beach person than a mountain person."})
    print(saved)
    keep(saved)
    saved = tools["save_memory"].invoke({"content": "I like Airbnb more."})
    print(saved)
    keep(saved)
    print(tools["search_memory"].invoke({"query": "beach Airbnb"}))
    print(tools["search_sources"].invoke({"query": "notes"})[:400])

    section("LangGraph node")
    from langgraph.graph import END, START, StateGraph

    def llm(system: str, _messages: list) -> dict:
        reply = "Book an Airbnb by the beach." if "Airbnb" in system or "beach" in system else "No stay preference stored."
        return {"role": "assistant", "content": reply}

    def chatbot(state: dict) -> dict:
        return langgraph_turn(client, llm, state, instructions="You are a travel planner.")

    graph = StateGraph(dict)
    graph.add_node("chatbot", chatbot)
    graph.add_edge(START, "chatbot")
    graph.add_edge("chatbot", END)
    result = graph.compile().invoke({"messages": [{"role": "user", "content": "Should I stay in an Airbnb?"}], "mem0_user_id": "shweta", "agent_id": "travel-agent", "project_id": PROJECT})
    print("assistant:", result["messages"][0]["content"])

    section("OpenAI Agents SDK tools")
    oai = {tool.name: tool for tool in openai_memory_tools(client, **scope)}
    from agents.tool_context import ToolContext

    async def call(name: str, payload: dict) -> str:
        raw = json.dumps(payload)
        ctx = ToolContext(None, tool_name=name, tool_call_id="call_demo", tool_arguments=raw)
        return await oai[name].on_invoke_tool(ctx, raw)

    print(asyncio.run(call("search_memory", {"query": "Airbnb beach"})))
    saved = asyncio.run(call("save_memory", {"content": "I prefer trains to flights."}))
    print(saved)
    keep(saved)

    section("CrewAI tools")
    if os.environ.get("LLM_WIKI_SKIP_CREWAI") == "1":
        print("CrewAI runs in the Python 3.12 step that follows.")
        return
    try:
        crew = {tool.name: tool for tool in crewai_memory_tools(client, **scope)}
    except ImportError as exc:
        print(exc)
    else:
        print(crew["search_memory"].run("beach Airbnb"))
        saved = crew["save_memory"].run("I like late breakfasts.")
        print(saved)
        keep(saved)


if __name__ == "__main__":
    main()
    if created:
        print("created", sorted(set(created)))
