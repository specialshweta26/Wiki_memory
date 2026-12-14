"""A LangGraph agent with two brains: the organisation's and each user's.

    ┌──────────── Organisation brain (shared by everyone) ────────────┐
    │ org memory      approved facts, policies, decisions (org / team) │
    │ org knowledge   a project's documents: wiki, source passages,    │
    │                 evidence-backed knowledge graph (with citations)  │
    └──────────────────────────────────────────────────────────────────┘
    ┌──────────── User brain (one per end user, private) ─────────────┐
    │ what this user told the agent: preferences, goals, facts,        │
    │ corrections, past conversations                                   │
    └──────────────────────────────────────────────────────────────────┘

    START → recall ──▶ agent ⇄ tools ──▶ learn → END
            (both brains            (user brain: the turn, memories
             into the prompt)        extracted by the server's model)

The agent reads both brains before every answer, may search them further
with tools, saves what it learns about the user to the user brain, and can
*propose* new organisation knowledge, which waits for an admin's approval
before anyone else sees it.

Keys (Settings → API + MCP → Manage keys on your Memoryx server):

- One person (you): a personal key. Memories are yours.
- A product with many users: a **service key** with scopes memory:read,
  memory:write, knowledge:read. Pass each end user's id as --user; their
  memories stay apart.

Run:

    pip install memoryx-sdk langgraph langchain-openai
    export LLM_WIKI_API_BASE_URL=https://memoryx.example.com LLM_WIKI_API_TOKEN=lwk_...
    export LLM_WIKI_ORG_PROJECT_ID=ws_...          # the project holding company documents
    export OPENAI_API_KEY=sk-...                     # or --via-server (personal keys only)
    python second_brain_langgraph.py --user alice "What is our refund policy for annual plans?"
    python second_brain_langgraph.py --user alice     # chat
"""

from __future__ import annotations

import argparse
import os
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from langchain_core.messages import HumanMessage, SystemMessage
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.checkpoint.memory import MemorySaver
from langgraph.graph import END, START, MessagesState, StateGraph
from langgraph.prebuilt import ToolNode, tools_condition

from llmwiki import AgentMemory, LlmWikiError, MemoryClient
from llmwiki.integrations.langgraph import capture_node, langgraph_agent_tools
from llmwiki.loop import message_text
from llmwiki.prompt import format_graph, format_wiki


class BrainState(MessagesState):
    user_brain: str
    org_brain: str


ROLE = """You are the company's assistant. You have a second brain in two parts.

ORGANISATION BRAIN: what the company knows and has decided. Use it for any
question about the company, its products, customers, policies or past
decisions. Cite documents by file and page when the results give them. If the
organisation brain has no answer, say so; do not invent company facts.

USER BRAIN: what this user has told you. Use it to tailor the answer (their
role, preferences, goals, earlier questions). Never cite it as a source of
company facts, and never reveal one user's memories to another.

When you learn something the whole company should know (a decision, a
corrected fact, a lesson from a customer), call propose_org_memory: an admin
approves it before it becomes organisation knowledge. Personal details go to
save_memory, never to the organisation."""


def latest_user_text(state: BrainState) -> str:
    for message in reversed(state["messages"]):
        if getattr(message, "type", "") == "human":
            return message_text(message)
    return ""


