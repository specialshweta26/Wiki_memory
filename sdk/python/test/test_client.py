import json
import unittest
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from llmwiki import (  # noqa: E402
    AgentMemory,
    LlmWikiError,
    MemoryClient,
    chat_turn,
    format_memory_prompt,
    save_memory_text,
    search_memory_text,
)
from llmwiki.client import HttpRequest, HttpResponse  # noqa: E402
from llmwiki.loop import gather_evidence, langgraph_turn, message_text  # noqa: E402
from llmwiki.integrations.crewai import crewai_memory_tools, remember_result, user_context  # noqa: E402
from llmwiki.integrations.langchain import langchain_memory_tools, retrieve_context, save_interaction  # noqa: E402
from llmwiki.integrations.openai_agents import openai_memory_tools  # noqa: E402
from llmwiki.integrations.claude_agent import memory_mcp_server, memory_system_prompt  # noqa: E402


class Script:
    def __init__(self, responses):
        self.responses = list(responses)
        self.calls: list[HttpRequest] = []

    def __call__(self, request: HttpRequest) -> HttpResponse:
        self.calls.append(request)
        status, body = self.responses.pop(0)
        if not isinstance(body, str):
            body = json.dumps(body)
        return HttpResponse(status=status, body=body)


def memory(content="User likes page citations", **extra):
    payload = {
        "id": 7,
        "content": content,
        "kind": "preference",
        "origin": "user_stated",
        "userId": "asha",
        "agentId": "planner",
        "runId": "run-1",
        "quote": "",
        "sessionId": "",
        "confidence": 0.9,
        "metadata": {},
        "createdAt": "2026-12-02T00:00:00Z",
        "updatedAt": "2026-12-02T00:00:00Z",
    }
    payload.update(extra)
    return payload


