# Memoryx with any agent, any platform, or just an LLM

Memoryx is a memory service behind a plain HTTP API. Everything else (MCP,
the SDKs, framework adapters) is a thin layer over that API. Any agent that
can send an HTTP request, or call a tool, can use both brains:

| Brain | Holds | Calls |
|---|---|---|
| **Organisation brain** (shared) | Documents (SOPs, policies, manuals, data), the knowledge graph built from them, approved organisation and team memory | `sources/search`, `kg/search`, `org/memories/search`; `sync/…` to load documents |
| **User brain** (one per person) | What each user said: preferences, facts, corrections, earlier conversations | `memories` (add), `memories/search`, `context` |

The server does the hard parts itself: it extracts memories from chats,
resolves contradictions, keeps version history, keeps users apart (service
keys), enforces permissions per key, holds organisation knowledge for admin
approval, and sends webhooks. The agent only decides *when* to read and write.

**Before you start:** a server address (e.g. `https://memoryx.onrender.com`),
a key and a project id. See [`../KEYS-AND-IDS.md`](../KEYS-AND-IDS.md). For
an agent serving many users, use a **service key** (memory read and write,
knowledge read) and send each user's id as `userId`.

## Choose a way in

| You have | Use | Code | Example here |
|---|---|---|---|
| Any LLM, no framework, no tool calling | **Recall before, capture after** | 3 HTTP calls per turn | [`plain_llm.py`](plain_llm.py) |
| An LLM with tool/function calling, no framework | **Memory as tools** | a 20-line loop | [`tool_calling.py`](tool_calling.py) |
| Any language or tool that sends HTTP | **REST** | `curl` | [`curl-quickstart.sh`](curl-quickstart.sh) |
| Claude Code, Cursor, VS Code, or another MCP client | **MCP** | none | [`mcp/`](mcp/) |
| A platform that imports tools from OpenAPI | **OpenAPI import** | none | [`memoryx-agent-tools.openapi.json`](memoryx-agent-tools.openapi.json) |
| LangGraph, LangChain, CrewAI, OpenAI Agents, Claude Agent SDK, Vercel AI, Mastra | **Adapters** | a few lines | [`../AGENT-INTEGRATION.md`](../AGENT-INTEGRATION.md), [support bot](../python/examples/support_bot/) |

### 1. Any LLM: recall before, capture after

```python
from memoryx_http import Memoryx, chat
mx = Memoryx()                                   # MEMORYX_URL, MEMORYX_KEY, MEMORYX_PROJECT

def answer(user_id, question):
    docs = mx.search_knowledge(question)          # organisation brain
    about_user = mx.user_context(question, user_id)  # user brain, prompt-ready
    system = "Company knowledge:\n" + "\n\n".join(h["snippet"] for h in docs) + "\n\nAbout this user:\n" + about_user
    reply = chat([{"role": "system", "content": system}, {"role": "user", "content": question}])["content"]
    mx.capture(question, reply, user_id)          # the server extracts what to remember
    return reply
```

`chat()` calls any OpenAI-compatible endpoint (`LLM_BASE_URL`, `LLM_API_KEY`,
`LLM_MODEL`): OpenAI, Azure OpenAI, Ollama, vLLM, LM Studio, Groq, Together,
OpenRouter, or the Memoryx server's own model at `$MEMORYX_URL/api/v1/llm`.
For any other model, replace that one function. Nothing else changes.

```bash
pip install httpx
export MEMORYX_URL=https://memoryx.onrender.com MEMORYX_KEY=lwk_... MEMORYX_PROJECT=ws_...
export LLM_API_KEY=sk-... LLM_MODEL=gpt-4o-mini
python plain_llm.py --user alice "What is our refund limit?"
```

### 2. Tool calling, no framework

`memoryx_http.py` defines five tools once (`search_knowledge`,
`search_org_memory`, `search_memory`, `save_memory`, `propose_org_memory`) and
gives them in each provider's format:

| Provider | Format |
|---|---|
| OpenAI and OpenAI-compatible | `openai_tools()` |
| Anthropic Claude (Messages API) | `anthropic_tools()` |
| Google Gemini | `gemini_tools()` |

`run_tool(mx, user_id, name, arguments)` runs any tool call and returns the
text for the model. `tool_calling.py` is the whole loop:

```bash
python tool_calling.py --trace --user alice "Remember that I work night shifts. Then tell me what our escalation SOP says about legal threats."
#   → save_memory({"content": "User works night shifts."})
#   → search_knowledge({"query": "escalation SOP legal threats"})
# I've saved that you work night shifts. Regarding legal threats, SOP-ESC-01 says … (See source: SOP-ESC-01)
```

### 3. REST from anything

[`curl-quickstart.sh`](curl-quickstart.sh) shows the calls an agent needs:
save, search, context, document search, capturing a turn, and waiting for
its extraction. Run it with `CLEANUP=1` to erase the test user afterwards. Every call:
`$MEMORYX_URL/api/v1/agent/…` with `Authorization: Bearer lwk_…`. Full
reference: `$MEMORYX_URL/api/v1/agent/openapi.json`. Generate a typed client
for Java, Go, C#, Kotlin, Ruby or others from it:

```bash
npx @openapitools/openapi-generator-cli generate -i https://memoryx.onrender.com/api/v1/agent/openapi.json -g go -o memoryx-go
```

### 4. MCP clients (no code)

Endpoint `https://memoryx.onrender.com/mcp`, Streamable HTTP, header
`Authorization: Bearer lwk_…` (a personal key: MCP clients act as you).

| Client | File |
|---|---|
| Claude Code | [`mcp/claude-code.sh`](mcp/claude-code.sh), or [`mcp/claude-code.mcp.json`](mcp/claude-code.mcp.json) as the project's `.mcp.json` |
| Cursor | [`mcp/cursor.json`](mcp/cursor.json) → `~/.cursor/mcp.json` |
| VS Code | [`mcp/vscode.json`](mcp/vscode.json) → `.vscode/mcp.json` (asks for the key) |

The web app's **Settings → API + MCP → Manage keys** also gives the settings
when you create a key. Hosted MCP is on in the Docker image (Render, GKE). A
server you run yourself needs `LLM_WIKI_MCP_ENTRY` pointing at the built
`mcp-server/dist/src/http.js` (`cd mcp-server && npm run build`).

### 5. Agent platforms that import OpenAPI

[`memoryx-agent-tools.openapi.json`](memoryx-agent-tools.openapi.json) is
ready to import: OpenAPI **3.0.3**, the 7 operations an agent needs (both
brains, read and write), and the server set to `https://memoryx.onrender.com`.
Authentication: HTTP bearer with your `lwk_` key.

| Platform | What to look for |
|---|---|
| Microsoft Copilot Studio | Add a REST API tool (or custom connector) from an OpenAPI file; authentication: API key in the `Authorization` header, value `Bearer lwk_…` |
| Amazon Bedrock Agents | An action group defined with an API schema (Bedrock needs OpenAPI 3.0, which this is) |
| Google Vertex AI Agent Builder | An OpenAPI tool |
| Dify, Coze, custom GPT actions | A custom tool or action from an OpenAPI schema |

Other server, other operations, or OpenAPI 3.1:

```bash
python openapi_subset.py --server https://your-memoryx.example.com -o tools.json
python openapi_subset.py --ops memoryContext,searchMemories,addMemory -o memory-only.json
python openapi_subset.py --openapi-31 -o tools-31.json
```

Menus and limits differ between platforms and change over time; check your
platform's documentation for where its OpenAPI import lives.

### 6. Workflow tools (n8n, Make, Zapier, Flowise)

Use an HTTP Request step before the model step (recall: `POST …/context` and
`POST …/sources/search`) and one after it (capture: `POST …/memories` with
`messages`, `infer: true`, `async: true`). The bodies are the ones in
`curl-quickstart.sh`. To start a workflow when memory changes, add a
webhook (`POST /api/v1/agent/webhooks`) pointing at the workflow's webhook
trigger.

## Design choices that keep it generic

- **A user is just a string.** `userId` is whatever your platform calls the
  user (customer id, email hash, Slack id). One service key serves all your
  users and keeps them apart. A personal key is only ever its owner: a call
  that names anyone else is refused, so it can't touch the owner's memory in
  that user's name.
- **Private facts stay private.** A service key never sees what is private to
  the person who made it. Send `userId` with graph and source searches too, to
  include what is private to that user.
- **Labels instead of fixed structure.** `agentId` and `runId` separate
  memory per bot or per conversation when you send them, and share it when
  you don't. Use them consistently: a search with an `agentId` sees only
  memories saved with the same one.
- **Prompt-ready output.** `/context` returns one block of text within a token
  budget, so even a model without tool calling benefits.
- **Commitments without code.** Capture turns with `assistant: true` and
  Memoryx keeps what the agent did, promised or offered (a ticket, a
  booking, a claim, a refund) as a `commitment`, with its reference
  numbers. Open commitments head every `/context` for that person, whatever
  the question, so any agent follows up on them.
- **Permissions per key.** Read-only keys for untrusted agents, service keys
  for products, keys limited to some projects for partners, expiry and
  request limits per key.
- **Push as well as pull.** Webhooks tell other systems (CRM, analytics,
  other agents) when memory changes.

## Tests

Offline: `python -m unittest test_any_agent` (needs `httpx`) checks the tool
formats for each provider, the tool runner against a fake server, the
OpenAPI 3.1 → 3.0 conversion, and that `memoryx-agent-tools.openapi.json` is
current. The full spec and both subsets also pass `openapi-spec-validator`.

Live, against a Memoryx server with a service key and the server's own model
(through its OpenAI-compatible endpoint):

| Example | Result |
|---|---|
| `plain_llm.py` | Answered "USD 200" from the returns SOP with its file; on the next visit, recalled "answers in one sentence" |
| `tool_calling.py` | The model called `save_memory`, then `search_knowledge`, and cited SOP-ESC-01 |
| `curl-quickstart.sh` | All calls succeeded; waited for extraction, then erased the test user |
| MCP (`/mcp`) | Handshake, 17 tools listed, `llm_wiki_search_sources` returned the SOP fact with its file; no key → 401 |