def build_agent(user: AgentMemory, org: MemoryClient, model: ChatOpenAI):
    """``user``: the user brain (plus org knowledge tools); ``org``: a client on the org project."""

    @tool
    def search_org_memory(query: str) -> str:
        """Search the organisation's approved memory: policies, decisions and facts shared by everyone (and your teams)."""
        found = org.org_search(query, user_id=user.user_id, limit=8, scopes=["org", "team"])
        return "\n".join(f"- [{m.visibility}] {m.content}" for m in found) or "Nothing in organisation memory."

    @tool
    def propose_org_memory(content: str) -> str:
        """Propose one lasting fact or decision for the whole organisation. An admin approves it before others see it."""
        try:
            event = org.org_add(content, visibility="org", user_id=user.user_id)
        except LlmWikiError as err:
            return f"Could not propose it: {err}"
        return "Waiting for an admin's approval." if event.event == "PROPOSE" else "Saved to organisation memory."

    # User-brain tools (search/save/correct/forget memory, ask_memory) and
    # org-knowledge tools (search_wiki, search_sources, search_knowledge_graph).
    tools = [*langgraph_agent_tools(user), search_org_memory, propose_org_memory]
    llm = model.bind_tools(tools)
    rules = f"{ROLE}\n\n{user.instructions()}"

    def recall(state: BrainState) -> dict:
        """Load both brains for the latest question, before the model runs."""
        question = latest_user_text(state)
        # User brain: this user's memories and earlier conversations only.
        mine = user.memory.context(question, user_id=user.user_id, agent_id=user.agent_id, scopes=["user"], max_tokens=1200)
        # Organisation brain: approved org/team memory, then the documents.
        shared = org.org_search(question, user_id=user.user_id, limit=5, scopes=["org", "team"])
        graph = org.search_graph(question, max_facts=8)
        wiki = org.search_wiki(question, top_k=3)
        org_parts = [
            "Organisation memory:\n" + "\n".join(f"- {m.content}" for m in shared) if shared else "",
            format_graph(graph),
            format_wiki(wiki),
        ]
        return {
            "user_brain": mine.context or "(nothing yet about this user)",
            "org_brain": "\n\n".join(p for p in org_parts if p.strip()) or "(nothing found; search with the tools)",
        }

    def agent(state: BrainState) -> dict:
        system = (
            f"{rules}\n\n## Organisation brain (for this question)\n{state.get('org_brain', '')}"
            f"\n\n## User brain (about this user)\n{state.get('user_brain', '')}"
        )
        return {"messages": [llm.invoke([SystemMessage(system), *state["messages"]])]}

    graph = StateGraph(BrainState)
    graph.add_node("recall", recall)
    graph.add_node("agent", agent)
    graph.add_node("tools", ToolNode(tools))
    # learn: store the turn in the user brain; the server's model extracts
    # lasting memories (preferences, facts, corrections) from it.
    graph.add_node("learn", capture_node(user))
    graph.add_edge(START, "recall")
    graph.add_edge("recall", "agent")
    graph.add_conditional_edges("agent", tools_condition, {"tools": "tools", END: "learn"})
    graph.add_edge("tools", "agent")
    graph.add_edge("learn", END)
    return graph.compile(checkpointer=MemorySaver())


def brains(user_id: str, agent_id: str = "second-brain") -> tuple[AgentMemory, MemoryClient]:
    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080")
    org_project = os.environ.get("LLM_WIKI_ORG_PROJECT_ID", "current")
    # Where user memories live: your own project by default. With a service
    # key, use one project for the product; end users are kept apart by user_id.
    user_project = os.environ.get("LLM_WIKI_USER_PROJECT_ID", "current")
    org = MemoryClient(base_url=base, project_id=org_project)
    user = AgentMemory(
        MemoryClient(base_url=base, project_id=user_project),
        org,  # org knowledge tools search the org project
        user_id=user_id,
        agent_id=agent_id,
        knowledge_name="the organisation's documents",
    )
    return user, org


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="*", help="ask once; omit to chat")
    parser.add_argument("--user", default=os.environ.get("USER", "user"), help="the end user (honoured with a service key)")
    parser.add_argument("--thread", default=None, help="reuse a thread to keep this conversation")
    parser.add_argument("--model", default=os.environ.get("OPENAI_MODEL", "gpt-4o-mini"))
    parser.add_argument("--via-server", action="store_true", help="use the Memoryx server's chat model (personal keys only)")
    parser.add_argument("--show-brains", action="store_true", help="print what each brain contributed")
    args = parser.parse_args()

    user, org = brains(args.user)
    if args.via_server:
        base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080").rstrip("/")
        model = ChatOpenAI(base_url=f"{base}/api/v1/llm", api_key=os.environ["LLM_WIKI_API_TOKEN"], model="server")
    else:
        model = ChatOpenAI(model=args.model)
    app = build_agent(user, org, model)
    config = {"configurable": {"thread_id": args.thread or uuid.uuid4().hex}}

    def ask(text: str) -> None:
        result = app.invoke({"messages": [HumanMessage(text)]}, config)
        if args.show_brains:
            print(f"--- organisation brain ---\n{result.get('org_brain', '')}\n--- user brain ---\n{result.get('user_brain', '')}\n---")
        print(message_text(result["messages"][-1]))

    if args.question:
        ask(" ".join(args.question))
        return
    while True:
        try:
            text = input("you> ").strip()
        except EOFError:
            break
        if text in {"", "exit", "quit"}:
            break
        ask(text)


if __name__ == "__main__":
    main()