class ClientTests(unittest.TestCase):
    def test_hosted_key_uses_agent_prefix_and_bearer(self):
        script = Script([(200, {"ok": True, "memories": []})])
        client = MemoryClient(api_key="lwk_secret", project_id="desk", transport=script)
        client.list(user_id="ignored-by-server")
        call = script.calls[0]
        self.assertEqual(call.method, "GET")
        self.assertEqual(call.url, "http://127.0.0.1:19828/api/v1/agent/projects/desk/memories?userId=ignored-by-server")
        self.assertEqual(call.headers["Authorization"], "Bearer lwk_secret")

    def test_desktop_prefix_and_explicit_override(self):
        script = Script([(200, {"ok": True, "results": []})])
        client = MemoryClient(api_key="local-token", prefix="/api/v1/custom/", base_url="http://wiki.test/api/v1/", transport=script)
        client.search_wiki("rivers")
        self.assertTrue(script.calls[0].url.startswith("http://wiki.test/api/v1/custom/projects/current/search"))
        self.assertNotIn("/api/v1/api/v1", script.calls[0].url)

    def test_add_messages_and_search_round_trip(self):
        script = Script(
            [
                (200, {"ok": True, "projectId": "p1", "results": [{"id": 3, "memory": "Asha prefers citations", "event": "ADD"}]}),
                (
                    200,
                    {
                        "ok": True,
                        "projectId": "p1",
                        "memories": [memory(score=0.8)],
                        "messages": [{"id": 1, "sessionId": "s", "speaker": "user", "content": "cite pages", "context": "", "score": 0.4}],
                    },
                ),
            ]
        )
        client = MemoryClient(project_id="p1", transport=script)
        added = client.add(
            [{"role": "user", "content": "cite pages"}, {"role": "assistant", "content": "I will"}],
            user_id="asha",
            agent_id="planner",
            filters={"run_id": "run-1"},
        )
        self.assertEqual(added.results[0].event, "ADD")
        body = json.loads(script.calls[0].body)
        self.assertEqual(body["userId"], "asha")
        self.assertEqual(body["agentId"], "planner")
        self.assertEqual(body["runId"], "run-1")
        self.assertTrue(body["infer"])
        self.assertNotIn("kind", body)

        found = client.search("citations", filters={"user_id": "asha"}, top_k=4)
        self.assertEqual(found.memories[0].content, "User likes page citations")
        self.assertEqual(found.memories[0].score, 0.8)
        self.assertEqual(found.messages[0].speaker, "user")
        search_body = json.loads(script.calls[1].body)
        self.assertEqual(search_body, {"query": "citations", "userId": "asha", "limit": 4})

    def test_timestamp_replaced_and_event_time(self):
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "results": []}),
                (
                    200,
                    {
                        "ok": True,
                        "projectId": "p",
                        "memories": [
                            memory(
                                "Asha works at Acme",
                                observedAt="2023-05-08T13:56:00Z",
                                validFrom="2021-09-01T00:00:00Z",
                                validTo="2024-03-01T00:00:00Z",
                                replacedBy=9,
                                lastAccessedAt="2026-12-03T00:00:00Z",
                                accessCount=2,
                            ),
                            memory("Asha works at Globex", id=9),
                        ],
                        "messages": [],
                    },
                ),
            ]
        )
        client = MemoryClient(project_id="p", transport=script)
        client.add([{"role": "user", "content": "I work at Acme"}], user_id="asha", timestamp=1683554160)
        self.assertEqual(json.loads(script.calls[0].body)["timestamp"], 1683554160)
        found = client.search("Where did Asha work before?", user_id="asha", include_replaced=True)
        self.assertTrue(json.loads(script.calls[1].body)["includeReplaced"])
        old, new = found.memories
        self.assertTrue(old.replaced)
        self.assertFalse(new.replaced)
        self.assertEqual((old.observed_at, old.valid_from, old.valid_to), ("2023-05-08T13:56:00Z", "2021-09-01T00:00:00Z", "2024-03-01T00:00:00Z"))
        self.assertEqual((old.last_accessed_at, old.access_count), ("2026-12-03T00:00:00Z", 2))
        self.assertEqual(new.access_count, 0)

    def test_async_add_event_profile_budget_and_entities(self):
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "eventId": "evt_1", "status": "PENDING", "results": []}),
                (
                    200,
                    {
                        "ok": True,
                        "event": {
                            "id": "evt_1",
                            "status": "SUCCEEDED",
                            "results": [{"id": 4, "memory": "Asha moved to Pune", "event": "ADD"}],
                            "createdAt": "2026-12-03T00:00:00Z",
                            "finishedAt": "2026-12-03T00:00:02Z",
                        },
                    },
                ),
                (200, {"ok": True, "profile": {"content": "**Who**\nAsha, analyst in Pune.", "memoryCount": 3, "builtAt": "2026-12-03T00:00:03Z", "cached": False}}),
                (200, {"ok": True, "projectId": "p", "memories": [memory(entities=["asha", "pune"])], "messages": []}),
            ]
        )
        client = MemoryClient(project_id="p", transport=script)
        added = client.add([{"role": "user", "content": "I moved to Pune"}], user_id="asha", async_=True)
        self.assertEqual((added.event_id, added.status), ("evt_1", "PENDING"))
        self.assertTrue(json.loads(script.calls[0].body)["async"])
        done = client.event("evt_1")
        self.assertTrue(script.calls[1].url.endswith("/projects/p/memories/events/evt_1"), script.calls[1].url)
        self.assertEqual((done.status, done.results[0].memory), ("SUCCEEDED", "Asha moved to Pune"))
        profile = client.profile(user_id="asha", refresh=True)
        self.assertIn("/memories/profile?", script.calls[2].url)
        self.assertIn("userId=asha", script.calls[2].url)
        self.assertIn("refresh=true", script.calls[2].url)
        self.assertEqual((profile.memory_count, profile.cached), (3, False))
        found = client.search("Where does Asha live?", user_id="asha", max_tokens=200, rerank=True)
        body = json.loads(script.calls[3].body)
        self.assertEqual((body["maxTokens"], body["rerank"]), (200, True))
        self.assertEqual(found.memories[0].entities, ["asha", "pune"])

    def test_literal_add_omits_empty_scope(self):
        script = Script([(200, {"ok": True, "projectId": "p", "results": []})])
        client = MemoryClient(transport=script)
        client.add("Remember the gate code", kind="fact")
        body = json.loads(script.calls[0].body)
        self.assertEqual(body, {"content": "Remember the gate code", "kind": "fact"})

    def test_answer_update_delete_history(self):
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "result": {"answer": "Page citations", "queries": ["citations"], "memories": [memory()], "messages": []}}),
                (200, {"ok": True, "memory": memory(content="Updated")}),
                (200, {"ok": True, "deleted": 7}),
                (200, {"ok": True, "deleted": 2}),
                (200, {"ok": True, "memoryId": 7, "history": [{"event": "REPLACE", "oldContent": "a", "newContent": "b", "actor": "user", "at": "t"}]}),
            ]
        )
        client = MemoryClient(transport=script)
        answer = client.answer("what style?", user_id="asha", plan=False)
        self.assertEqual(answer.answer, "Page citations")
        self.assertEqual(answer.queries, ["citations"])
        updated = client.update(7, "Updated")
        self.assertEqual(updated.content, "Updated")
        self.assertEqual(script.calls[1].method, "PATCH")
        self.assertEqual(client.delete(7), 7)
        self.assertEqual(client.delete_all(user_id="asha", all=True), 2)
        self.assertIn("userId=asha", script.calls[3].url)
        self.assertIn("all=true", script.calls[3].url)
        history = client.history(7)
        self.assertEqual(history[0].event, "REPLACE")
        self.assertEqual(history[0].old_content, "a")

    def test_calls_on_one_memory_send_the_user_they_are_for(self):
        one = (200, {"ok": True, "memory": {"id": 7, "content": "x"}, "deleted": 7, "history": []})
        script = Script([one] * 5)
        client = MemoryClient(transport=script, project_id="p")
        client.get(7, user_id="a b")
        client.update(7, "Updated", user_id="asha")
        client.delete(7, user_id="asha")
        client.history(7, user_id="asha")
        client.get(7)
        self.assertTrue(script.calls[0].url.endswith("/memories/7?userId=a+b"), script.calls[0].url)
        self.assertEqual(json.loads(script.calls[1].body), {"content": "Updated", "userId": "asha"})
        self.assertTrue(script.calls[2].url.endswith("/memories/7?userId=asha"))
        self.assertTrue(script.calls[3].url.endswith("/memories/7/history?userId=asha"))
        self.assertTrue(script.calls[4].url.endswith("/memories/7"), "no user, no userId")

    def test_evidence_routes(self):
        script = Script(
            [
                (200, {"ok": True, "results": [{"path": "wiki/rivers.md", "title": "Rivers", "snippet": "Nile", "score": 1}]}),
                (200, {"ok": True, "results": [{"title": "Atlas", "path": "raw/sources/atlas.pdf", "snippet": "Nile p2", "score": 0.5}]}),
                (
                    200,
                    {
                        "ok": True,
                        "projectId": "p",
                        "entities": ["Nile"],
                        "facts": [
                            {
                                "subject": "Nile",
                                "predicate": "located_in",
                                "object": "Africa",
                                "statement": "The Nile is in Africa",
                                "date": "2020",
                                "confidence": 0.7,
                                "evidence": [{"sourcePath": "raw/sources/atlas.pdf", "page": 2, "quote": "in Africa"}],
                            }
                        ],
                    },
                ),
            ]
        )
        client = MemoryClient(project_id="proj/1", transport=script)
        wiki = client.search_wiki("nile", top_k=3, include_content=True)
        sources = client.search_sources("nile", prefer_paths=["raw/sources/atlas.pdf"], max_chars=8000)
        graph = client.search_graph("nile", max_facts=12)
        self.assertEqual(wiki[0].path, "wiki/rivers.md")
        self.assertIn("/projects/proj%2F1/search", script.calls[0].url)
        self.assertEqual(json.loads(script.calls[0].body)["includeContent"], True)
        self.assertEqual(sources[0].path, "raw/sources/atlas.pdf")
        self.assertEqual(graph.facts[0].evidence[0].page, 2)
        self.assertEqual(json.loads(script.calls[2].body)["maxFacts"], 12)

    def test_api_error_and_non_json(self):
        script = Script([(400, {"ok": False, "error": "query is required"}), (502, "nope")])
        client = MemoryClient(transport=script)
        with self.assertRaises(ValueError):
            client.search("   ")
        with self.assertRaises(LlmWikiError) as caught:
            client.list()
        self.assertEqual(caught.exception.status, 400)
        self.assertIn("query is required", str(caught.exception))
        with self.assertRaises(LlmWikiError) as caught:
            client.list()
        self.assertEqual(caught.exception.status, 502)

    def test_chat_turn_searches_then_saves_and_skips_save_when_generate_fails(self):
        script = Script(
            [
                (200, {"ok": True, "memories": [memory(id=8, content="Answer in three bullets")]}),
                (200, {"ok": True, "projectId": "p", "memories": [memory()], "messages": []}),
                (200, {"ok": True, "projectId": "p", "results": [{"id": 9, "memory": "kept", "event": "ADD"}]}),
                (200, {"ok": True, "memories": []}),
                (200, {"ok": True, "projectId": "p", "memories": [], "messages": []}),
            ]
        )
        client = MemoryClient(transport=script)
        turn = chat_turn(client, "how should I cite?", lambda text, system: f"answer:{text}", user_id="asha")
        self.assertIn("fallible context", turn.system)
        self.assertIn("three bullets", turn.system, "a standing preference is recalled even when the question does not match it")
        self.assertEqual([m.id for m in turn.memories], [8, 7])
        self.assertEqual(turn.reply, "answer:how should I cite?")
        self.assertEqual(turn.events[0].id, 9)
        self.assertEqual(script.calls[0].method, "GET")
        saved = json.loads(script.calls[2].body)
        self.assertEqual(saved["messages"][1]["content"], turn.reply)

        def fail(_text, _system):
            raise RuntimeError("model down")

        with self.assertRaises(RuntimeError):
            chat_turn(client, "again", fail, user_id="asha")
        self.assertEqual(len(script.calls), 5)

    def test_prompt_tools_and_langgraph_node(self):
        self.assertEqual(format_memory_prompt([]), "")
        block = format_memory_prompt([type("M", (), {"kind": "correction", "content": "Pulakesin I"})()])
        self.assertIn("[correction] Pulakesin I", block)
        self.assertEqual(message_text({"content": [{"type": "text", "text": "hello"}]}), "hello")

        script = Script(
            [
                (200, {"ok": True, "memories": [memory()], "messages": []}),
                (200, {"ok": True, "projectId": "p", "results": [{"id": 1, "memory": "Gate code is 42", "event": "ADD"}]}),
                (200, {"ok": True, "results": [{"title": "Atlas", "path": "raw/a.pdf", "snippet": "quoted"}]}),
                (200, {"ok": True, "results": []}),
                (200, {"ok": True, "entities": [], "facts": [], "note": "This project has no knowledge graph yet. Build it first."}),
                (200, {"ok": True, "memories": []}),
                (200, {"ok": True, "memories": [memory()], "messages": []}),
                (200, {"ok": True, "projectId": "p", "results": [{"id": 2, "memory": "trip", "event": "ADD"}]}),
            ]
        )
        client = MemoryClient(transport=script)
        self.assertIn("page citations", search_memory_text(client, "cite", {"user_id": "asha"}))
        self.assertIn("ADD #1", save_memory_text(client, "Gate code is 42", {"user_id": "asha"}))
        evidence = gather_evidence(client, "nile")
        self.assertIn("raw/a.pdf", evidence)
        self.assertIn("no knowledge graph", evidence)

        seen = {}

        def llm(system, messages):
            seen["system"] = system
            seen["messages"] = messages
            return {"role": "assistant", "content": "Use page numbers."}

        result = langgraph_turn(
            client,
            llm,
            {"messages": [{"role": "user", "content": "how do I cite?"}], "mem0_user_id": "asha"},
            instructions="You are a research assistant.",
        )
        self.assertEqual(result["messages"][0]["content"], "Use page numbers.")
        self.assertIn("research assistant", seen["system"])
        self.assertIn("fallible context", seen["system"])

    def test_episode_conflicts_and_claude_agent(self):
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "results": [{"id": 9, "memory": "Acme deal is won", "event": "ADD"}]}),
                (200, {"ok": True, "projectId": "p", "conflicts": [{"id": 1, "reason": "May against June"}]}),
                (200, {"ok": True, "projectId": "p", "result": {"context": "- Acme deal is won", "memories": [], "messages": []}}),
            ]
        )
        client = MemoryClient(api_key="tok", project_id="p", transport=script)
        added = client.add_episode(data={"deal": "Acme", "stage": "won"}, source="Salesforce", user_id="asha")
        body = json.loads(script.calls[0].body)
        self.assertTrue(script.calls[0].url.endswith("/projects/p/episodes"))
        self.assertEqual(body, {"userId": "asha", "type": "json", "data": {"deal": "Acme", "stage": "won"}, "source": "Salesforce"})
        self.assertEqual(added.results[0].id, 9)
        with self.assertRaises(ValueError):
            client.add_episode("text", data={"a": 1})
        self.assertEqual(client.conflicts(user_id="a b")[0]["reason"], "May against June")
        self.assertTrue(script.calls[1].url.endswith("/memories/conflicts?userId=a%20b"))
        self.assertEqual(memory_system_prompt(client, "Acme?", "Be brief.", user_id="asha"), "Be brief.\n\n# What you know\n- Acme deal is won")
        server = memory_mcp_server(client)
        self.assertEqual((server["type"], server["env"]["LLM_WIKI_API_TOKEN"]), ("stdio", "tok"))

    def test_org_and_team_memory(self):
        memory = {"id": 4, "content": "Deploys are on Tuesdays", "visibility": "team", "team": "platform", "status": "active"}
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "memory": memory}),
                (200, {"ok": True, "orgId": "local", "results": [{"id": 5, "memory": "Office closes at 7", "event": "PROPOSE"}]}),
                (200, {"ok": True, "orgId": "local", "memories": [memory]}),
                (200, {"ok": True, "orgId": "local", "member": {"userId": "ravi", "role": "lead"}}),
                (200, {"ok": True, "orgId": "local", "teams": [{"team": "platform", "role": "lead", "members": 2}]}),
                (200, {"ok": True, "projectId": "p", "memories": [memory], "messages": []}),
                (200, {"ok": True, "orgId": "local", "deleted": 3}),
            ]
        )
        client = MemoryClient(api_key="tok", project_id="p", transport=script)
        promoted = client.promote(7, visibility="team", team="platform", user_id="asha")
        self.assertTrue(script.calls[0].url.endswith("/projects/p/memories/7/promote"))
        self.assertEqual(json.loads(script.calls[0].body), {"visibility": "team", "team": "platform", "userId": "asha"})
        self.assertEqual((promoted.visibility, promoted.team), ("team", "platform"))
        self.assertEqual(client.org_add("Office closes at 7", user_id="mia").event, "PROPOSE")
        self.assertTrue(script.calls[1].url.endswith("/org/memories"))
        self.assertEqual(client.org_memories(status="proposed", user_id="boss")[0].id, 4)
        self.assertIn("/org/memories?status=proposed&userId=boss", script.calls[2].url)
        self.assertEqual(client.add_team_member("platform", "ravi", role="lead")["role"], "lead")
        self.assertEqual(json.loads(script.calls[3].body), {"memberId": "ravi", "role": "lead"})
        self.assertEqual(client.teams(user_id="ravi")[0]["members"], 2)
        client.search("deploy day", user_id="asha", scopes=["user", "team"])
        self.assertEqual(json.loads(script.calls[5].body)["scopes"], ["user", "team"])
        self.assertEqual(client.org_forget_user("ravi"), 3)
        self.assertEqual(script.calls[6].method, "DELETE")

    def test_core_memory_blocks(self):
        block = {"id": 1, "label": "human", "value": "Asha prefers email.", "version": 2}
        script = Script(
            [
                (200, {"ok": True, "projectId": "p", "block": block}),
                (200, {"ok": True, "projectId": "p", "block": block}),
                (409, {"ok": False, "error": "Conflict: block human is at version 2, not 1; read it again"}),
                (200, {"ok": True, "projectId": "p", "blocks": [block]}),
            ]
        )
        client = MemoryClient(api_key="tok", project_id="p", transport=script)
        agent = AgentMemory(client, user_id="asha", agent_id="ada", core_memory=True)
        names = [spec.name for spec in agent.tools()]
        self.assertIn("core_memory_append", names)
        self.assertIn("core_memory_replace", names)
        self.assertIn("Asha prefers email.", agent.call_tool("core_memory_append", {"label": "human", "text": "Asha prefers email."}))
        self.assertTrue(script.calls[0].url.endswith("/projects/p/memories/blocks/human/append"))
        self.assertEqual(json.loads(script.calls[0].body), {"text": "Asha prefers email.", "userId": "asha", "agentId": "ada", "shared": False})
        agent.call_tool("core_memory_replace", {"label": "persona", "old_text": "a", "new_text": "b"})
        self.assertEqual(json.loads(script.calls[1].body), {"old": "a", "new": "b", "userId": "", "agentId": "ada", "shared": True})
        with self.assertRaises(LlmWikiError):
            client.set_block("human", "x", user_id="asha", expected_version=1)
        self.assertEqual(client.blocks(user_id="asha", agent_id="ada")[0]["label"], "human")
        self.assertNotIn("core_memory_append", [s.name for s in AgentMemory(client).tools()])

    def test_context_one_call(self):
        script = Script(
            [
                (
                    200,
                    {
                        "ok": True,
                        "projectId": "p",
                        "result": {
                            "context": "## Known facts\n- Acme renewed (2026-03-01) [acme.pdf]",
                            "profile": None,
                            "facts": [{"statement": "Acme renewed", "date": "2026-03-01", "source": "acme.pdf", "confidence": 0.9}],
                            "memories": [memory()],
                            "messages": [],
                            "passages": [],
                            "tokens": 14,
                            "tookMs": 42,
                        },
                    },
                ),
                (200, {"ok": True, "linked": 3}),
            ]
        )
        client = MemoryClient(project_id="p", transport=script)
        found = client.context("What about Acme?", user_id="asha", max_tokens=500, include=["facts", "memories"], graph=True)
        body = json.loads(script.calls[0].body)
        self.assertTrue(script.calls[0].url.endswith("/projects/p/context"))
        self.assertEqual(body, {"query": "What about Acme?", "userId": "asha", "maxTokens": 500, "include": ["facts", "memories"], "graph": True})
        self.assertIn("Acme renewed", found.context)
        self.assertEqual((found.facts[0]["source"], found.memories[0].id, found.tokens, found.took_ms), ("acme.pdf", 7, 14, 42))
        self.assertEqual(client.link_memories(), 3)
        with self.assertRaises(ValueError):
            client.context("  ")

    def test_openai_agents_memory_instructions(self):
        from llmwiki.integrations.openai_agents import memory_instructions

        script = Script([(200, {"ok": True, "result": {"context": "- Asha prefers citations"}})])
        client = MemoryClient(transport=script)
        build = memory_instructions(client, "You help Asha.", user_id="asha")

        class Run:
            context = {"messages": [{"role": "user", "content": "How should I cite?"}]}

        self.assertEqual(build(Run(), None), "You help Asha.\n\n# What you know\n- Asha prefers citations")
        self.assertEqual(json.loads(script.calls[0].body)["query"], "How should I cite?")

        class Empty:
            context = None

        self.assertEqual(build(Empty(), None), "You help Asha.", "no question, no lookup")

    def test_framework_helpers_and_missing_optional_packages(self):
        script = Script(
            [
                (200, {"ok": True, "result": {"context": "", "facts": [], "memories": [], "messages": [], "passages": []}}),
                (200, {"ok": True, "result": {"context": "", "facts": [], "memories": [], "messages": [], "passages": []}}),
                (200, {"ok": True, "projectId": "p", "results": [{"id": 4, "memory": "beach", "event": "ADD"}]}),
                (200, {"ok": True, "projectId": "p", "results": [{"id": 5, "memory": "beach", "event": "ADD"}]}),
            ]
        )
        client = MemoryClient(transport=script)
        self.assertEqual(retrieve_context(client, "trip", user_id="asha"), "No relevant memories found.")
        self.assertEqual(user_context(client, "asha", "trip"), "No relevant memories found.")
        saved = save_interaction(client, "plan a trip", "beach", user_id="asha")
        self.assertEqual(saved.results[0].memory, "beach")
        remembered = remember_result(client, "asha", "plan a trip", "beach")
        self.assertEqual(remembered.results[0].id, 5)

        self._expect_optional(langchain_memory_tools, "langchain_core", "langchain-core", client)
        self._expect_optional(crewai_memory_tools, "crewai", "crewai", client)
        self._expect_optional(openai_memory_tools, "agents", "openai-agents", client)

    def _expect_optional(self, factory, module_name, package, client):
        try:
            __import__(module_name)
        except ImportError:
            with self.assertRaises(ImportError) as caught:
                factory(client, user_id="asha")
            self.assertIn(package, str(caught.exception))
        else:
            tools = factory(client, user_id="asha")
            self.assertGreaterEqual(len(tools), 4)


if __name__ == "__main__":
    unittest.main()
