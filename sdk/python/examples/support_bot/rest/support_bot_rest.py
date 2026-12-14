"""The customer support agent on LangGraph, calling the Memoryx REST API directly (no SDK).

    Organisation brain   SOP passages + approved support lessons   (sources/search, org/memories/search)
    Customer brain       this customer's memory                    (context, memories, memories/search)
    Company systems      customer, orders, returns                 (../backend.py: replace with your APIs)

    START → recall ─▶ agent ⇄ tools ─▶ learn → END

    pip install langgraph langchain-openai        # httpx comes with them
    export MEMORYX_URL=https://memoryx.onrender.com SOP_PROJECT_ID=ws_...
    export MEMORYX_SERVICE_KEY=lwk_...             # service key: memory:read, memory:write, knowledge:read
    export OPENAI_API_KEY=sk-...
    python support_bot_rest.py --customer cus_1002 "My boots still haven't arrived. Where are they?"
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))  # backend.py

from langchain_core.messages import HumanMessage, SystemMessage
from langchain_core.tools import tool
from langchain_openai import ChatOpenAI
from langgraph.checkpoint.memory import MemorySaver
from langgraph.graph import END, START, MessagesState, StateGraph
from langgraph.prebuilt import ToolNode, tools_condition

from backend import Backend
from memoryx_rest import Memoryx, MemoryxError

AGENT_ID = "support-bot"

ROLE = """You are a customer support agent for Acme Outdoor.

Follow the company's SOPs exactly. The relevant SOP passages are below; call
search_sops when a case needs a rule you don't have. Quote the SOP id (e.g.
SOP-RET-01) when you apply a rule with a limit or a date. Never make up a
policy, limit or date: if the SOPs don't cover it, say you will check and escalate.

