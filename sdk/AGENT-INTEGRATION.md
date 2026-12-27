# Memoryx as a memory service for agents

How the hosted app (Render, GKE or any host) serves agents: what it exposes,
how agents authenticate, how to wire it into each framework, and what is
changed to make it a public memory API.

## Three ways in

No framework, another platform, or just an LLM: see [`any-agent/`](any-agent/README.md) (plain LLM, tool calling for OpenAI/Claude/Gemini formats, curl, MCP client configs, and an OpenAPI 3.0 file for agent platforms).

| Surface | Endpoint | For |
|---|---|---|
| **REST API** | `https://HOST/api/v1/agent/...` | Any language; what the SDKs call. OpenAPI 3.1: `GET /api/v1/agent/openapi.json` (no key needed) |
| **Hosted MCP** (Streamable HTTP) | `https://HOST/mcp` | MCP clients (Claude Desktop, Claude Code, Cursor, IDE agents); no code |
| **SDKs** | PyPI `memoryx-sdk` (import `llmwiki`), npm `llm-wiki-client` | Agent code, with adapters per framework |

All three authenticate with an API key (`Authorization: Bearer lwk_…`)
created in **Settings → API + MCP → Manage keys**.

## Keys

| | Personal key | Service key |
|---|---|---|
| Acts as | its owner | its owner's product, for many end users |
| `userId` sent by the caller | ignored: always the owner | honoured: each end user's memory kept apart |
| Typical use | Claude/Cursor MCP, scripts, your own agent | a SaaS app or bot serving its own users |

Both see only the projects the owner can open and write only where the owner
may write. When making a key you can also choose:

- **Scopes** (permissions): `memory:read`, `memory:write`, `knowledge:read`
  (wiki, sources, graph), `knowledge:write` (sync, records). A key with chosen
  scopes, and every service key, can use only the agent API and `/mcp`; a
  request outside its scopes gets `403`. Keys made without scopes keep full access.
- **Projects**: limit the key to some projects.
- **Expiry**: 7, 30, 90 or 365 days, or never.
- **Limits**: its own requests a second (and burst) and a daily quota; empty
  means the server's (default 20 a second, bursts of 60, set with
  `LLM_WIKI_RATE_PER_SECOND` / `LLM_WIKI_RATE_BURST`). Over the limit: `429`
  with `Retry-After`; the quota resets at 00:00 UTC.

Requests per key per day are recorded (`GET /api/v1/auth/keys/{id}/usage`,
and "requests today" on the keys page), for quotas and billing.

**Service keys and end users.** Send your own user id as `userId` (SDK
`user_id=`). The server stores it as `eu:{key owner}:{userId}`, so ids from
different key owners never collide and one end user's search never sees
another's memories. `DELETE …/memories?userId=…` erases one end user.

```python
memory = MemoryClient(api_key=SERVICE_KEY, base_url="https://HOST", project_id="prj_…")
memory.add("Prefers vegetarian food", user_id=customer.id)
memory.search("food preferences", user_id=customer.id)
```

## What an agent can do

**Personal memory** (`/projects/{id}/memories…`, SDK `MemoryClient`):

| Operation | SDK | Route |
|---|---|---|
| Remember a statement, or extract memories from a conversation (`infer`, optional `async_`) | `add` | `POST /memories` |
| Search (vector + keyword + entity, graph hops, recency) | `search` | `POST /memories/search` |
| Answer a question from memory | `answer` | `POST /memories/answer` |
| Prompt-ready context: core blocks, memories, organization knowledge, within a token budget | `context` | `POST /context` |
| List, get, update, delete, delete all, version history | `list`, `get`, `update`, `delete`, `delete_all`, `history` | `/memories`, `/memories/{id}`, `/memories/{id}/history` |
| Dated events from a conversation | `add_episode` | `POST /episodes` |
| Contradictions to resolve | `conflicts` | `GET /memories/conflicts` |
| Core memory blocks (always-in-context notes; set, append, replace, history) | `blocks`, `set_block`, … | `/memories/blocks…` |
| Link memories, forget a chat's memories | `link_memories`, `forget_messages` | `/memories/link`, `/memories/forget-messages` |

**Shared memory:** a memory is `private` (default), `shared` (the project),
`team` or `org`. Organization and team memories (`/org/memories…`, `org_add`,
`org_search`, `org_approve`, `org_reject`, `promote`) wait for an admin's
approval when a non-admin writes them. Search and context take `scopes` to
mix personal, team and organization memory.

**Organizational knowledge** (read-only for agents): the project's wiki
(`search_wiki` → `POST /search`), source passages (`search_sources`), and the
evidence-backed knowledge graph (`search_graph` → `POST /kg/search`), all with
citations to file and page.

**Data in:** `sync_documents`, `sync_records`, `query_records` let an agent
or pipeline push documents and table rows into a project (`/sync/…`,
`/records/…`).

