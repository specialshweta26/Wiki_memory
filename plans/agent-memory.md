# Agent memory

## Problem

Every chat starts from zero. The agent forgets corrections ("Pulakesin I is
the founder, not Pulakesin II"), stated preferences ("answer with page
numbers", "explain like I'm a BA student"), and project context ("this
project is for my BA History exam"). The wiki stores knowledge from
*documents*; nothing stores knowledge from *conversations*.

## Goal

The agent remembers what the user tells it, with provenance and user
control, and uses it as fallible context — never as document evidence.

## Principles

1. **User-owned.** Users can see, edit, delete, export and switch off every
   memory. Nothing sensitive is kept without explicit consent.
2. **Provenance on everything.** Each memory records where it came from (chat
   session, message, timestamp, quote) and whether the user said it or the
   agent inferred it.
3. **Proposed, then approved.** Only explicit "remember this" requests are
   stored immediately. Everything else is a proposal in the Review tab.
4. **Memory is not evidence.** Answers cite documents; memory shapes how to
   answer (style, focus, corrections) and is labelled as memory when used.
5. **Never overwrite silently.** Conflicts keep both versions with provenance
   until the user resolves them.

## Data model

Stored per project in `.llm-wiki/memory/memories.jsonl` (hidden from the
file API), plus global preferences in the app store. When the pgvector
source index is enabled, memories are also embedded into a
`llmwiki_memories` table for semantic retrieval.

| Field | Purpose |
| --- | --- |
| `id` | stable id |
| `content` | one atomic statement, written as a fact ("User prefers page citations") |
| `type` | `fact` · `preference` · `procedure` · `project_context` · `correction` |
| `origin` | `user_stated` · `agent_inferred` |
| `scope` | `global` (all projects) · `project` |
| `status` | `proposed` · `active` · `archived` · `rejected` |
| `source` | `{ sessionId, messageTimestamp, quote }` |
| `confidence` | 0–1; user-stated starts at 0.9, inferred at ≤ 0.6 |
| `sensitive` | personal data detected (names, contact, health, finance…) |
| `createdAt`, `lastConfirmedAt`, `expiresAt` | freshness |
| `supersedes`, `conflictsWith` | ids of related versions |

## Pipeline

1. **Capture**
   - Explicit: "remember …", "from now on …", "always/never …", and a
     **Remember** action on any chat message (next to the existing
     *Save to Wiki*).
   - Corrections: the user contradicts an answer ("no, it was …").
   - Inferred (opt-in): after a turn, a cheap trigger check runs; only when
     it fires does an LLM extraction pass produce candidates.
2. **Classify** each candidate into a type and origin; keep the quote and
   session reference. Split compound statements into atomic memories.
3. **Consent and scope.** Sensitive candidates always need confirmation.
   Global scope only for preferences the user states as general.
4. **Validate and deduplicate.** Embedding similarity ≥ 0.92 with an active
   memory → refresh `lastConfirmedAt` instead of adding. Same subject with a
   different claim → a conflict Review item showing both, with sources.
   Corrections about document facts also propose a wiki fix in Review.
5. **Store** with all fields above; append every change to
   `.llm-wiki/memory/audit.jsonl`.
6. **Retrieve** at the start of each turn: global preferences (small, always
   included) plus the top relevant active, unexpired project memories (hybrid
   keyword + vector, scope-filtered). Inject them in a separate prompt block:
   *"User memory — fallible context, not evidence; follow preferences, do not
   cite as sources."*
7. **Learn from outcomes.** Thumbs-down, edits and corrections propose
   updates; they never change active memory without approval. Track how
   often memories are used, overridden and corrected.

## User interface

**Status (2026-12-03): built.** Memory view (sidebar), Settings → Memory (learn from chats, ask before keeping
inferred memories, export, delete all), proposed memories in the Review tab (approve / edit / reject), and the
"Remembered" / "Used memory" chips in chat. Storage is Postgres (`llmwiki_memories` with a `status` column), not
JSONL. Not built: a per-message Remember button and a retention period for inferred memories.


- **Settings → Memory:** enable memory; auto-capture (explicit only / also
  inferred); retention period for inferred memories; export; delete all.
- **Memory view** (new sidebar item): list, search, filter by type/scope,
  edit, archive, delete, see source quote and jump to the chat.
- **Review tab:** proposed memories and conflicts, with approve / edit /
  reject.
- **Chat:** a "Remembered" chip when a memory was saved; a "Used memory"
  note on answers that relied on one.

## Backend and API

- Rust module `agent/memory.rs`: store, dedup, retrieval, audit.
- Agent tools: `memory.search` (read), `memory.propose` (creates a proposal;
  never writes active memory directly).
- HTTP API: `GET/POST /projects/{id}/memories`,
  `PATCH/DELETE /projects/{id}/memories/{memoryId}`, `POST …/memories/search`.
- MCP: `llm_wiki_memories` (list/search) and `llm_wiki_remember` (propose).

## Build sequence

### Phase 1 — MVP (≈ 3–4 days)

- JSONL store, data model, audit log, global + project scope.
- Explicit capture ("remember …" and the Remember button) → active
  immediately; everything else off.
- Keyword retrieval + prompt block; "Used memory" note.
- Memory view with list/edit/delete; Settings toggle; delete-all; export.
- API + MCP list/add/delete.
- Tests: store round-trip, scope filtering, retrieval relevance, prompt
  labelling, deletion really removes data.

### Phase 2 — Quality (≈ 4–5 days)

- Correction and preference detection; opt-in LLM candidate extraction.
- Proposals and conflicts in the Review tab.
- Embedding dedup and semantic retrieval (pgvector table when enabled).
- Freshness: expiry for inferred memories, re-confirmation prompts.
- Feedback-driven update proposals; corrections that propose wiki fixes.

### Phase 3 — Production hardening (≈ 4–5 days)

- Encryption at rest with a key held in the macOS Keychain.
- Retention and deletion guarantees across JSONL, pgvector and backups.
- Access control for API/MCP (separate memory scope on the token).
- Evaluation set: recall of relevant memories, stale-memory errors,
  conflict handling, privacy cases; monitoring of usage and overrides.

## Open questions

- Should global preferences sync across machines, or stay local only?
- Default for inferred capture: off (recommended) or on with Review?
- Should project memories be included when exporting a project?
