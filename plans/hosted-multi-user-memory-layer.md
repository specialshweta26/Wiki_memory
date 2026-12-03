# Hosted multi-user Agilitas-Mind and a memory layer for agents

Status: plan, nothing built. Date: 2026-11-30.

## 1. Recommendation in short

- Turn Agilitas-Mind into a hosted server that many users share. Each organization gets
  **shared knowledge bases** (company policies, product docs), and each user gets a
  **personal knowledge base**. Every question searches both, and each answer says
  which one a passage came from.
- Sell the same backend as a **memory layer for agents**. Its API has the same
  shape as mem0's (add / search / list / update / delete / history), so mem0 users
  can switch easily. Unlike mem0, every memory and fact is cited to a source
  document, page and version.
- Build it on what this repo already has: Postgres + pgvector, hybrid search, the
  evidence knowledge graph with dated facts, and document history. Don't embed
  mem0 itself. Reuse its good ideas instead (§2.4).

## 2. What mem0 is (github.com/mem0ai/mem0, checked 2026-11-30)

### 2.1 Product and licence
- An open-source memory layer for AI agents under **Apache-2.0**: a Python SDK
  (`mem0ai`), a TypeScript SDK, two CLIs, a self-hosted FastAPI server, and a
  paid managed platform.
- **Open core.** The README says its benchmark scores (LoCoMo 92.5, about 7K
  tokens and 0.88 s p50 per query) come from the managed platform, "which includes
  proprietary optimizations not available in the open-source SDK".
- **Distribution is its moat.** It ships ready-made plugins for Claude Code,
  Codex, Cursor, OpenCode, Vercel AI SDK, Strands, n8n, Zapier and other tools.

### 2.2 How it works
- **Scopes.** Every memory belongs to a `user_id`, `agent_id` or `run_id`, and
  search filters on those ids. There's no organization, shared-library or ACL
  concept in the open-source SDK.
- **Writing (v3, "additive").** One LLM call reads the new messages, a running
  summary of the user's profile, and the memories most similar to them, then
  writes memories with ADD only. Two details are worth copying:
  - It replaces memory UUIDs with small integers in the prompt, so the model
    can't invent ids.
  - It embeds the extracted memories in one batch.
- **Reading.** It runs semantic, BM25 keyword and entity-match scoring in
  parallel and fuses the scores, with an optional reranker and a score
  threshold. Expired memories are hidden.
- **Storage.** It plugs into about 25 vector stores (pgvector, Qdrant, Pinecone
  and more), and keeps a history table for each memory. The open-source core no
  longer includes a graph store.
- **Self-hosted server.** FastAPI with JWT login, hashed API keys (`m0sk_…`),
  rate limits, a request log, and Docker (FastAPI + pgvector). Its routes:
  `POST /memories`, `GET /memories`, `GET/PUT/DELETE /memories/{id}`,
  `GET /memories/{id}/history`, `POST /search`, `DELETE /memories`, `/reset`,
  `/configure`.

### 2.3 Where mem0 is weak, and where we're strong

| Need | mem0 (OSS) | Agilitas-Mind today |
|---|---|---|
| Remember what a user said in chat | Strong | Not built (plans/agent-memory.md) |
| Answer from long documents (policies, books) | Not designed for it | Strong: passage index, page citations, figures |
| Knowing which version of a fact is current | Memory history only | Document versions, SCD2 section history, dated facts |
| Show where a fact came from | The text of the memory | Quote + document + page + chunk |
| Org-wide shared knowledge plus personal knowledge | No | Columns `tenant_id`/`acl` exist but aren't used |
| Hosted multi-user | Paid platform | Not yet (this plan) |

**Positioning:** "Memory that cites its sources." Agents remember the user and
also know the organization's current, versioned knowledge, with an evidence
trail an auditor can follow. That's the enterprise gap mem0's open-source
version leaves open.

### 2.4 Ideas to borrow
- One additive extraction call per turn, plus a running profile summary for
  each user and agent.