Scope fields `user_id`, `agent_id` and `run_id` separate memories. A
personal key always stores memories for its owner; a service key stores
them for the `user_id` sent (see Keys).

Calls on one memory by id (get, update, delete, history, share, promote,
approve, reject): with a service key, always send the `user_id` they are for.
The answer is then 404 unless the memory is that user's or shared with the
project. Without it, the key reaches any of its users' memories.

## Webhooks

`POST /api/v1/agent/webhooks` {url, projectId, events?} (SDK
`create_webhook`) or the keys page: memory changes are `POST`ed to your HTTPS
endpoint in batches of up to 100, oldest first: `memory.added`, `.replaced`,
`.updated`, `.approved`, `.proposed`, `.shared`, `.promoted`, `.merged`,
`.deleted`, `.deleted_all`. Each event has the end user's `userId`, the
memory's text (none for deletions or erased memories), and its kind.

- A webhook receives only what its owner could read: their memories, their
  service keys' end users', and the project's shared memories.
- Check `X-Memoryx-Signature` with the secret shown when it was made:
  `verify_webhook(secret, raw_body, header)` (Python) or
  `verifyWebhook(...)` (JS). Answer 2xx; otherwise it is retried with
  backoff and turned off after 15 failures in a row (turn it on again to
  resume where it stopped).
- HTTPS to public addresses only (no private or internal networks).

## Framework adapters

`AgentMemory(memory=MemoryClient(), agent_id=…)` turns the client into agent
tools (same set in Python and JS): `search_memory`, `save_memory`,
`correct_memory`, `forget_memory`, `ask_memory`, `search_wiki`,
`search_sources`, `search_knowledge_graph`, and with `core_memory=True`
`core_memory_append` / `core_memory_replace`. It also gives
`recall_prompt(query)` / `context_prompt(query)` for standing context.

| Framework | Adapter |
|---|---|
| LangGraph | `llmwiki.integrations.langgraph`: `langgraph_agent_tools`, `recall_node`, `context_node`, `capture_node` |
| LangChain | `llmwiki.integrations.langchain`: `langchain_agent_tools`, `retrieve_context`, `save_interaction` |
| CrewAI | `llmwiki.integrations.crewai`: `crewai_agent_tools`, `user_context`, `remember_result` |
| OpenAI Agents SDK | `llmwiki.integrations.openai_agents` |
| Claude Agent SDK | `llmwiki.integrations.claude_agent`: `memory_mcp_server`, `remember_turn`, `memory_system_prompt` |
| Vercel AI SDK, Mastra (JS) | `sdk/js/src/integrations/vercel-ai.ts`, `mastra.ts` |
| Anything else | `MemoryClient` methods, or the REST routes directly |

Three patterns, usually combined:
1. **Memory as tools**: the model decides when to search or save.
2. **Recall before, capture after**: load `context_prompt` into the system
   prompt before the turn; `add(messages, infer=True)` after it (LangGraph:
   `recall_node` / `capture_node` around the model node).
3. **MCP**: point an MCP client at `/mcp`; no code.

### Minimal setup

```bash
pip install memoryx-sdk        # or, before the first release:
pip install "git+https://github.com/specialshweta26/Wiki_memory.git#subdirectory=sdk/python"
export LLM_WIKI_API_BASE_URL=https://HOST LLM_WIKI_API_TOKEN=lwk_... LLM_WIKI_PROJECT_ID=prj_...
```

```python
from llmwiki import AgentMemory, MemoryClient
from llmwiki.integrations.langgraph import langgraph_agent_tools, recall_node, capture_node

agent = AgentMemory(memory=MemoryClient(), agent_id="support-bot")
tools = langgraph_agent_tools(agent)
```

Full example: `sdk/python/examples/tutor_agent_langgraph.py`; Node:
`sdk/js/examples/run_node_frameworks.mjs`.

## Versioning and releases

- Everything under `/api/v1` stays compatible: fields and routes are added,
  never removed or changed in meaning. A breaking change gets `/api/v2`, and
  `/api/v1` is kept for at least 12 months after.
- The OpenAPI description is generated by `scripts/gen-openapi.py`
  (`src-tauri/openapi.json`); a test checks that every operation's
  `x-required-scope` matches what the server enforces. Generate clients for
  other languages from it, e.g.
  `npx @openapitools/openapi-generator-cli generate -i https://HOST/api/v1/agent/openapi.json -g go -o memoryx-go`.
- SDK releases: tag `sdk-vX.Y.Z` (both package versions must match);
  `.github/workflows/release-sdks.yml` tests, builds and publishes to PyPI and
  npm with trusted publishing. One-time setup is in that file.

## Still open

- Organisation-wide webhooks see `org` memories only, not team memories.
- Usage is counted per key and day, not per end user.
