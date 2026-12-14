# Memoryx as a memory service for agents

How the hosted app (Render, GKE or any host) serves agents: what it exposes,
how agents authenticate, how to wire it into each framework, and what is
still missing for a public memory API. Based on the code at `b64899f`.

## Three ways in

| Surface | Endpoint | For |
|---|---|---|
| **REST API** | `https://HOST/api/v1/agent/...` | Any language; what the SDKs call |
| **Hosted MCP** (Streamable HTTP) | `https://HOST/mcp` | MCP clients (Claude Desktop, Claude Code, Cursor, IDE agents); no code |
| **SDKs** | `sdk/python` (`llmwiki`), `sdk/js` (`llm-wiki-client`) | Agent code, with adapters per framework |

All three authenticate with a personal API key (`Authorization: Bearer lwk_…`)
created in **Settings → API + MCP**. A key acts as its owner: it sees the
projects the owner can open, writes only where the owner is an editor or
owner, and can be revoked. Every key is limited to 20 requests a second
(bursts of 60), counted across all server instances; `/mcp` counts too.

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

Scope fields `user_id`, `agent_id` and `run_id` separate memories. On a
hosted key the server **always stores memories for the key's owner** and
ignores a caller's `user_id` (see Gaps).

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

## Gaps for a public memory API

Ordered by impact for teams building products on it:

1. **One key = one person's memory.** A hosted key always writes memories
   for its owner, so a product serving many end users cannot keep each end
   user's memory apart with one service key (only with `run_id`/`agent_id`
   conventions, or one account per end user). Needed: *service keys* that may
   act for an end user (`user_id` honoured, isolated per end user), with the
   owner's project permissions.
2. **Keys have full rights.** No read-only keys, no per-project or per-scope
   keys, no expiry. Needed: scopes (`memory:read`, `memory:write`,
   `knowledge:read`), project restriction, expiry, last-used shown.
3. **No published API contract.** No OpenAPI description; routes live in
   `server/agent_api.rs` and `api_server.rs`. Needed: an OpenAPI 3 spec
   (also gives generated clients for Java/Go/C#) and a versioning promise.
4. **SDKs are not published.** Install from Git today. Needed: PyPI
   (`llmwiki`) and npm (`llm-wiki-client`) releases.
5. **No change notifications for agents.** Browsers get live events
   (`/api/v1/events`), agents do not. Needed: webhooks (memory added,
   replaced, approved).
6. **One rate limit for everyone.** 20/s per key, server-wide setting; no
   per-customer quotas or usage metering for billing.

Already in place and worth keeping: per-key rate limits shared through
Postgres, approval flow for shared memory, version history and temporal
validity (`valid_from`/`valid_to`), right-to-erasure deletes, and hosted MCP.
