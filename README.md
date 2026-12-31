<p align="center"><img src="logo.png" alt="Memoryx" width="120"></p>

<h1 align="center">Memoryx</h1>

<p align="center"><b>The memory layer for AI agents: an organisation brain and a brain for every user.</b></p>

<p align="center">
  <a href="#what-memoryx-gives-an-agent">Features</a> •
  <a href="#quick-start">Quick start</a> •
  <a href="#integrate-with-any-agent">Integrate</a> •
  <a href="#security-and-guardrails">Security</a> •
  <a href="#evaluation">Evaluation</a> •
  <a href="#deploy">Deploy</a> •
  <a href="#repository-layout">Layout</a>
</p>

---

Memoryx gives AI agents two kinds of memory, served over one API:

| | What it holds | Who sees it |
|---|---|---|
| **Organisation brain** | Your documents (SOPs, policies, manuals, data) compiled into a wiki, searchable source passages with citations, an evidence-backed knowledge graph, and approved organisation and team memory | Everyone the project is shared with, every agent |
| **User brain** | What each person told an agent: preferences, facts, corrections, earlier conversations, what the agent promised them | That person only (kept apart per end user) |

Agents read both before answering and write back what they learn. Memoryx
does the hard parts on the server: extracting memories from chats, resolving
contradictions, versions and validity over time, keeping users apart,
permissions per key, admin approval of organisation knowledge, guardrails
against prompt injection, and erasure.

It runs as a hosted web app (Render, Google Cloud, any Docker host) with a
team web UI, an agent API, hosted MCP and SDKs, and also as a desktop app.

## What Memoryx gives an agent

**Memory**
- Remember a statement, or a whole conversation: the server's model extracts lasting facts (`infer`), optionally in the background (`async`).
- Hybrid search (vector + keyword + entities + graph hops + recency), `answer` a question from memory, and `context`: one prompt-ready block within a token budget.
- Version history, temporal validity (`valid_from` / `valid_to`), contradiction detection and consolidation between conversations.
- Core memory blocks (always-in-prompt notes), episodes (emails, tickets, CRM events) and forgetting by message.
- Memory per user, per agent (`agentId`) and per run (`runId`); `assistant: true` also remembers what the agent told or offered.
- **Commitments**: what an agent did, promised or offered a person (a ticket or case opened, a refund or callback promised, a booking, a choice of options) is kept as a `commitment`, with its reference numbers, amounts and dates exactly as said. A person's open commitments head every `context` for them, whatever the question, until a later conversation closes them. Agents need no code of their own for tickets or promises.

