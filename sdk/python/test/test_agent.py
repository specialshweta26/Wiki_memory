import asyncio
import json
import sys
import unittest
import urllib.parse
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from llmwiki import AgentMemory, MemoryClient  # noqa: E402
from llmwiki.client import HttpRequest, HttpResponse  # noqa: E402
from llmwiki.integrations.langgraph import capture_node, recall_node  # noqa: E402


def stored(id, content, kind="fact", user="asha", agent="tutor"):
    return {"id": id, "content": content, "kind": kind, "userId": user, "agentId": agent, "createdAt": "2026-11-30T09:00:00Z"}


class FakeServer:
    """Routes by method and path, so tests do not depend on call order."""

    def __init__(self):
        self.memories = {
            1: stored(1, "Answer in three bullet points with page numbers", "preference"),
            2: stored(2, "Exam is on 12 December", "event"),
            3: stored(3, "Ravi likes tea", "fact", user="ravi"),
        }
        self.calls: list[HttpRequest] = []

    def __call__(self, request: HttpRequest) -> HttpResponse:
        self.calls.append(request)
        url = urllib.parse.urlparse(request.url)
        project = url.path.split("/projects/")[1].split("/")[0]
        path = url.path.split(f"/projects/{project}")[1]
        body = json.loads(request.body) if request.body else {}
        key = (request.method, path)
        if key == ("GET", "/memories"):
            return self._ok(memories=[m for m in self.memories.values() if m["userId"] == "asha"])
        if key == ("POST", "/memories/search"):
            hits = [m for m in self.memories.values() if m["userId"] == body.get("userId") and any(w in m["content"].lower() for w in body["query"].lower().split())]
            return self._ok(projectId=project, memories=hits, messages=[])
        if key == ("POST", "/memories/answer"):
            return self._ok(projectId=project, result={"answer": "On 12 December.", "queries": [body["question"]], "memories": [], "messages": []})
        if key == ("POST", "/memories"):
            new_id = max(self.memories) + 1
            text = body.get("content") or body["messages"][0]["content"]
            self.memories[new_id] = stored(new_id, text, body.get("kind", "fact"), body.get("userId", ""), body.get("agentId", ""))
            return self._ok(projectId=project, results=[{"id": new_id, "memory": text, "event": "ADD"}])
        if request.method in {"GET", "PATCH", "DELETE"} and path.startswith("/memories/"):
            memory_id = int(path.rsplit("/", 1)[1])
            if memory_id not in self.memories:
                return HttpResponse(404, json.dumps({"ok": False, "error": f"Unknown memory: {memory_id}"}))
            if request.method == "GET":
                return self._ok(memory=self.memories[memory_id])
            if request.method == "PATCH":
                self.memories[memory_id]["content"] = body["content"]
                return self._ok(memory=self.memories[memory_id])
            del self.memories[memory_id]
            return self._ok(deleted=1)
        if key == ("POST", "/sources/search"):
            return self._ok(results=[{"title": "History of India", "path": f"raw/sources/{project}.pdf", "snippet": "Pulakeshin II defeated Harsha", "score": 0.9}])
        if key == ("POST", "/kg/search"):
            fact = {"subject": "Pulakeshin II", "predicate": "defeated", "object": "Harsha", "statement": "Pulakeshin II defeated Harsha",
                    "evidence": [{"sourcePath": "raw/sources/history.pdf", "page": 141}]}
            return self._ok(entities=["Harsha"], facts=[fact])
        if key == ("POST", "/search"):
            return self._ok(results=[])
        return HttpResponse(404, json.dumps({"ok": False, "error": f"no route {key}"}))

    @staticmethod
    def _ok(**payload):
        return HttpResponse(200, json.dumps({"ok": True, **payload}))


def agent_memory(server, *, knowledge=True, **extra):
    personal = MemoryClient(project_id="personal", transport=server)
    org = MemoryClient(project_id="tutor-eval", transport=server) if knowledge else None
    return AgentMemory(personal, org, user_id="asha", agent_id="tutor", **extra)


