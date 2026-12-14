"""A customer support agent on LangGraph with Memoryx as its second brain.

    Organisation brain (shared by every agent and conversation)
      SOPs fed by feed_sops.py: exact passages, wiki pages, graph facts
      Approved support lessons in organisation memory (agents propose, an admin approves)
    Customer brain (one per customer, private)
      What this customer told us: preferences, past problems, promises made
    Company systems (backend.py): customer details, order status, returns

    START → recall ─▶ agent ⇄ tools ─▶ learn → END
            SOPs +                     the turn goes to the customer's
            customer memory            brain; lasting facts are extracted

Keys (on https://memoryx.onrender.com → Settings → API + MCP → Manage keys):
a **service key** with scopes memory:read, memory:write, knowledge:read. The
customer id is sent as user_id, so every customer's memory stays separate.

    export LLM_WIKI_API_BASE_URL=https://memoryx.onrender.com
    export LLM_WIKI_API_TOKEN=lwk_...       # the service key
    export SOP_PROJECT_ID=ws_...             # where feed_sops.py put the SOPs
    export OPENAI_API_KEY=sk-...
    python support_bot.py --customer cus_1002 "My boots still haven't arrived, where are they?"
    python support_bot.py --customer cus_1001  # chat
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from langchain_core.messages import HumanMessage, SystemMessage
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.checkpoint.memory import MemorySaver
from langgraph.graph import END, START, MessagesState, StateGraph
from langgraph.prebuilt import ToolNode, tools_condition

from backend import Backend
from llmwiki import AgentMemory, LlmWikiError, MemoryClient
from llmwiki.integrations.langgraph import capture_node, langgraph_agent_tools
from llmwiki.loop import message_text
from llmwiki.prompt import format_sources

RENDER = "https://memoryx.onrender.com"
# Where feed_sops.py puts the SOPs in the project (connector "sops", table "support").
SOP_FOLDER = "raw/sources/sops/"

ROLE = """You are a customer support agent for Acme Outdoor.

Follow the company's SOPs exactly. The relevant SOP passages are below; search
for more with search_sources when a case needs a rule you don't have. Quote
the SOP id (e.g. SOP-RET-01) when you apply a rule with a limit or a date.
Never make up a policy, a limit or a date: if the SOPs don't cover it, say you
will check and escalate.

Look facts up before stating them: get_customer_details, get_order_status,
get_return_details. Only the signed-in customer's data is available. The
lookups give day counts (days_since_last_scan, days_past_promised_date, ...):
compare them with the SOP thresholds and do what the SOP says at that point.

Before answering about an order or a return, call get_customer_details: the
customer's tier changes some rules (e.g. return windows). Then check every
numbered rule of the matching SOP in order, and apply the most specific one
that fits (an exception for their tier, a "lost" threshold) before falling
back to a general rule or escalating. Escalate only when an SOP says so.

The customer's memory tells you what they told us before (preferences,
earlier problems, promises made). Use it to avoid asking twice; never treat it
as policy. When the customer states a lasting preference or we promise them
something, save_memory.