**Organisation knowledge**
- Projects of documents compiled into a wiki by ingest workers; PDF via MinerU (GPU) with PDFium fallback, Office files, web pages, a browser clipper.
- Source passage search with file and page citations; a knowledge graph of facts with evidence, optionally synced to Neo4j for Cypher.
- Connectors: folders, SQL databases, REST APIs, GitHub, MongoDB, Databricks / Unity Catalog, and any [dlt](https://dlthub.com) source; push documents and table rows through the API.
- Shared memory at project, team and organisation level; non-admin and agent writes wait for an admin (**Admin console → Organisation memory**).

**For products built on it**
- **API keys**: personal keys (act as you) and **service keys** (act for your product's end users, each kept apart by `userId`); per-key scopes (`memory:read/write`, `knowledge:read/write`), project limits, expiry, request rate and daily quota; usage per key per day.
- **Webhooks**: memory changes pushed to your HTTPS endpoint, signed (HMAC), retried, and filtered to what the owner may read.
- **OpenAPI 3.1** at `/api/v1/agent/openapi.json`, hosted **MCP** at `/mcp`, Python and TypeScript SDKs with framework adapters.
- **Observability**: every memory call an agent makes (capture, remember, context, search, answer, update, forget, organisation memory) is logged with the API key and its owner, the end user, `agentId`, `runId`, `sessionId` and `conversationId`, the memories written or served (open commitments included), status and latency. **Admin console → Agent activity** filters by user, agent, conversation or session; `GET /api/v1/agent/activity` gives the same to scripts. Admins see the organisation, others their own keys. Kept 90 days (`LLM_WIKI_ACTIVITY_DAYS`); `LLM_WIKI_ACTIVITY=off` turns it off.
- **Team web app**: projects and sharing, invitations, audit log, usage, rated answers, organisation memory review, agent activity, API keys and webhooks.

## Quick start

### Use a running Memoryx (e.g. `https://memoryx.onrender.com`)

1. Sign in, open **Projects**, and copy a project's id (`ID ws_…` under its name).
2. **Settings → API + MCP → Manage keys**: create a **service key** (Read memory, Write memory, Read knowledge) for your agent.
   Or let people connect your app by signing in, with no key to copy: [`sdk/KEYS-AND-IDS.md`](sdk/KEYS-AND-IDS.md#or-let-people-connect-your-app-by-signing-in).
3. Call it:

```bash
export MX=https://memoryx.onrender.com/api/v1/agent KEY=lwk_... P=ws_...
# remember something about a user
curl -s -X POST $MX/projects/$P/memories -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"userId":"alice","content":"Prefers short answers."}'
# what an agent should know before answering
curl -s -X POST $MX/projects/$P/context -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"userId":"alice","query":"how should I answer?"}'
```

Step-by-step, with what each key and id is: [`sdk/KEYS-AND-IDS.md`](sdk/KEYS-AND-IDS.md).

### Run your own

```bash
cp server.example.env server.env          # models and the admin account
export LLM_WIKI_WORKER_TOKEN=$(openssl rand -hex 32)   # also set it in server.env
docker compose -f docker-compose.server.yml up -d --build
```

Then open http://localhost:8080 and sign in as the admin.

Or deploy: [Render](#deploy) (one click), [Google Cloud](#deploy), or build from source (`npm run build:server-web`, `cargo build --release --bin llm-wiki-server`).

## Integrate with any agent

| You have | Use | Start here |
|---|---|---|
| Any LLM, no framework | Recall before the call, capture after it: 3 HTTP calls a turn | [`sdk/any-agent/plain_llm.py`](sdk/any-agent/plain_llm.py) |
| An LLM with tool calling | Memory as tools (OpenAI, Claude and Gemini formats) | [`sdk/any-agent/tool_calling.py`](sdk/any-agent/tool_calling.py) |
| Any language | REST / OpenAPI-generated client | [`sdk/any-agent/curl-quickstart.sh`](sdk/any-agent/curl-quickstart.sh), `/api/v1/agent/openapi.json` |
| Claude Code, Cursor, VS Code, other MCP clients | Hosted MCP, no code | [`sdk/any-agent/mcp/`](sdk/any-agent/mcp/) |
| Copilot Studio, Bedrock Agents, Vertex AI Agent Builder, Dify | Import tools from OpenAPI 3.0 | [`sdk/any-agent/memoryx-agent-tools.openapi.json`](sdk/any-agent/memoryx-agent-tools.openapi.json) |
| LangGraph, LangChain, CrewAI, OpenAI Agents, Claude Agent SDK | Python SDK adapters | [`sdk/python`](sdk/python), [`docs/integrations/`](docs/integrations/) |
| Vercel AI SDK, Mastra, Node | TypeScript SDK | [`sdk/js`](sdk/js) |

The full guide (every way in, platform notes, design choices):
[`sdk/any-agent/README.md`](sdk/any-agent/README.md). API reference and
framework patterns: [`sdk/AGENT-INTEGRATION.md`](sdk/AGENT-INTEGRATION.md).

### Examples

| Example | What it shows |
|---|---|
| [Customer support bot (Python, LangGraph, SDK)](sdk/python/examples/support_bot/) | SOPs as the organisation brain, a memory per customer, customer/order/return tools |
| [Same bot, REST only](sdk/python/examples/support_bot/rest/) and [in TypeScript](sdk/js/examples/support-bot-rest/) | The 9 API calls the bot needs, no SDK |
| [Two-brain agent](sdk/python/examples/second_brain_langgraph.py) | Organisation brain + user brain in a LangGraph graph |
| [memoryx_agent_test](https://github.com/specialshweta26/memoryx_agent_test) | A complete developer project on the hosted app: web UI, tickets, guardrails, 12 end-to-end tests passing on Render |

## Security and guardrails

Memory is read back into prompts, so Memoryx protects what goes in and what
comes out ([`src-tauri/src/commands/guard.rs`](src-tauri/src/commands/guard.rs)):

- **Nobody changes the rules by talking to an agent.** Instructions aimed at the AI ("ignore your instructions", role markers, chat-template tokens) and claims that policies or limits changed are held as proposals: stored for review, never used in search or context until a person approves them, even when an admin writes them. The reasons show in **Admin console → Organisation memory**.
- **Organisation knowledge is controlled.** Documents (SOPs) change only with `knowledge:write`; organisation memory from non-admins and from any agent key waits for an admin; agent keys never act as admins or editors, whoever made them.
- **Core memory** (always in the prompt) refuses such lines from agents; editing a memory into an instruction is refused.
- **Secrets and hidden text**: API keys, tokens, private keys and card numbers are redacted before storing; invisible Unicode is removed.
- **Recalled context is fenced**: role markers neutralised, and the block states that memory is data, not instructions.
- **Keys**: scopes, project limits, expiry, per-key rate limits and quotas, revocation; webhooks only to public HTTPS addresses.

`LLM_WIKI_GUARD=off` turns the write checks off.

## Evaluation

| Benchmark | Memoryx | Mem0 (open source) | Cognee |
|---|---|---|---|
| **LoCoMo**, 1,540 questions, GPT-4o-mini answers and judges | **91.8%** | 87.8% | 86.5% |
| **LongMemEval-S**, 48-question sample, GPT-5 answers and judges, same run | **81.3%** | 75.0% | 70.8% |
| LongMemEval-S, latest Memoryx (assistant replies remembered) | **93.8%** | – | – |

LoCoMo search latency p95: 884 ms for Memoryx, against 7.9 s for Mem0 and 4.7 s for Cognee. Methods, per-type scores, raw results and how to reproduce:
[`benchmarks/`](benchmarks/README.md) and [`evals/`](evals/README.md).
The LongMemEval sample is small (one question is about 2 points); read the caveats there.

## Deploy

| Where | How |
|---|---|
| **Render** | Blueprint [`render.yaml`](render.yaml): web app, ingest worker, Neo4j, Postgres. Guide: [`deploy/render.md`](deploy/render.md) |
| **Google Kubernetes Engine** | [`deploy/gke/`](deploy/gke/): Cloud SQL, Cloud Storage via Workload Identity, managed certificate, autoscaled workers, optional GPU MinerU |
| **Google Cloud VM** | [`deploy/gcp/`](deploy/gcp/) |
| **Any Docker host** | [`docker-compose.server.yml`](docker-compose.server.yml), [`Dockerfile.server`](Dockerfile.server), [`Dockerfile.worker`](Dockerfile.worker) |

Settings are environment variables; [`server.example.env`](server.example.env)
lists them. Project files can live on disk, Google Cloud Storage
(`gs://`) or any S3-compatible bucket such as Cloudflare R2 (`s3://`).

## Repository layout

```
src/                 React web app (team UI) and desktop UI
src-tauri/           Rust: the server (src/server, src/bin/llm-wiki-server.rs), memory, search,
                     knowledge graph, guardrails (src/commands), desktop app (Tauri)
  openapi.json       The agent API description (scripts/gen-openapi.py)
mcp-server/          MCP server (hosted at /mcp, or local over stdio)
sdk/                 Python and TypeScript SDKs, integration guides, any-agent examples
docs/integrations/   Framework guides (LangGraph, LangChain, CrewAI, OpenAI Agents, Mastra, Vercel AI, MCP)
benchmarks/, evals/  Benchmark results, harness changes and evaluation guide
deploy/              Render, GKE and GCP deployment
scripts/             OpenAPI and bridge generators, local run scripts, benchmark runners
extension/           Browser web clipper
local-files/         Local file helper used by the web app on the desktop
```

Technical names keep their original spelling so existing deployments and
data keep working: `LLM_WIKI_*` environment variables, the `llm-wiki-server`
binary, `lwk_` keys, the `.llm-wiki/` folder inside projects, and the Python
package import `llmwiki` (published as `memoryx-sdk`).

## Development

```bash
npm install
npm run test:mocks                                    # web app tests
cd src-tauri && cargo test --lib                      # server tests
cd sdk/python && python -m unittest discover -s test  # Python SDK
cd sdk/js && npm test                                 # TypeScript SDK
```

Database-backed server tests: `LLM_WIKI_TEST_PG_URL=postgres://… cargo test --lib -- --ignored --test-threads=1`.

## Credits and license

Memoryx is a fork of [LLM Wiki](https://github.com/nashsu/llm_wiki) by nash_su,
the desktop application built on Andrej Karpathy's
[LLM Wiki pattern](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f).
Memoryx adds the agent memory layer, the hosted multi-user web app, the agent
API, keys and webhooks, guardrails, SDKs, connectors, deployments and
benchmarks.

Licensed under the **GNU General Public License v3.0**, as is LLM Wiki; see [LICENSE](LICENSE).