- Map ids to small integers in prompts.
- Use matches on entity names to boost results. We already have
  `link_entities`, so this is just another RRF input.
- An expiry date on memories (`expiration_date`).
- A per-user setting for custom extraction instructions.
- Use mem0's open benchmark harness (`mem0ai/memory-benchmarks`, LoCoMo) to
  publish comparable scores.

## 3. Target architecture

```
Browser (React app, web mode) ──┐
Agents: MCP / REST / SDKs ──────┼──► API server (Rust, axum) ──► Postgres + pgvector
Claude Code / Desktop (MCP) ────┘        │                       (row-level security)
                                         ├──► Job workers (ingest, index, graph, figures)
                                         └──► Object storage (GCS/S3): raw files, figures, wiki pages
```

### 3.1 Tenancy model
- `organizations` → `workspaces` (kind `shared` | `personal`) → documents, wiki
  pages, chunks, facts and memories.
- `users`, and `memberships` (user, workspace, role `owner|editor|viewer`).
  Each new user gets a personal workspace automatically.
- `api_keys`: hashed, with a prefix, and scoped to an org, user or agent and to a
  set of workspaces.
- Every table gets `org_id` and `workspace_id`. They replace today's
  project-path key (`project_key`) and the unused `tenant_id`/`acl` columns.
- **Postgres row-level security** enforces isolation. Each request runs
  `SET app.org_id / app.workspace_ids`, so a missing `WHERE` clause can't leak
  data between tenants.

### 3.2 Retrieval across scopes
- A question searches the user's personal workspace plus every shared
  workspace they can read, in one SQL query filtered by `workspace_id = ANY(…)`.
  The vector, keyword and graph legs and RRF stay the same.
- Every reference carries its scope, shown as "Company · Returns Policy v2 p. 3"
  or "Personal · my notes".
- **Conflict rule:** for facts about the organization, the current version in a
  shared workspace is authoritative. Personal notes are shown as the user's own
  notes and never override shared facts.
- Agent memories (§4) are a fourth input to the fusion, filtered by
  user and agent.

### 3.3 Backend changes
1. **Split the Rust crate** into:
   - `core`: commands, agent, indexing and graph, with no Tauri dependency;
   - `desktop`: the current Tauri app;
   - `server`: a new axum binary.

   `AppHandle` appears in 13 files. Put it behind a small `Host` trait (events,
   paths, config).
2. **Move the wiki-building pipeline to the server.** Today `src/lib/ingest.ts`
   (≈5.6k lines of TypeScript, including lint) runs in the browser and calls the
   LLM from there. That doesn't work for many users: API keys would sit in
   browsers, and work stops when a tab closes.

   Step 1 runs the same TypeScript in a Node worker with server shims, which is
   quickest. A later step ports the hot paths to Rust.
3. **Job queue** in Postgres (`SELECT … FOR UPDATE SKIP LOCKED`) for ingest,
   indexing, graph building and figures. Jobs report progress over Server-Sent
   Events.
4. **Files** go to object storage (`LLM_WIKI_STORAGE=gs://…` or `local:/path`
   on the server). Local folder sync stays a desktop-only feature.
5. **LLM and embedding settings per organization.** Keys are encrypted at rest
   and never sent to the browser. Usage is metered per org and per user (tokens,
   embeddings, storage).
6. **Wiki page edits by several users:** an optimistic version check on save,
   and page history using the same SCD2 pattern as the source chunks.

### 3.4 Web app
- Keep the React app and its web build (`npm run dev:web`). Replace the bridge
  (`/api/v1/bridge` and `web_bridge.rs`) with the authenticated REST API.
- Add a sign-in screen, a workspace switcher (Personal / each shared workspace),
  sharing settings, and an org admin page (members, keys, usage).
- Hide desktop-only features in web mode:
  - Claude and Codex CLI spawning
  - the clip server
  - the local file watcher
  - the project-folder opener

### 3.5 Security and compliance
- **Sign-in:** OIDC (Google, Microsoft) plus email. SAML SSO comes in the
  enterprise phase.