Before answering about an order or a return, call get_customer_details (the
customer's tier changes some rules), then get_order_status or
get_return_details. They give day counts (days_since_last_scan, ...): compare
them with the SOP thresholds. Check every numbered rule of the matching SOP
and apply the most specific one that fits before a general rule. Escalate only
when an SOP says so.

The customer's memory is what they told us before. Use it so they never repeat
themselves; it is not policy. When they state a lasting preference or we
promise something, call remember_about_customer.

When a conversation shows a gap or a contradiction in the SOPs, call
propose_support_lesson; a supervisor approves it before other agents see it."""


class SupportState(MessagesState):
    sops: str
    customer_memory: str


def text_of(message) -> str:
    content = message.content
    if isinstance(content, list):
        return "".join(part.get("text", "") for part in content if isinstance(part, dict))
    return str(content or "")


def build(api: Memoryx, customer_id: str, backend: Backend, model: ChatOpenAI):
    # ── Company systems ─────────────────────────────────────────────────
    @tool
    def get_customer_details() -> str:
        """The signed-in customer's profile (name, tier, city, last 4 card digits, recent contacts) and their orders."""
        return json.dumps({**backend.customer(), "orders": backend.orders()})

    @tool
    def get_order_status(order_id: str) -> str:
        """An order: items, shipping, dates, carrier, last scan, and day counts (days_since_last_scan, days_past_promised_date)."""
        return json.dumps(backend.order(order_id))

    @tool
    def get_return_details(order_id: str = "") -> str:
        """The customer's returns (all, or for one order): status, label scan, warehouse receipt, refund, days_since_label_scan."""
        return json.dumps(backend.returns(order_id) or {"returns": []})

    @tool
    def escalate(reason: str) -> str:
        """Open a tier-2 ticket (SOP-ESC-01); returns the reference to give the customer."""
        return json.dumps({"ticket": f"T2-{uuid.uuid4().hex[:6].upper()}", "queue": "support-tier2", "reason": reason})  # demo

    # ── Organisation brain ──────────────────────────────────────────────
    @tool
    def search_sops(query: str) -> str:
        """Search the support SOPs: exact passages with the SOP file."""
        hits = api.search_sops(query, top_k=5)
        return "\n\n".join(f"[{h.get('path')}]\n{h.get('snippet', '')}" for h in hits) or "No SOP passage found."

    @tool
    def propose_support_lesson(lesson: str) -> str:
        """Propose a lesson for every support agent (an SOP gap, a recurring issue). A supervisor approves it first."""
        try:
            results = api.propose_lesson(lesson, customer_id).get("results", [])
        except MemoryxError as err:
            return f"Could not propose it: {err}"
        return "Sent for a supervisor's approval." if any(r.get("event") == "PROPOSE" for r in results) else "Added to support knowledge."

    # ── Customer brain ──────────────────────────────────────────────────
    @tool
    def search_customer_memory(query: str) -> str:
        """Search what this customer told us in earlier conversations."""
        found = api.search_memory(query, customer_id, AGENT_ID)
        return "\n".join(f"- {m['content']}" for m in found) or "Nothing remembered about that."

    @tool
    def remember_about_customer(fact: str) -> str:
        """Remember one lasting thing about this customer: a preference, an open problem, or a promise we made."""
        api.remember(fact, customer_id, AGENT_ID)
        return "Remembered."

    tools = [get_customer_details, get_order_status, get_return_details, escalate,
             search_sops, propose_support_lesson, search_customer_memory, remember_about_customer]
    llm = model.bind_tools(tools)

    def recall(state: SupportState) -> dict:
        question = next((text_of(m) for m in reversed(state["messages"]) if m.type == "human"), "")
        hits = api.search_sops(question)
        lessons = api.search_lessons(question, customer_id)
        sops = "\n\n".join(f"[{h.get('path')}]\n{h.get('snippet', '')}" for h in hits)
        if lessons:
            sops += "\n\nApproved support lessons:\n" + "\n".join(f"- {m['content']}" for m in lessons)
        memory = api.customer_context(question, customer_id, AGENT_ID)
        return {"sops": sops or "(no SOP matched; use search_sops)", "customer_memory": memory or "(first conversation with this customer)"}

    def agent(state: SupportState) -> dict:
        system = f"{ROLE}\n\n## SOPs for this question\n{state['sops']}\n\n## This customer's memory\n{state['customer_memory']}"
        return {"messages": [llm.invoke([SystemMessage(system), *state["messages"]])]}

    def learn(state: SupportState) -> dict:
        """Store the finished turn; the server extracts lasting facts about the customer."""
        reply = state["messages"][-1]
        question = next((text_of(m) for m in reversed(state["messages"]) if m.type == "human"), "")
        if reply.type == "ai" and not reply.tool_calls and question:
            try:
                api.capture_turn(question, text_of(reply), customer_id, AGENT_ID)
            except MemoryxError as err:
                print(f"(memory not saved: {err})", file=sys.stderr)
        return {}

    graph = StateGraph(SupportState)
    graph.add_node("recall", recall)
    graph.add_node("agent", agent)
    graph.add_node("tools", ToolNode(tools))
    graph.add_node("learn", learn)
    graph.add_edge(START, "recall")
    graph.add_edge("recall", "agent")
    graph.add_conditional_edges("agent", tools_condition, {"tools": "tools", END: "learn"})
    graph.add_edge("tools", "agent")
    graph.add_edge("learn", END)
    return graph.compile(checkpointer=MemorySaver())


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="*")
    parser.add_argument("--customer", default="cus_1001", help="the signed-in customer (demo: cus_1001, cus_1002)")
    parser.add_argument("--model", default=os.environ.get("OPENAI_MODEL", "gpt-4o-mini"))
    parser.add_argument("--via-server", action="store_true", help="use the Memoryx server's chat model (MEMORYX_MODEL_TOKEN: a personal full-access key)")
    parser.add_argument("--show-brains", action="store_true")
    args = parser.parse_args()

    if args.via_server:
        base = os.environ.get("MEMORYX_URL", "https://memoryx.onrender.com").rstrip("/")
        model = ChatOpenAI(base_url=f"{base}/api/v1/llm", api_key=os.environ["MEMORYX_MODEL_TOKEN"], model="server")
    else:
        model = ChatOpenAI(model=args.model)
    bot = build(Memoryx(), args.customer, Backend(args.customer), model)
    config = {"configurable": {"thread_id": uuid.uuid4().hex}}

    def ask(text: str) -> None:
        result = bot.invoke({"messages": [HumanMessage(text)]}, config)
        if args.show_brains:
            print(f"--- SOPs ---\n{result['sops']}\n--- customer memory ---\n{result['customer_memory']}\n---")
        print(text_of(result["messages"][-1]))

    if args.question:
        ask(" ".join(args.question))
        return
    while (text := input("customer> ").strip()) not in {"", "exit", "quit"}:
        ask(text)


if __name__ == "__main__":
    main()