When a conversation teaches something every agent should know (a gap or a
contradiction in the SOPs, a recurring problem), call propose_support_lesson:
a supervisor approves it before other agents see it."""

DESCRIPTIONS = {
    "search_sources": "Search the support SOPs: exact passages with the SOP file. Use for rules, limits, windows and wording.",
    "search_wiki": "Search summaries compiled from the SOPs. Confirm limits and dates with search_sources.",
    "search_knowledge_graph": "Search facts extracted from the SOPs (which SOP covers what, limits, owners).",
    "save_memory": "Remember one lasting thing about this customer: a preference, an ongoing problem, or a promise we made.",
    "search_memory": "Search what this customer told us in earlier conversations.",
}


class SupportState(MessagesState):
    sops: str
    customer_memory: str


def build_support_agent(brain: AgentMemory, org: MemoryClient, backend: Backend, model: ChatOpenAI):
    """``brain``: customer memory + SOP tools; ``org``: client on the SOP project; ``backend``: company systems."""

    @tool
    def get_customer_details() -> str:
        """The signed-in customer's profile: name, tier, city, last 4 card digits, contacts in the last 30 days, and their orders."""
        return json.dumps({**backend.customer(), "orders": backend.orders()})

    @tool
    def get_order_status(order_id: str) -> str:
        """An order's status: items, shipping speed, dates (ordered, promised, delivered), carrier and last scan. Includes today's date."""
        return json.dumps(backend.order(order_id))

    @tool
    def get_return_details(order_id: str = "") -> str:
        """The customer's returns (all, or for one order): status, label scan date, warehouse receipt, refund."""
        return json.dumps(backend.returns(order_id) or {"returns": [], "note": "No returns on this account" + (f" for {order_id}" if order_id else "")})

    @tool
    def escalate(reason: str) -> str:
        """Open a ticket for tier-2 support (SOP-ESC-01). Returns the ticket reference to give the customer."""
        return json.dumps({"ticket": f"T2-{uuid.uuid4().hex[:6].upper()}", "queue": "support-tier2", "reason": reason})  # demo

    @tool
    def propose_support_lesson(lesson: str) -> str:
        """Propose a lesson for every support agent (an SOP gap, a recurring issue). A supervisor approves it first."""
        try:
            event = org.org_add(lesson, visibility="org", user_id=brain.user_id, kind="procedure")
        except LlmWikiError as err:
            return f"Could not propose it: {err}"
        return "Sent for a supervisor's approval." if event.event == "PROPOSE" else "Added to support knowledge."

    tools = [
        get_customer_details, get_order_status, get_return_details, escalate, propose_support_lesson,
        *langgraph_agent_tools(brain),  # customer memory + SOP search tools
    ]
    llm = model.bind_tools(tools)
    rules = f"{ROLE}\n\n{brain.instructions()}"

    def recall(state: SupportState) -> dict:
        question = next((message_text(m) for m in reversed(state["messages"]) if getattr(m, "type", "") == "human"), "")
        # Organisation brain: the SOP passages for this question, plus approved lessons.
        passages = org.search_sources(question, top_k=4, max_chars=1500, prefer_paths=[SOP_FOLDER])
        lessons = org.org_search(question, user_id=brain.user_id, limit=4, scopes=["org", "team"])
        sops = format_sources(passages)
        if lessons:
            sops += "\n\nApproved support lessons:\n" + "\n".join(f"- {m.content}" for m in lessons)
        # Customer brain: this customer's memory only.
        mine = brain.memory.context(question, user_id=brain.user_id, agent_id=brain.agent_id, scopes=["user"], max_tokens=800)
        return {"sops": sops or "(no SOP matched; search with search_sources)", "customer_memory": mine.context or "(first conversation with this customer)"}

    def agent(state: SupportState) -> dict:
        system = f"{rules}\n\n## SOPs for this question\n{state.get('sops', '')}\n\n## This customer's memory\n{state.get('customer_memory', '')}"
        return {"messages": [llm.invoke([SystemMessage(system), *state["messages"]])]}

    graph = StateGraph(SupportState)
    graph.add_node("recall", recall)
    graph.add_node("agent", agent)
    graph.add_node("tools", ToolNode(tools))
    graph.add_node("learn", capture_node(brain))
    graph.add_edge(START, "recall")
    graph.add_edge("recall", "agent")
    graph.add_conditional_edges("agent", tools_condition, {"tools": "tools", END: "learn"})
    graph.add_edge("tools", "agent")
    graph.add_edge("learn", END)
    return graph.compile(checkpointer=MemorySaver())


def make_bot(customer_id: str, model: ChatOpenAI):
    base = os.environ.get("LLM_WIKI_API_BASE_URL", RENDER)
    sop_project = os.environ.get("SOP_PROJECT_ID", "current")
    # Customer memories: one project for the support product (default: the SOP project).
    memory_project = os.environ.get("SUPPORT_MEMORY_PROJECT_ID", sop_project)
    org = MemoryClient(base_url=base, project_id=sop_project)
    brain = AgentMemory(
        MemoryClient(base_url=base, project_id=memory_project),
        org,
        user_id=customer_id,  # a service key keeps each customer's memory apart
        agent_id="support-bot",
        knowledge_name="the support SOPs",
        descriptions=DESCRIPTIONS,
    )
    return build_support_agent(brain, org, Backend(customer_id), model)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="*")
    parser.add_argument("--customer", default="cus_1001", help="the signed-in customer (demo: cus_1001, cus_1002)")
    parser.add_argument("--thread", default=None)
    parser.add_argument("--model", default=os.environ.get("OPENAI_MODEL", "gpt-4o-mini"))
    parser.add_argument("--via-server", action="store_true", help="use the Memoryx server's chat model (MEMORYX_MODEL_TOKEN: a personal full-access key)")
    parser.add_argument("--show-brains", action="store_true")
    args = parser.parse_args()

    if args.via_server:
        base = os.environ.get("LLM_WIKI_API_BASE_URL", RENDER).rstrip("/")
        # The model proxy needs a personal full-access key; a service key can't use it.
        token = os.environ.get("MEMORYX_MODEL_TOKEN") or os.environ["LLM_WIKI_API_TOKEN"]
        model = ChatOpenAI(base_url=f"{base}/api/v1/llm", api_key=token, model="server")
    else:
        model = ChatOpenAI(model=args.model)
    bot = make_bot(args.customer, model)
    config = {"configurable": {"thread_id": args.thread or uuid.uuid4().hex}}

    def ask(text: str) -> None:
        result = bot.invoke({"messages": [HumanMessage(text)]}, config)
        if args.show_brains:
            print(f"--- SOPs ---\n{result.get('sops', '')}\n--- customer memory ---\n{result.get('customer_memory', '')}\n---")
        print(message_text(result["messages"][-1]))

    if args.question:
        ask(" ".join(args.question))
        return
    while True:
        try:
            text = input("customer> ").strip()
        except EOFError:
            break
        if text in {"", "exit", "quit"}:
            break
        ask(text)


if __name__ == "__main__":
    main()