- **Rate limits** per API key, and an **audit log** of reads and writes per org.
- **Right to erasure:** deleting a user removes their personal workspace,
  memories and facts. True deletes are already in place for sources.
- `hub/memory.mjs` (the Agilitas hub prototype) seeds users with hard-coded
  passwords. Replace it with the real sign-in before anything goes live, and
  fold the hub into this server rather than running two auth systems.

## 4. The memory layer as a product

### 4.1 API (mem0-compatible shape, plus evidence)

| Method | Path | Notes |
|---|---|---|
| POST | `/v1/memories` | messages + `user_id`/`agent_id`/`run_id` + `workspace_id`; `infer` on or off |
| POST | `/v1/search` | query + filters → memories **and** knowledge passages, fused |
| GET | `/v1/memories` | list with filters, pagination |
| GET/PUT/DELETE | `/v1/memories/{id}` | |
| GET | `/v1/memories/{id}/history` | bi-temporal: valid and recorded times |
| POST | `/v1/knowledge/documents` | upload a document into a workspace (runs the ingest job) |
| POST | `/v1/answer` | the existing agent: an answer with citations |
| GET | `/v1/facts`, `/v1/graph` | evidence knowledge graph |

### 4.2 Memory model
- Memories live in the same `facts` and `evidence` tables as document facts.
  The source is either `conversation` (a message id) or `document` (a chunk).
  That gives conversation memory the bi-temporal validity and supersede logic
  for free.
- Types: `profile` (preferences, role), `episodic` (what happened in a
  session), `procedural` (how this agent should work) and `semantic` (facts).
- Writing: one additive extraction call per turn. It sees the profile summary
  and the most similar existing memories, using integer ids. A
  contradiction closes the old memory's `valid_to` instead of deleting it.

### 4.3 Distribution
- Make the MCP server (`mcp-server/`) multi-tenant: it takes an API key and
  supports hosted Streamable HTTP as well as stdio.
- Thin TypeScript and Python SDKs.
- Plugins for Claude Code, Cursor and the Vercel AI SDK first, since those are
  the channels mem0 has proven.

### 4.4 Pricing levers (for discussion)
- Free: personal workspace, limited documents and memories.
- Team: shared workspaces, priced per seat.
- Enterprise: SSO, audit log, a dedicated database or a VPC deployment,
  evidence export.
- Usage-based price per 1k memory operations for API-only customers.

## 5. Phases

| Phase | Scope | Rough size |
|---|---|---|
| 0 | Commit or park Cursor's uncommitted bridge work (`web_bridge.rs`, `api_server.rs`, `lib.rs`, the shims) | 0.5 day |
| 1 | Split the crate; axum server; auth; orgs, workspaces and memberships; RLS; object storage; web app on REST; chat and search over personal + shared | 2–3 weeks |
| 2 | Server-side ingest worker and job queue; per-org LLM keys; usage metering; Docker compose | 2 weeks |
| 3 | Memory API v1, extraction, profile summaries, multi-tenant MCP, TS and Python SDKs; LoCoMo evaluation | 2 weeks |
| 4 | Enterprise: SSO, audit log, admin console, billing, data export and erasure tools | 2–3 weeks |

**Phase 1 is done when:**
- Two users in one org each see their own personal workspace and the shared
  workspace.
- A question cites passages from both, labelled by scope.
- One user can't reach another user's personal data, through the UI or the API.
  Tests check this against RLS.

## 6. Decisions needed
1. **Server language.** Recommended: Rust/axum, which reuses all the retrieval
   code. The alternative is Node, for which a hub already exists.
2. **Cloud.** GCS is already scaffolded, which suggests Google Cloud (Cloud Run
   + Cloud SQL with pgvector).
3. **Ingest pipeline.** Recommended: keep the TypeScript ingest in a Node worker
   for phase 2, rather than porting it to Rust right away.
4. **Agilitas hub.** Fold it into this server, or keep it as a separate product?
5. **Brand and API compatibility.** How closely should the memory API mirror
   mem0's request and response fields?
