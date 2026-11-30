# Build roadmap: chunking → retrieval → memory → web app

Date: 2026-11-30. This file ties together:
- `source-index-pgvector.md`
- `agent-memory.md`
- `trainable-memory-layer.md`
- `hosted-multi-user-memory-layer.md`

Each stage ships on its own, with tests, before the next one starts.

## Stage 1: Chunking quality (`commands/source_index.rs`, `commands/chunk_clean.rs`)

| Problem (measured on the live index) | Fix |
|---|---|
| 37% of the history-book passages carry running headers and footers ("Self-Instructional Material 149", "NOTES") | `clean_pages`: drop short lines that repeat across ≥3 pages and ≥30% of pages, ignoring digits; rejoin a sentence that a page break cut in two |
| PDFs have no headings: 100% of PDF passages have an empty heading path | `promote_headings`: numbered headings (`4.4.1 Title`, `Clause 12.3 …`), `UNIT/CHAPTER/PART/ARTICLE N`, and short ALL-CAPS lines become Markdown headings. Only for text with few Markdown headings |
| Tiny passages (24–120 characters) | `merge_small_chunks`: a passage under 200 characters merges into a neighbour in the same section, or into its parent or child section |
| Wiki frontmatter is embedded as its own passage | Wiki indexing strips frontmatter; `sources:` stays as provenance |
| Re-chunking would look like an edit to every document: a new revision, all chunks archived, all facts closed, a full re-extraction of the knowledge graph | `CHUNKER_VERSION` on each document. When the version changes, passages whose text still exists (≥80% of 5-word shingles) are replaced quietly. Only real changes go to history or bump the revision. Fact evidence is moved to the new passage that holds its quote, so nothing is re-extracted |

## Stage 2: Retrieval precision (`hybrid_search`)
- **Diversity cap:** at most 3 spans per document and 2 per section before the budget fills (MMR-style), so one section can't take the whole budget.
- **Keyword precision:** prefix match only for words of 6+ characters. Matches in headings and titles weigh more.
- **Optional reranker:** a Cohere, Jina or Voyage endpoint, or any OpenAI-compatible `/rerank`, applied over the top 40 fused candidates. It's off by default, with a timeout that falls back to fused order.
- **Evaluation set:** `tests/retrieval_eval.json` (question → expected document and section). A test reports recall@10 and top-1, so later changes are judged on numbers.

## Stage 3: Agent memory (`commands/memory.rs`)
- Table `llmwiki_memories`:
  - **Scope:** `tenant_id`, `workspace`, `user_id`, `agent_id`, `run_id`.
  - **Content:** `kind` (profile | episodic | procedural | semantic) and the memory `text`.
  - **Search:** an embedding and a tsvector.
  - **Validity:** `valid_from`, `valid_to`, `expires_at`.
  - **Source:** `source` (conversation | document) and `evidence` (message id or chunk hash).

  A history table follows the same SCD2 pattern as the source passages.
- **Write path:** one additive LLM extraction per turn. It sees the most similar memories using integer ids, and returns ADD, or REPLACES a memory, which closes its `valid_to` instead of deleting it.
- **Read path:** vector + keyword + RRF, filtered by scope and validity. Memories are a fourth input to `hybrid_search` when a `user_id` is given.
- **API** (mem0-compatible shape):
  - `POST /api/v1/memories`
  - `POST /api/v1/memories/search`
  - `GET /api/v1/memories`
  - `GET/PUT/DELETE /api/v1/memories/{id}`
  - `GET /api/v1/memories/{id}/history`
- **MCP tools:** `llm_wiki_memory_add`, `llm_wiki_memory_search`, `llm_wiki_memory_list`, `llm_wiki_memory_delete`.

## Stage 4: Hosted multi-user web app
See `hosted-multi-user-memory-layer.md` §3. Build order:
1. Schema for `orgs`, `users`, `workspaces` (shared | personal), `memberships` and `api_keys` (hashed), plus row-level security policies.
2. Sign-in (password + OIDC), sessions, and scoped API keys on the HTTP API. The web bridge accepts only authenticated calls when hosted.
3. Split the crate into core / desktop / server, and add an axum `llm-wiki-server` binary.
4. Server-side ingest worker and job queue; object storage.
5. Web UI: sign-in, workspace switcher, sharing, admin.

## Order of work and checks
For each stage: unit tests, then the Postgres integration tests, then a live check against the running app. The chunking stage needs a one-off re-index, which the chunker-version mode makes safe for history and the knowledge graph.

## Status (2026-11-30)

| Stage | Built | Not yet |
|---|---|---|
| 1 Chunking | `chunk_clean.rs`: frontmatter strip, running headers and footers removed, page-break sentences rejoined, PDF headings (numbered, UNIT/CHAPTER, ALL-CAPS, wrapped titles; contents lines skipped), small-passage merge within a section. `CHUNKER_VERSION` = 3 with a quiet re-chunk: no new revision, no history rows, knowledge-graph evidence moved by quote, no re-extraction | Contextual passage headers; parent–child sections |
| 2 Retrieval | Short words match whole words only; score-aware diversity (4 spans per document before others, unless the others are much weaker); optional reranker (Cohere, Jina, Voyage or custom; Settings → Embeddings); eval set `evals/tutor-retrieval.json` with `scripts/retrieval-eval.mjs` (live API) and `retrieval_eval_on_project_copy` (copy of a project, real embeddings) | BM25 (`pg_search`), language-aware full text, multi-query, 1,024-dimension migration |
| 3 Memory | `memory.rs`: Postgres memories with user/agent/run scopes, kinds, expiry, duplicate refresh, LLM extraction (ADD / REPLACE with integer ids), history with erasure on delete. Chat stores "remember …" / "from now on …" and puts relevant memories and every preference in the prompt, labelled as not evidence. API `projects/{id}/memories…`, MCP `llm_wiki_memory`, Settings → Embeddings → Memory panel | Review-tab proposals for inferred memories; automatic extraction after each chat turn |
| 4 Multi-user | `tenancy.rs`: orgs, users, shared and personal workspaces (each a project folder), memberships, hashed `lwk_` API keys with revoke, user deletion with personal data. API: `lwk_` keys reach `GET /me`, `POST /search` (personal + shared, labelled by scope), `POST /workspaces/{id}/sources/search`, and `/memories…` scoped to the caller. Admin routes `admin/…` need the app token | Sign-in (password/OIDC) and the web UI on top of it; crate split into a headless server; server-side ingest worker; tenant chat; MCP over tenant keys; row-level security |

Retrieval eval, Tutor project, 14 questions:
- Old pipeline (live app): recall@1 0.57, recall@5 0.86, MRR 0.673.
- New pipeline (project copy, no knowledge-graph leg): recall@1 0.64, recall@5 0.93, MRR 0.764.

Security note: `/api/v1/bridge` (web mode) runs app commands without a token. Before anything is hosted it must require a signed-in session.
