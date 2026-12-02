"""A LangGraph tutor built on ``AgentMemory``: the learner's memory plus Tutor eval's documents.

Personal memory is what one learner told the agent. Organizational memory is
the Tutor eval project: source documents, the wiki compiled from them, and the
evidence-backed knowledge graph. Only the descriptions below are tutor-specific;
swap them (or drop them) for any other kind of agent.

    OPENAI_API_KEY=... LLM_WIKI_API_TOKEN=lwk_... \\
      python examples/tutor_agent_langgraph.py --user shweta "Who defeated Harsha?"

``LLM_WIKI_ORG_PROJECT_ID`` is the organization project (Tutor eval by default).
Personal memories go to ``LLM_WIKI_MEMORY_PROJECT_ID``, which defaults to the
same project; they stay private to the key owner and this agent id.
"""

from __future__ import annotations

import argparse
import os
import sys
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from langchain_core.messages import HumanMessage, SystemMessage
from langchain_openai import ChatOpenAI
from langgraph.checkpoint.memory import MemorySaver
from langgraph.graph import END, START, MessagesState, StateGraph
from langgraph.prebuilt import ToolNode, tools_condition

from llmwiki import AgentMemory, MemoryClient
from llmwiki.integrations.langgraph import capture_node, langgraph_agent_tools, recall_node
from llmwiki.loop import message_text

TUTOR_EVAL = "prj_f0c538a699e14d94988e3287f504a7aa"

ROLE = "You are a tutor for one learner. Search the course material before answering a question about it."

DESCRIPTIONS = {
    "search_sources": "Search the course books and documents: original passages with file paths. Use for exact wording.",
    "search_knowledge_graph": "Search facts from the course material about people, places, events, and terms, cited to file and page.",
    "search_wiki": "Search the course wiki: summaries compiled from the books. Confirm details with search_sources.",
    "save_memory": "Remember one lasting thing about this learner: a study goal, exam, or how they want answers.",
}


class TutorState(MessagesState):
    memory: str


def build_tutor(agent: AgentMemory, model: ChatOpenAI):
    tools = langgraph_agent_tools(agent)
    llm = model.bind_tools(tools)
    rules = f"{ROLE}\n\n{agent.instructions()}"

    def tutor(state: TutorState) -> dict:
        system = "\n\n".join(part for part in (rules, state.get("memory", "")) if part)
        return {"messages": [llm.invoke([SystemMessage(system), *state["messages"]])]}

    graph = StateGraph(TutorState)
    graph.add_node("recall", recall_node(agent))
    graph.add_node("tutor", tutor)
    graph.add_node("tools", ToolNode(tools))
    graph.add_node("capture", capture_node(agent))
    graph.add_edge(START, "recall")
    graph.add_edge("recall", "tutor")
    graph.add_conditional_edges("tutor", tools_condition, {"tools": "tools", END: "capture"})
    graph.add_edge("tools", "tutor")
    graph.add_edge("capture", END)
    return graph.compile(checkpointer=MemorySaver())


def tutor_memory(user_id: str, agent_id: str = "tutor-agent") -> AgentMemory:
    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080")
    org_project = os.environ.get("LLM_WIKI_ORG_PROJECT_ID", TUTOR_EVAL)
    memory_project = os.environ.get("LLM_WIKI_MEMORY_PROJECT_ID", org_project)
    return AgentMemory(
        MemoryClient(base_url=base, project_id=memory_project),
        MemoryClient(base_url=base, project_id=org_project),
        user_id=user_id,
        agent_id=agent_id,
        knowledge_name="the course material",
        descriptions=DESCRIPTIONS,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("question", nargs="*", help="ask once; omit for a chat prompt")
    parser.add_argument("--user", default=os.environ.get("USER", "learner"))
    parser.add_argument("--thread", default=None, help="reuse a thread to keep this session's messages")
    parser.add_argument("--model", default=os.environ.get("OPENAI_MODEL", "gpt-6-luna"))
    args = parser.parse_args()

    tutor = build_tutor(tutor_memory(args.user), ChatOpenAI(model=args.model))
    config = {"configurable": {"thread_id": args.thread or uuid.uuid4().hex}}

    def ask(text: str) -> None:
        result = tutor.invoke({"messages": [HumanMessage(text)]}, config)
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
