"""Offline tests for the any-agent examples: tool formats, tool runner, OpenAPI subset.

    python -m unittest test_any_agent      (needs httpx)
"""

from __future__ import annotations

import json
import unittest
from pathlib import Path

import httpx

import openapi_subset
from memoryx_http import TOOLS, Memoryx, anthropic_tools, gemini_tools, openai_tools, run_tool

SPEC = Path(__file__).resolve().parents[2] / "src-tauri" / "openapi.json"


class FakeServer:
    """Records requests and answers like the Memoryx agent API."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, str, dict]] = []

    def __call__(self, request: httpx.Request) -> httpx.Response:
        body = json.loads(request.content) if request.content else {}
        self.requests.append((request.method, request.url.path, body))
        path = request.url.path
        if path.endswith("/sources/search"):
            return httpx.Response(200, json={"ok": True, "results": [{"path": "raw/sources/sops/refunds.md", "snippet": "Agents may refund up to USD 200."}]})
        if path.endswith("/memories/search") or path.endswith("/org/memories/search"):
            return httpx.Response(200, json={"ok": True, "memories": [{"id": 1, "content": "Prefers short answers."}]})
        if path == "/api/v1/agent/org/memories":
            return httpx.Response(200, json={"ok": True, "results": [{"id": 2, "event": "PROPOSE", "memory": body["content"]}]})
        if path.endswith("/memories"):
            return httpx.Response(200, json={"ok": True, "results": [{"id": 3, "event": "ADD"}]})
        if path.endswith("/context"):
            return httpx.Response(200, json={"ok": True, "result": {"context": "- Prefers short answers."}})
        return httpx.Response(403, json={"ok": False, "error": "This API key lacks the 'knowledge:write' scope"})


def client(server: FakeServer) -> Memoryx:
    return Memoryx("https://memoryx.test", "lwk_test", "ws_1", transport=httpx.MockTransport(server))


class ToolFormats(unittest.TestCase):
    def test_every_provider_gets_every_tool(self):
        names = [t["name"] for t in TOOLS]
        self.assertEqual([t["function"]["name"] for t in openai_tools()], names)
        self.assertEqual([t["name"] for t in anthropic_tools()], names)
        self.assertEqual([t["name"] for t in gemini_tools()[0]["function_declarations"]], names)
        for t in anthropic_tools():
            self.assertEqual(t["input_schema"]["type"], "object")
            self.assertTrue(t["input_schema"]["required"])


class ToolRunner(unittest.TestCase):
    def setUp(self):
        self.server = FakeServer()
        self.mx = client(self.server)

    def test_search_knowledge_cites_the_file(self):
        out = run_tool(self.mx, "alice", "search_knowledge", '{"query": "refund limit"}')
        self.assertIn("raw/sources/sops/refunds.md", out)
        method, path, body = self.server.requests[-1]
        self.assertEqual((method, path), ("POST", "/api/v1/agent/projects/ws_1/sources/search"))
        self.assertEqual(body["query"], "refund limit")

    def test_user_memory_calls_carry_the_user(self):
        run_tool(self.mx, "alice", "save_memory", {"content": "Prefers short answers."})
        run_tool(self.mx, "alice", "search_memory", {"query": "style"})
        for _, _, body in self.server.requests:
            self.assertEqual(body["userId"], "alice")

    def test_org_proposal_reports_waiting_for_approval(self):
        self.assertIn("approval", run_tool(self.mx, "alice", "propose_org_memory", {"content": "Refund limit is USD 200."}))

    def test_capture_sends_both_messages_for_extraction(self):
        self.mx.capture("I live in Pune.", "Noted.", "alice")
        _, path, body = self.server.requests[-1]
        self.assertTrue(path.endswith("/memories"))
        self.assertEqual([m["role"] for m in body["messages"]], ["user", "assistant"])
        self.assertTrue(body["infer"] and body["async"])

    def test_context_and_errors(self):
        self.assertIn("short answers", self.mx.user_context("style", "alice"))
        with self.assertRaisesRegex(RuntimeError, "knowledge:write"):
            self.mx.call("POST", "/projects/ws_1/sync/x", {})
        self.assertEqual(run_tool(self.mx, "alice", "nope", {}), "Unknown tool: nope")


class OpenApiSubset(unittest.TestCase):
    @unittest.skipUnless(SPEC.exists(), "needs the repository's openapi.json")
    def test_30_subset_has_no_31_keywords_and_keeps_referenced_schemas(self):
        spec = json.loads(SPEC.read_text())
        out = openapi_subset.subset(spec, openapi_subset.DEFAULT_OPS, "https://m.example.com")
        self.assertEqual(out["openapi"], "3.0.3")
        self.assertEqual(out["servers"][0]["url"], "https://m.example.com/api/v1/agent")
        ops = {op["operationId"] for item in out["paths"].values() for op in item.values()}
        self.assertEqual(ops, set(openapi_subset.DEFAULT_OPS))
        text = json.dumps(out)
        self.assertNotIn('"const"', text)
        self.assertNotIn('"type": [', text)
        for name in openapi_subset.refs(out["paths"]):
            self.assertIn(name, out["components"]["schemas"])

    def test_type_lists_become_nullable(self):
        self.assertEqual(openapi_subset.to_30({"type": ["string", "null"]}), {"type": "string", "nullable": True})
        self.assertEqual(openapi_subset.to_30({"const": False}), {"enum": [False]})

    @unittest.skipUnless(SPEC.exists(), "needs the repository's openapi.json")
    def test_unknown_operation_is_refused(self):
        with self.assertRaises(SystemExit):
            openapi_subset.subset(json.loads(SPEC.read_text()), ["noSuchOp"], "https://m.example.com")

    def test_committed_file_is_current(self):
        committed = Path(__file__).with_name("memoryx-agent-tools.openapi.json")
        if not (committed.exists() and SPEC.exists()):
            self.skipTest("needs both files")
        fresh = openapi_subset.subset(json.loads(SPEC.read_text()), openapi_subset.DEFAULT_OPS, "https://memoryx.onrender.com")
        self.assertEqual(json.loads(committed.read_text()), fresh, "regenerate: python openapi_subset.py --spec ../../src-tauri/openapi.json -o memoryx-agent-tools.openapi.json")


if __name__ == "__main__":
    unittest.main()