class AgentMemoryTests(unittest.TestCase):
    def test_recall_keeps_standing_preferences_for_unrelated_questions(self):
        server = FakeServer()
        block = agent_memory(server).recall_prompt("Who defeated Harsha?")
        self.assertIn("three bullet points", block)
        self.assertNotIn("Exam is on", block, "an event is recalled only when it matches")

    def test_tools_split_personal_memory_from_organization_knowledge(self):
        server = FakeServer()
        agent = agent_memory(server)
        names = [spec.name for spec in agent.tools()]
        self.assertEqual(names, ["search_memory", "ask_memory", "save_memory", "correct_memory", "forget_memory", "search_sources", "search_knowledge_graph", "search_wiki"])
        self.assertIn("raw/sources/tutor-eval.pdf", agent.call_tool("search_sources", {"query": "Harsha"}))
        self.assertIn("raw/sources/history.pdf p. 141", agent.call_tool("search_knowledge_graph", '{"query": "Harsha"}'))
        evidence_projects = {urllib.parse.urlparse(c.url).path.split("/projects/")[1].split("/")[0] for c in server.calls}
        self.assertEqual(evidence_projects, {"tutor-eval"})
        self.assertIn("#2 [event] Exam is on 12 December (saved 2026-11-30)", agent.call_tool("search_memory", {"query": "exam"}))
        self.assertEqual(agent.call_tool("ask_memory", {"question": "When is my exam?"}), "On 12 December.")

        memory_only = [spec.name for spec in agent_memory(server, knowledge=False).tools()]
        self.assertNotIn("search_sources", memory_only)
        self.assertNotIn("search_sources", agent_memory(server, knowledge=False).instructions())

    def test_save_correct_forget_and_ownership(self):
        server = FakeServer()
        agent = agent_memory(server)
        saved = agent.call_tool("save_memory", {"content": "Prefers Hindi terms", "kind": "nonsense"})
        self.assertTrue(saved.startswith("ADD #4"))
        self.assertEqual(server.memories[4]["kind"], "fact", "unknown kinds fall back to fact")
        self.assertEqual(server.memories[4]["agentId"], "tutor")
        self.assertEqual(agent.call_tool("correct_memory", {"memory_id": 2, "content": "Exam is on 14 December"}), "Corrected #2: Exam is on 14 December")
        self.assertEqual(agent.call_tool("correct_memory", {"memory_id": 3, "content": "hijack"}), "No memory #3 for this user.")
        self.assertEqual(server.memories[3]["content"], "Ravi likes tea")
        self.assertEqual(agent.call_tool("forget_memory", {"memory_id": 99}), "No memory #99 for this user.")
        self.assertEqual(agent.call_tool("forget_memory", {"memory_id": 4}), "Forgot #4.")
        self.assertNotIn(4, server.memories)

    def test_errors_and_bad_calls_come_back_as_text(self):
        def down(_request):
            return HttpResponse(500, json.dumps({"ok": False, "error": "database offline"}))

        agent = AgentMemory(MemoryClient(transport=down), MemoryClient(transport=down), user_id="asha")
        self.assertIn("database offline", agent.call_tool("search_sources", {"query": "x"}))
        self.assertIn("database offline", agent.call_tool("search_memory", {"query": "x"}))
        self.assertEqual(agent.recall_prompt("x"), "")
        self.assertEqual(agent.call_tool("nope", {}), "Unknown tool: nope")
        self.assertIn("not valid JSON", agent.call_tool("search_wiki", "{oops"))
        self.assertIn("search_wiki", agent.call_tool("search_wiki", {}))

    def test_descriptions_and_raw_client_formats(self):
        server = FakeServer()
        agent = agent_memory(server, descriptions={"search_sources": "Search the policy manuals."}, knowledge_name="the policy manuals")
        functions = {f["function"]["name"]: f["function"] for f in agent.openai_functions()}
        self.assertEqual(functions["search_sources"]["description"], "Search the policy manuals.")
        self.assertIn("the policy manuals", functions["search_wiki"]["description"])
        self.assertEqual(functions["correct_memory"]["parameters"]["required"], ["memory_id", "content"])
        anthropic = {t["name"]: t for t in agent.anthropic_tools()}
        self.assertEqual(anthropic["save_memory"]["input_schema"]["properties"]["kind"]["enum"][1], "preference")

    def test_turn_and_langgraph_nodes(self):
        server = FakeServer()
        agent = agent_memory(server)
        turn = agent.turn("Who defeated Harsha?", lambda text, system: "Pulakeshin II", instructions="You are a tutor.")
        self.assertIn("You are a tutor.", turn.system)
        self.assertIn("three bullet points", turn.system)
        self.assertEqual(turn.events[0].event, "ADD")

        state = {"messages": [{"role": "user", "content": "Who defeated Harsha?"}]}
        self.assertIn("three bullet points", recall_node(agent)(state)["memory"])
        before = len(server.memories)
        pending = {"messages": [*state["messages"], {"role": "assistant", "content": "", "tool_calls": [{"name": "search_sources"}]}]}
        capture_node(agent)(pending)
        self.assertEqual(len(server.memories), before, "no capture while the model is still calling tools")
        capture_node(agent)({"messages": [*state["messages"], {"role": "assistant", "content": "Pulakeshin II"}]})
        self.assertEqual(len(server.memories), before + 1)


class AdapterTests(unittest.TestCase):
    def test_langchain_tools(self):
        try:
            from llmwiki.integrations.langchain import langchain_agent_tools
            tools = {tool.name: tool for tool in langchain_agent_tools(agent_memory(FakeServer()))}
        except ImportError:
            self.skipTest("langchain-core not installed")
        self.assertIn("p. 141", tools["search_knowledge_graph"].invoke({"query": "Harsha"}))
        self.assertTrue(tools["save_memory"].invoke({"content": "Likes maps"}).startswith("ADD"))
        self.assertIn("memory_id", tools["correct_memory"].args)

    def test_openai_agents_tools(self):
        try:
            from agents.tool_context import ToolContext
            from llmwiki.integrations.openai_agents import openai_agent_tools
            tools = {tool.name: tool for tool in openai_agent_tools(agent_memory(FakeServer()))}
        except ImportError:
            self.skipTest("openai-agents not installed")
        raw = json.dumps({"question": "When is my exam?"})
        ctx = ToolContext(None, tool_name="ask_memory", tool_call_id="call_1", tool_arguments=raw)
        self.assertEqual(asyncio.run(tools["ask_memory"].on_invoke_tool(ctx, raw)), "On 12 December.")


if __name__ == "__main__":
    unittest.main()
