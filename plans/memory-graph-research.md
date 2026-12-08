# Memory with a knowledge graph: research and the design to build (2026-12-05)

Question: Mem0, Zep and Cognee advertise a knowledge graph built over long-term memory. How do they do it,
does it help, and what is the best memory service to offer developers as **user chat memory** and **organisation
memory**? This builds on [memory-and-learning.md](memory-and-learning.md) (what is built and measured),
[hosted-multi-user-memory-layer.md](hosted-multi-user-memory-layer.md) (the product and API) and
[trainable-memory-layer.md](trainable-memory-layer.md) (the four-layer graph).

## 1. How the main systems build memory

| System | Write path | Graph | Time | Scopes | Retrieval |
|---|---|---|---|---|---|
| **Mem0** | Model extracts facts per message batch, compares with similar memories, then ADD / UPDATE / DELETE / NOOP | Mem0g extracts entities and relation triples. **Removed from the open-source SDK in v3**; graph memory is now a paid Platform feature; OSS keeps entity linking for ranking | Updates overwrite; history log | user, agent, run | Vector, plus entity boost |
| **Zep / Graphiti** | Every input is an **episode** (message, text or JSON), kept raw; entities and fact edges extracted from it, with entity resolution | Core of the product: entity nodes, fact edges, **community** nodes (clusters with summaries) | **Bi-temporal**: when a fact was true and when it was recorded; contradicted facts are invalidated, not deleted | A graph per user, plus **group graphs** for shared (organisation) knowledge, retrieved separately | Semantic + BM25 + graph traversal, then rerank; a ready-made context string |
| **Cognee** | Pipeline: add → cognify (classify, chunk, extract graph, summarise) → memify/improve (enrich, feedback); newer API remember / recall / forget / improve | Graph plus vectors; optional OWL ontology grounding; can run entirely on Postgres | Limited | Datasets | Graph completion, hybrid completion |
| **Letta (MemGPT)** | The agent edits its own **memory blocks** in context; **sleep-time agents** consolidate in the background; git-backed memory filesystem | None by default | Versions of blocks | Agent, shared blocks | The agent's own tool calls |

## 2. Does the graph help memory? What the evidence says

- **Mem0's own paper:** the graph variant adds about 2% overall on LoCoMo over plain Mem0. Mem0 then dropped the
  graph from its open-source SDK.
- **Letta:** a plain agent reading the conversation from a file scored 74.0% on LoCoMo against 68.5% for Mem0's
  graph variant (vendor figure, not reproduced).
- **Critiques (ACL 2026):** entity-centric graphs have narrow entity classes, and consolidation can overwrite the
  details that time questions need.
- **Our own LoCoMo runs** (all ten conversations, same models and judge for both systems):
  - Agilitas-Mind scored 0.82 and Cognee's hybrid mode 0.80.
  - The biggest single gain came from **keeping the raw messages and searching them next to memories**
    (0.571 → 0.785), not from structure.
  - Our weakest category is multi-hop (0.61).
- **Published scores aren't comparable.** Vendor scores (Mem0 92.5, Zep 75–95, Cognee 0.91) use their own judges
  and settings and don't agree with independent reruns. Only same-setup comparisons count.

**Conclusion.** For recalling one fact from a chat, a graph adds little: raw episodes plus extracted memories plus
hybrid search do most of the work. A graph earns its place where memory alone fails:

1. **Multi-hop:** "who manages the person who approved this order" means following links.
2. **Change over time:** "what was true in March, what changed". This needs bi-temporal facts that are
   invalidated, not overwritten.
3. **Aggregation over entities:** everything known about a customer, across chats, documents and database rows.
4. **Organisation memory:** shared, permissioned, deduplicated knowledge that many users and agents read and
   write. A per-user vector store can't do this.
5. **Provenance and erasure:** every fact points at its episode or passage, so it can be cited, reviewed and
   deleted.

So the best design is **not "graph instead of memory"**. It is one store with three layers and one retrieval:
raw episodes, extracted memories, and a graph that links both to the organisation's entities.

## 3. Where Agilitas-Mind stands

Already built:
- **Episodes:** raw messages kept word for word with speaker and date (`commands/conversation.rs`).
- **Memories:** Mem0-shaped extraction that only adds or replaces, history, event time vs stored time, replaced
  memories still searchable, recency, trust, profiles, async adds, expiry, reranker (`commands/memory.rs`).
- **Graph:** an evidence graph from documents, database rows and chats. Facts are dated and contradictions are
  kept. Facts learned from chats are private to their author (`acl`), and a document stating the same fact makes
  it shared.
- **Developer surface:** a Mem0-compatible REST API, an MCP memory tool, and Python and JS SDKs.

Gaps, in order of value:

| # | Gap | Effect |
|---|---|---|
| G1 | Memories carry **entity names**, not graph entity ids. Memory search and graph search are separate | Multi-hop (0.61) can't follow links; "everything about Acme" misses memories |
| G2 | Chat facts reach the graph **only if the project already has a document graph** | A pure chat-memory customer (no documents) gets no graph at all |
| G3 | **No organisation or team scope**: memories are per user, agent or run; sharing happens only when a document states the same fact | No org memory a team of agents can read and write with permissions |
| G4 | **No consolidation job**: no entity summaries, communities or decay over memories; profiles are rebuilt only on read | Long histories grow noisy; global questions ("what does the team know about X") are slow |
| G5 | **No one-call context** for agent frameworks | Every framework integration rebuilds the same context-packing code |
| G6 | **Latency**: memory search 0.7–0.9 s, answer 3.2 s (Cognee 2.3 s) | Too slow to run on every agent turn |
| G7 | **LongMemEval and BEAM not run**, and no benchmark for org memory (multiple users, permissions) | Claims can't be backed for the org use case |

## 4. The design to build

### 4.1 One model

```
 Scope        org ─ team ─ user ─ agent ─ run              (each item has an owner scope and an acl)
 Episodes     message / document passage / record row / tool result   (raw, immutable, dated)
 Memories     short statements extracted from episodes (kind: fact, preference, procedure, event, correction)
 Graph        entity ──fact (valid_from..invalid_at, recorded_at)──▶ entity | value
 Links        memory ─about→ entity      fact ─evidence→ episode      memory ─from→ episode
```

- **G1:** at extraction time, every memory is resolved to graph entity ids, using the resolver that records and
  documents already use. Name-only entities become memory-only entities, so this works with no document graph
  (fixes G2).
- **Changed facts:** a memory that replaces another closes the matching graph fact (`invalid_at`), and the
  reverse. One timeline, not two.

### 4.2 Scopes and organisation memory (G3)

- **Two new scopes, `org` and `team`,** next to user, agent and run. Reads take the union of the caller's scopes
  and are filtered by `acl`. Writes go to the caller's own scope unless it asks for a shared one and is allowed.
- **Promotion instead of copying.** A personal memory or fact becomes team or org knowledge when one of these
  happens:
  1. an admin approves it (the existing proposals and approval flow);
  2. a document or record states it (already true for graph facts);
  3. N different users state it independently.
  Each promotion is recorded in its history.
- **Conflicts across scopes stay visible.** "Alice says the launch is in May, the plan document says June" is
  shown as a conflict with both sources, never silently merged.

### 4.3 Retrieval: one call, three layers

`POST /v1/context {query, scopes, maxTokens}` returns a ready-to-paste context block plus structured items (G5):

1. **Entities:** link the entities the query names.
2. **Graph expansion:** one to two hops over current facts, filtered by `acl` and time ("as of" supported).
3. **Memories and episodes:** vector, keyword and entity matches, ranked together.
4. **Merge and rerank,** then pack to the token budget. Profile first, then facts with citations, then memories,
   then raw message snippets.
5. **No model call on the read path.** Model calls happen only on writes and in background jobs. Target p95 is
   under 300 ms (G6). The existing `answer` endpoint stays for callers who want an answer, not context.

### 4.4 Background consolidation (G4), in the style of Letta's sleep-time agents

Runs per scope on the worker queue, cheap jobs first:
- Deduplicate entities and memories (reversible merges).
- Refresh entity summaries and the user and org profiles.
- Build communities with summaries, for "what do we know about…" questions.
- Expire memories by kind, and decay rankings.
- Report contradictions to the review queue.

### 4.5 Developer surface

- **Write calls:** REST `/v1/memories` (Mem0-compatible), `/v1/episodes` (raw events, any type, like Zep's
  episodes) and `/v1/records` (database rows).
- **Read calls:** `/v1/context`, `/v1/search`, `/v1/answer` and `/v1/graph`.
- **SDKs and MCP:** the same calls in the Python and JS SDKs and the MCP server, which goes multi-tenant with
  hosted HTTP.
- **Thin framework adapters,** each one a memory class calling `context` and `add`: LangGraph store and
  checkpointer, OpenAI Agents SDK session, CrewAI memory, Vercel AI SDK middleware, Claude Agent SDK and MCP.
- **Erasure:** deleting a user removes their episodes, memories and private facts, and recomputes any promoted
  fact that only they supported.

### 4.6 Measure before claiming

- **Chat memory:** LoCoMo (already measured), plus LongMemEval-S and BEAM, run with the same model and judge as
  Cognee and Mem0 OSS.
- **Organisation memory, a benchmark of our own:**
  - generated multi-user conversations and documents for a company;
  - questions that need facts from several users;
  - leak tests, where user A must never see B's private facts;
  - "who said what" and "what changed" questions.
- **Latency and cost per operation,** at 1k, 100k and 1M memories per org.

## 5. Order of work

1. **G1 + G2:** memories linked to graph entity ids, and the graph learned from chat without a document graph.
   Re-run LoCoMo and check the multi-hop score.
2. **G5 + G6:** the `/v1/context` endpoint with no model call on the read path, plus adapters for LangGraph,
   OpenAI Agents SDK and MCP.
3. **G3:** org and team scopes, promotion, cross-scope conflicts, and the leak tests.
4. **G4:** consolidation jobs (entity summaries, communities, decay).
5. **G7:** LongMemEval, BEAM and the org-memory benchmark, with results published in this file.

## 6. Status (2026-12-05): steps 1–4 built, step 5 partly

**Step 1: memories linked to the graph (G1, G2).** In `commands/memory_graph.rs`.
- Every memory is linked to graph entities (`llmwiki_kg_memory_links`). Names the graph lacks become entities private to the memory's owner. When several people name one, its `acl` lists them all; memories keep their own scope.
- Memory search can follow the links. From the best five hits and the question's entities, one hop goes through shared entities and current graph facts. Memories found that way come **after** the direct hits, up to a quarter of the limit more, never in their place. Under rank fusion they can't outscore direct hits, which tie closely.
- Defaults: off for plain memory search (`graph: true` or `LLM_WIKI_MEMORY_GRAPH=on` turns them on), on for `/context`. The LoCoMo result below is why.
- Chats now feed the graph in every project, not only projects with a document graph.
- The graph's entity cleanup keeps linked entities, and entity merges move their links.
- `POST …/memories/link` backfills older memories.

**Step 2: one call for agents (G5, G6).** `POST …/context`, in `commands/memory_context.rs`.
- It returns one Markdown block: profile, facts with sources, memories (shared ones marked "team memory"), earlier messages, and optionally document passages, packed best first within `maxTokens`. The structured parts come with it.
- No model call is made on this path. The question is embedded once and shared through the query cache.
- Client support:
  - Python: `MemoryClient.context` and `AgentMemory.context_prompt`; LangChain's `retrieve_context` now uses it; LangGraph `context_node`; OpenAI Agents SDK `memory_instructions` (dynamic instructions).
  - JS: `context()` and `memoryMiddleware` for the Vercel AI SDK.
  - MCP: `llm_wiki_memory` action `context`.

**Step 3: team and organisation memory (G3).** Memories have `visibility`, either `private` or `shared`.
- **Who sees shared memories:** everyone who can open the project. A team is a shared workspace; the organisation is its company workspace. Reads (search, context, answers) admit shared memories; listing and deleting stay per person.
- **How a memory gets shared:**
  - Editors write shared memory directly.
  - Anyone else's shared write, or `POST …/memories/{id}/share`, becomes a proposal. An editor approves or rejects it at `…/approve` or `…/reject`.
  - Approving closes the private original, replaced by the shared copy.
- **Duplicates:** the same shared fact from two people is one memory.
- **Listing:** `GET …/memories/shared?status=proposed|active`.

**Step 4: consolidation (G4).** In `commands/memory_consolidate.rs`.
- The server runs it every `LLM_WIKI_MEMORY_CONSOLIDATE_MINUTES` (default 60), for projects whose memories changed. `POST …/memories/consolidate` runs it now; the GET reports the last run.
- Each run does four things:
  1. backfills links;
  2. merges duplicates in a scope (same words, or cosine ≥ 0.95), with history kept;
  3. rebuilds stale profiles, only for scopes whose profile was used;
  4. optionally proposes a shared memory when `LLM_WIKI_MEMORY_AUTO_SHARE` people hold the same private one. This is off by default, because it shows reviewers what those people said.
- Not built yet: community summaries over memory entities, and a model-checked report of contradictions between shared and private memories.

**Step 5: measurement.**
- **Org memory:** `scripts/memory-benchmark/org_memory.py` runs on the hosted server with real accounts and makes no model calls. First run (4 people, 7 team facts):

| Shared recall (context / search) | Leak probes | Leaks | Proposal visible before approval | Viewer could approve | `/context` p50 / p95 |
|---|---|---|---|---|---|
| 1.00 / 1.00 | 196 | **0** | 0 | no | 576 / 710 ms |

  - Latency is dominated by the remote embedding call for the question; graph hops add no measurable time (≈625 ms with, ≈675 ms without).
  - The query cache now serves repeated questions and every layer of one request. A rerun on the final build measured `/context` at **7 ms p50** (questions already seen) and 523 ms p95 (new ones), with the same recall and 0 leaks. To get a first-time question under 300 ms, the embedding call itself has to be faster (a local or nearer embedding model).
- **LoCoMo, graph hops on against off.** Two conversations, 233 questions, one ingest (links made at write time), the same search, answer prompt and judge. Only hops vary between runs.

| Run | Multi-hop (43) | Time (63) | Open-domain (13) | Single-hop (114) | Overall |
|---|---|---|---|---|---|
| Hops off | 0.791 | 0.857 | 0.692 | 0.833 | 0.824 |
| Hops on, in reserved slots (replacing the weakest direct hits) | 0.721 | 0.857 | 0.846 | 0.860 | 0.833 |
| Hops on, after the direct hits | 0.674 | 0.857 | 0.769 | 0.851 | 0.815 |
| Hops off, run again | 0.674 | 0.841 | 0.846 | 0.851 | 0.815 |

  - **No measurable effect.** The same settings give multi-hop scores 12 points apart on 43 questions (0.791 and 0.674), and every overall score is within 0.815–0.833.
  - The questions that flipped were list questions ("What do Melanie's kids like?"). LoCoMo's "multi-hop" mostly means gathering many facts about one person, which entity search already does; extra memories sometimes became extra list items. That matches §2: a graph adds little to recalling chat facts. Where it earns its place (relations between entities, org knowledge, facts with sources, the unit test's Caroline → Jordan → job), LoCoMo doesn't measure it.
  - **Latency:** the rerun's memory search median was 44 ms, against about 620 ms, because every question's embedding was in the query cache. The remote embedding call is the cost.
- **Relational questions, graph hops on against off.** `scripts/memory-benchmark/relational_memory.py`, no model calls (`infer: false`).
  - **The world.** A generated company with 2 directors, 8 managers and 32 staff. Each manager owns one project, each project has one customer, and each customer has a headquarters city. That gives 230 memories, one relation each ("Vivek reports to Sana.", "Sana owns project Volans.", "Volans's main customer is Wayne.", "Wayne is headquartered in Kyoto."). Every name also gets distractors: office, hobby, mentoring, design reviews, releases, renewals.
  - **The questions.** 152 per world, needing a chain of 1–4 of those memories. Example: "Who is the main customer of the project owned by Vivek's manager?"
  - **The score.** No answer model is used. A question counts when **every memory in its chain** came back at `limit` 10 (`/context`: 1,500 tokens). The table also shows when the memory holding the answer came back.
  - **Why fresh projects.** Reads stamp `last_accessed_at`, which feeds recency ranking, so arms sharing a project disturb each other. Every run of every arm gets a fresh project with the same world.
  - **Runs.** 2 worlds × 2 repeats × 4 arms.

| Arm (4 runs each) | 1-hop (40) | 2-hop (40) | 3-hop (40) | 4-hop (32) | Multi-hop chain (112), per run | Multi-hop chain, pooled | Answer memory returned, pooled |
|---|---|---|---|---|---|---|---|
| search, hops off | 1.000 | 0.444 | 0.081 | 0.016 | 0.134 / 0.170 / 0.223 / 0.241 | 0.192 | 0.275 |
| search, hops on | 1.000 | 0.481 | 0.094 | 0.031 | 0.205 / 0.205 / 0.214 / 0.232 | 0.214 | 0.317 |
| context, hops off | 1.000 | 0.463 | 0.069 | 0.031 | 0.161 / 0.196 / 0.223 / 0.214 | 0.199 | 0.292 |
| context, hops on | 1.000 | 0.469 | 0.069 | 0.023 | 0.223 / 0.179 / 0.179 / 0.214 | 0.199 | 0.281 |

  - **Hops don't help relational questions as built.** Search gains about 2 points on complete chains. Paired by question, hops win 29 and lose 19 (answer memory: 55 against 36). `/context` is flat (29 against 29).
  - **The gain is within noise.** Between two identical runs with hops off, 24 of 112 multi-hop questions flip, because each fresh project re-embeds its memories and near-ties break differently.
  - **Single relations are fine:** every 1-hop question found its memory. Chains fail at the second link. Questions naming a manager ("Who is the main customer of the project Sana owns?") scored **0** in every arm.
  - **Why: hops can't reach memories search already half-found.** `graph_hop_memories` skips every memory already among the direct candidates: up to 40 each from the vector, keyword and entity lists (`id <> ALL(found)`). Those memories keep their weak fused score.
    - In a store of a few hundred memories, the answer memory is almost always such a candidate. "Volans's main customer is Wayne." is semantically close to any customer question, so it is a candidate but ranks below the limit, behind ten memories that name Sana.
    - In the Sana example, search did hop from "Sana owns project Volans." to Volans. It added "Volans ships its next release in January." and "Volans runs on Kafka.", which were not candidates, and left out the customer memory, which was.
  - **Two more limits:**
    - Hops go one step, from the top 5 hits only. A 3-hop chain needs the second link to be a top-5 direct hit first.
    - Hop results are capped at a quarter of the limit (2 slots at limit 10), after the direct hits.
  - **Change to try next:** let a hop **raise** a memory already among the candidates (add the hop score to its fused score) instead of skipping it, and allow a second hop from memories reached by the first. Re-run this benchmark and LoCoMo; the script and both worlds are fixed, so the before/after comparison is like for like.
- **LongMemEval-S, 50-question subset.** Script: `scripts/memory-benchmark/longmemeval.py`. Data: `longmemeval_s_cleaned.json` (277 MB, from the authors' Hugging Face dataset).
  - **The subset:** the first 10 questions of each group, in file order.
    - Single-session is all single-session-user; the assistant and preference questions come later in the file.
    - Abstention is 6 single-session and 4 multi-session questions.
  - **Ingest, as in `locomo.py`:**
    - Each question has its own history: about 48 sessions, about 115k tokens.
    - The history is fed to `POST …/memories` (`infer: true`) one session per call, under runId `lme-<id>`: 2,413 extraction calls on the server's gpt-4o-mini, about 50 minutes with 4 at a time.
    - Answers come from `/memories/search` (limit 20). Answering and judging use gpt-6-luna with locomo's judge prompt. The answer prompt adds the date the question is asked.
  - **Runs:** one ingest, then three answer runs.

| Run | Single-session (10) | Multi-session (10) | Temporal (10) | Knowledge update (10) | Abstention (10) | Overall (50) |
|---|---|---|---|---|---|---|
| Hops off | 0.800 | 0.900 | 0.600 | 0.700 | 0.900 | **0.780** |
| Hops on | 0.900 | 0.500 | 0.500 | 0.700 | 0.900 | **0.700** |
| Hops off, run again | 0.800 | 0.800 | 0.700 | 0.700 | 0.900 | **0.780** |

  - **Overall 0.78 with hops off**, close to our LoCoMo score (0.82).
    - **Strong:** abstention (0.9). The model says it doesn't know when memory lacks the answer.
    - **Weak:** temporal questions (0.6–0.7). Most misses are day counts between two events ("How many days passed between…"), off by a few days or more. That means wrong event dates in memory or wrong arithmetic, not missing memories.
  - **Hops on: 0.70, but not a measurable loss.**
    - Two identical hops-off runs disagree on 4 of 50 questions; hops on against off disagree on 8.
    - The multi-session drop (0.9 → 0.5) comes from 4 flipped counting questions. In two of them, hops on and off gave nearly the same answer and the judge marked them differently ("3 plants" against "three plants").
    - With 10 questions a group, one question is 10 points. As on LoCoMo, hops don't help chat memory and any harm is within noise.
  - **Robustness finding.** One session's extraction reply contained no JSON, so `POST …/memories` failed with HTTP 500 and the whole session (messages included) was lost to the caller.
    - The script now retries and splits a failing session in halves; on the second pass every session went through.
    - The server should retry the extraction or keep the messages when extraction fails, rather than fail the call.
  - **Cost:** about $3 in all (gpt-4o-mini extraction, embeddings, 300 answer and judge calls). The full 500 questions would be about ten times that. BEAM was not run (skipped by decision).
- **Verdict on graph hops (2026-12-05).** Graph hops, as built, don't measurably help memory recall:
  - not on chat memory (LoCoMo, LongMemEval-S);
  - not on relational questions built so that hops should matter (about +2 points on complete chains for search, 0 for `/context`, within run-to-run noise).

  The cause is in the design, not the idea: a hop skips the memories search already half-found, which are exactly the next links in a chain. Keep the default off for search until the change above is measured.
- **Hops that raise candidates, and a second hop (2026-12-06).** The change above, built in `memory.rs` (`graph_hop_memories`, `hop_once`):
  - **What changed:**
    - A hop to a memory search already found adds its hop score to that memory's fused score, so the memory moves up.
    - A second hop follows the entities of the five best memories the first hop reached.
    - A hop never raises the memory it started from, or any memory on the path that led to it, so hits can't raise each other in a circle.
    - Memories only a hop found still come after the direct hits.
    - Postgres test: `second_hop_follows_a_chain_against_postgres` (Vivek → Sana → Volans → customer; plain search misses it at limit 3, hops find it).
  - **Setup:** the same build (with 581d26b) on port 8090, the same two worlds, 2 repeats, and the same LoCoMo project. Another LongMemEval run was using 8080 at the same time, so latency is not comparable.

| Arm (4 runs each) | 1-hop | 2-hop | 3-hop | 4-hop | Multi-hop chain (112), per run | Multi-hop chain, pooled | Answer memory returned, pooled |
|---|---|---|---|---|---|---|---|
| search, hops off | 1.000 | 0.494 | 0.087 | 0.000 | 0.170 / 0.188 / 0.250 / 0.223 | 0.208 | 0.281 |
| search, hops on | 1.000 | **0.775** | 0.131 | 0.000 | 0.312 / 0.277 / 0.357 / 0.348 | **0.324** | 0.366 |
| context, hops off | 1.000 | 0.506 | 0.081 | 0.008 | 0.179 / 0.232 / 0.223 / 0.214 | 0.212 | 0.288 |
| context, hops on | 1.000 | **0.744** | 0.100 | 0.008 | 0.312 / 0.250 / 0.321 / 0.330 | **0.304** | 0.328 |

  - **Relational questions now gain, beyond noise.**
    - Complete chains go up 12 points for search and 9 for `/context`, and hops won in all 8 paired runs. Identical runs vary by about 5 points.
    - Two-link chains improve most: from about 0.50 to 0.74–0.78.
    - Chains of three or four links barely move.
    - For 3-hop questions, the answer memory came back slightly less often (search 0.231 → 0.200, `/context` 0.225 → 0.125). Raised intermediate links take the slots, and two hops can't reach a fourth memory.
  - **LoCoMo (233 questions, `/memories/search`):** hops on 0.790 (multi-hop 0.721), hops off 0.820 (multi-hop 0.698).
    - Earlier hops-off runs scored 0.824 and 0.815.
    - So chat memory still doesn't gain. The 3-point dip is within run-to-run noise, but it points the wrong way. Most of it is 4 single-hop questions (0.851 → 0.816).
  - **Defaults stay as they are:**
    - plain `/memories/search` keeps hops off (`LLM_WIKI_MEMORY_GRAPH` turns them on);
    - `/context` keeps hops on;
    - callers asking relational questions over org or record memory can pass `graph: true`.
  - **Next:**
    - give the answer memory its own slot, so raised intermediate links don't crowd it out;
    - try a third hop only from second-hop memories that match the question;
    - re-run LongMemEval with hops on.

**Gaps against §4 closed (2026-12-07).**
- **Erasure (§4.5):** `DELETE …/memories?userId=` now keeps shared memories that others also stated. Each shared memory has `supporters`: the people who stated it, approved it from their own memory, or held it when consolidation proposed it. On erasing a person:
  - they leave every supporters list;
  - a shared memory they wrote passes to another supporter;
  - one only they supported is deleted;
  - their name is cleared from memory history;
  - graph entities and facts only they could see are deleted, and they are removed from the `acl` of the rest (`memory_graph::forget_owner`).
  - Postgres test: `shared_memory_and_leaks_against_postgres`.
- **Contradictions (§4.2, §4.4):** consolidation step 5 checks up to 40 unchecked pairs per run (a shared memory and a similar shared or private one, cosine ≥ 0.75) with one model call, and keeps the verdicts in `llmwiki_memory_conflicts`.
  - `GET …/memories/conflicts` lists conflicts between two shared memories to everyone, and conflicts with a private memory only to that memory's owner. `POST …/memories/conflicts/{id}/dismiss` closes one.
  - Erased memories take their conflict rows with them.
  - The model call itself is not yet exercised against Postgres; only the reply parser has a test.
- **Episodes (§4.5):** `POST …/episodes` takes `type` `text` (`content`), `json` (`data`, flattened to "field: value" lines) or `message`, plus `source`. The episode goes through the same path as `POST …/memories`: the conversation store, then extraction. Python `add_episode` and `conflicts`, JS `addEpisode`.
- **Adapters:** `llmwiki.integrations.claude_agent` for the Claude Agent SDK. It builds the memory system prompt, an MCP server entry and a turn save, without importing the SDK. The CrewAI adapter already existed.
- **Org and team scopes (§4.2, 2026-12-07 evening):** `commands/memory_org.rs`.
  - **Storage.** Each organisation has one memory store, every project of the organisation reads it. Its rows sit in `llmwiki_memories` under the key `org:<org id>`, with `visibility` `org` or `team` and a `team` column. The desktop, and the server's admin token, use the organisation `local`; tenant API keys use the caller's organisation.
  - **Teams.** A team is a named group in `llmwiki_memory_teams` (org, team, user, role `member` or `lead`). Org admins manage every team; a team's lead manages its members.
  - **Writes.**
    - An org admin's `org` memory is active at once; anyone else's is a proposal for an admin.
    - Team members and admins write their team's memory directly; people outside the team can't.
    - Team and org memories are written statements; extraction from messages stays personal, and what it finds is promoted with `POST …/memories/{id}/promote {visibility, team}`.
    - Once the copy is active, the private original closes, replaced by it. A pending promotion closes the original when it is approved.
  - **One memory per fact.** The same team or org fact from two people, or from two agents, is one memory with both as supporters.
  - **Reads take the union.** `…/memories/search`, `/context` and `/memories/answer` merge, by score, the project results with the organisation's memories and those of the caller's teams.
    - `scopes` (`user`, `project`, `team`, `org`) narrows a read; it defaults to all.
    - Agent and run don't narrow organisation knowledge.
    - In `/context`, items are marked "project memory", "team X memory" or "organisation memory".
    - A failed organisation search never fails the project's.
  - **Routes** under `/org/`:
    - `teams` and `teams/{team}/members`, to list, add and remove;
    - `memories`, to list (`status=proposed` for admins), add and search;
    - `memories/{id}/approve|reject`, and `DELETE` a single memory;
    - `DELETE memories?userId=`, which erases a person from the organisation's memory and its teams, keeping facts others also support.
  - **SDKs and MCP.** Python `promote`, `org_add`, `org_search`, `org_memories`, `org_approve`, `org_reject`, `org_delete`, `org_forget_user`, `teams`, `team_members`, `add_team_member` and `remove_team_member`; the JS equivalents; and `scopes` on search, context and answer. The MCP memory tool takes `visibility`, `team`, `scopes` and the action `promote`.
  - **Leak test.** `org_and_team_memory_against_postgres` checks that:
    - team memory is invisible outside the team and outside the organisation, and is not returned when teams are off;
    - org proposals are invisible until approved;
    - only admins list or approve proposals;
    - promotion and approval close originals;
    - erasing one supporter keeps the shared fact;
    - only leads, admins and authors who can see a memory may delete it.
- **Core memory blocks (agent memory, 2026-12-07 night):** `commands/memory_blocks.rs`. These are short named texts an agent keeps in its prompt and edits itself, as in Letta.
  - **Scope.** A block has a label (`persona`, `human`, `task`, `rules`…), its text, a character limit (default 2,000), an optional description, and read-only and version fields. It is scoped by project, `user_id` and `agent_id`:
    - only `agent_id` set: the agent's own (its persona);
    - only `user_id` set: about that person, for every agent;
    - neither set: the project's;
    - a reader gets every block that applies to them, at most 20.
  - **Editing.** `set` writes the whole text, `append` adds a line, and `replace` swaps an exact passage, which must occur once.
    - Going over the limit is refused, asking the agent to shorten.
    - `expectedVersion` refuses a stale write (HTTP 409).
    - Read-only blocks, and blocks shared across the project, change only for project editors.
    - Every change is kept in history. Erasing a person deletes their blocks and that history, and clears their name from other blocks' history.
  - **In `/context`.** `blocks` is the first layer and on by default. Blocks come first and whole, as "Core memory: label (whose)" sections; the other layers pack into the rest of the budget.
  - **Routes:** `…/memories/blocks` (GET, POST/PUT `{label}`, `{label}/append`, `{label}/replace`, `{label}/history`, DELETE).
  - **SDKs and MCP:**
    - Python and JS clients: `blocks`, `block`, `set_block`, `append_block`, `replace_block`, `delete_block`.
    - `AgentMemory(core_memory=True)` adds the tools `core_memory_append` and `core_memory_replace`, plus a line in its instructions. `persona` is the agent's shared block; other labels are per user. The framework adapters get these tools through `AgentMemory`.
    - MCP tool `llm_wiki_core_memory`.
  - **Test:** `blocks_against_postgres`.
- **Conflicts across scopes (2026-12-07 night).** Consolidation checks project memories against the organisation's: everyone's, including agents' lessons, private or shared.
  - **Check.** It pairs each with similar `org` and `team` memories from the project's organisation store (cosine ≥ 0.75), makes the same single model call, and records the verdicts with `b_key` set to that store.
  - **The project's organisation** comes from its workspace on the hosted server, else `local`.
  - **Who sees a conflict.** `GET …/memories/conflicts` and `/context` show a conflict only to someone who may see both memories:
    - a private memory's owner;
    - for a team memory, members of that team.
  - **`/context`** adds `[contradicts organisation memory: "…"]` to the memory's line and returns structured `conflicts`. An agent's lesson that breaks an organisation or team rule is shown with the rule next to it.
  - **Deleting** either memory removes the conflict.
  - **Test:** `org_conflicts_and_core_memory_against_postgres` covers:
    - candidates are paired once;
    - visibility by team and by owner;
    - blocks come first in `/context`, and the conflict note appears there;
    - deleting a memory removes its conflict.
  - **Not tested here:** the model's verdict itself, as with project conflicts.
- **Still open:**
  - extraction straight into team or org memory (today: extract privately, then promote);
  - extending `scripts/memory-benchmark/org_memory.py` to teams and org scope;
  - automatic promotion when N users agree is still opt-in;
  - community summaries;
  - `/context` p95 under 300 ms for first-time questions (the embedding call dominates);
  - scale tests at 100k–1M memories;
  - BEAM.

## 7. Against Mem0 and Cognee on equal settings (2026-12-06)

**Why Mem0 says 94–95% on LongMemEval.** That figure (94.4% at top 200, 94.8% at top 50) is Mem0's **managed Platform**, not its open-source version, run on Mem0's own harness (`memory-benchmarks`) with:
- gpt-5 as answerer and judge;
- a reasoning answer prompt that does date arithmetic;
- a judge prompt per question type.

Mem0's own OSS runs in the same README score 88.6–91.0%, and those used GPT-5-class extraction models and a Qwen embedder. Our earlier 0.78 (§6) is not comparable with either:
- it used a short-answer prompt, LoCoMo's judge and limit 20;
- the benchmark clients never sent message dates, so every memory was dated by when the benchmark ran.

**Setup.** Mem0's harness, extended so all three systems run identically (`memory-benchmarks`: the `wiki` and `cognee` backends, `--context-char-budget`, `--date-in-content` and `--chunk-size` ported from the LoCoMo runner to the LongMemEval runner):

| Setting | Value |
|---|---|
| Questions | 48, 8 per type, seed 42 |
| Ingest | 2 messages per add call, each prefixed with its session date; Agilitas also gets `timestamp` |
| Extraction | gpt-4o-mini, text-embedding-3-small, for all three |
| Retrieval | top 50, capped at 16,000 characters for every system |
| Answerer and judge | gpt-5 with Mem0's prompts |

Mem0 is the self-hosted OSS server, Cognee 1.6.11 uses `GRAPH_COMPLETION` context plus chunks, and Agilitas-Mind uses `/memories/search`.

| Question type (8 each) | Agilitas-Mind | Mem0 OSS | Cognee |
|---|---|---|---|
| single-session-user | 1.00 | 1.00 | 0.75 |
| single-session-assistant | **0.38** | 0.50 | **1.00** |
| single-session-preference | 0.88 | 0.88 | 0.88 |
| multi-session | 0.88 | 0.50 | 0.25 |
| temporal-reasoning | 0.88 | 0.62 | 0.62 |
| knowledge-update | 0.88 | 1.00 | 0.75 |
| **Overall (48)** | **0.812** | **0.750** | **0.708** |
| Search latency p50 / p95 | 1.5 / 3.0 s | 0.85 / 2.6 s | 2.3 / 15.6 s |

- **Agilitas-Mind scores highest overall:** 6 points ahead of Mem0 OSS (right on 7 questions Mem0 misses, wrong on 4 it gets) and 10 ahead of Cognee. On 48 questions none of these differences is statistically significant.
- **Cognee gets every assistant question right (8/8)** because it keeps the raw text of both sides as chunks. It is weakest on questions that gather facts across sessions (multi-session 0.25).
- **The one clear weakness is the assistant's own words.** Questions like "remind me of the vegan restaurant you recommended" score 3/8. The answer is always in an assistant turn, and it was never among the 50 items retrieved, even when searching for the restaurant's name word for word. This is by design:
  - `conversation::record` keeps only the people's messages ("not the assistant's replies, which come from documents");
  - the extraction prompt learns only from what people say.

  In the full dataset 56 of 500 questions are of this kind.
- **Latency** was measured with three benchmarks loading the server at once, so treat it as an upper bound.
- **LoCoMo, rerun for Agilitas-Mind only** on the Dec 2 equal settings (10 conversations, 1,540 questions, gpt-4o-mini answerer and judge, top 100, 8,000 characters, message dates now sent):
  - **91.3%** against 91.8% before: multi-hop 91.5, temporal 87.9, open-domain 76.0, single-hop 94.3.
  - That is unchanged within noise, and still ahead of Mem0 OSS (87.8) and Cognee (86.5) from Dec 2.

**What to improve, by expected gain**
1. **Remember what the assistant said (opt in).** Add a per-call or per-project switch that keeps assistant replies as searchable messages, and let extraction record "Assistant recommended X" memories when the person asked for a recommendation, a list or a plan. Cognee shows it works: it keeps both sides as raw chunks and scored 8/8 on these questions. On this sample that is up to +10 points (single-session-assistant 3/8 → about 7/8), and roughly +5 points on the full 500. Keep it off by default for document-grounded chats, where replies are document content.
2. **Date memories by when they were said.** Our benchmark clients never sent `timestamp`, so memories were dated by ingest time and "latest value wins" couldn't work. The clients are fixed (`locomo.py`, `longmemeval.py` and the harness's wiki backend now send it). The product should also fall back to a message's leading `[date]` for memory dates, as `conversation::record` already does for messages.
3. **Make extraction failures survivable.** In this run, 27 extraction replies couldn't be parsed (22 invalid JSON such as trailing text, 5 with `replaces` given as a list). Retries saved them, but one such reply failed a whole add call in §6, losing the messages. Accept a list for `replaces`, parse the first JSON object, retry once, and always keep the messages.
4. **Updates and counts across sessions.**
   - A later "personal best 25:50" did not replace an earlier "personal best 27:12".
   - "How many times have I worn…" answered 4 against 6.
   - Replacement only compares with the most similar memories. A per-entity pass over memories about the same attribute would catch these; a consolidation job (step 4) is the natural place for it.
5. **Answering.** Mem0's harness gets its numbers with a reasoning prompt that shows date arithmetic and sorts evidence by date. Use the same in `POST …/memories/answer`; temporal questions were the main loss in §6's 0.78.
6. **Latency.** Search p50 was 1.5 s against Mem0's 0.85 s on the same load. The cost is the remote embedding call (§6); a nearer or local embedder is the fix.

Raw results: `memory-benchmarks/results/lme3/{wiki,mem0,cognee}` and `results/eq_wiki_2`.

### 7.1 Improvement 1 built: `assistant: true` (2026-12-06 evening)

`POST …/memories` takes `assistant: true` (also the MCP tool's `assistant`, the JS SDK's `AddInput.assistant`, and the harness's `--wiki-assistant`). With it:
- `conversation::record` keeps the assistant's replies as searchable messages;
- extraction swaps one rule (`extraction_system(true)` in `memory.rs`) so it also records what the assistant recommended or told the person, with the specifics ("Assistant recommended Fabrica Coffee Roasters … to User"). It still never learns facts about the person from the assistant.

Default off, so nothing changes for existing callers; the chat agent's own learning passes false.

Same 48 questions and settings as §7. Both arms ran on one new binary, built from the working tree, which also holds other sessions' uncommitted changes (for example graph hops). That is why the flag-off arm differs from the old run.

| Type | Old binary (§7) | New, flag off | New, flag on |
|---|---|---|---|
| single-session-user | 1.00 | 1.00 | 1.00 |
| single-session-assistant | 0.38 | 0.38 | **1.00** |
| single-session-preference | 0.88 | 1.00 | 0.88 |
| multi-session | 0.88 | 0.75 | 0.62 |
| temporal-reasoning | 0.88 | 1.00 | 0.75 |
| knowledge-update | 0.88 | 0.88 | 0.88 |
| **Overall** | **0.812** | **0.833** | **0.854** |
| Search p50 / p95 | 1.5 / 3.1 s | 1.2 / 1.5 s | 1.1 / 1.5 s |

- **Assistant questions go from 3/8 to 8/8**, matching Cognee. All five gains are this type.
- **But four other questions are lost** (1 preference, 1 multi-session, 2 temporal), so the net gain is only one question. The cause is crowding, not noise:
  - with the flag on, 9–25 of the top 50 results are assistant memories or long assistant replies;
  - they fill the 16,000-character budget, so the answerer saw 16–23 items instead of 34–50;
  - the user facts it needed fell out. "How many fish in both aquariums" lost the 20-gallon tank's counts; "how many weeks ago was the festival" said 6 where it was 3.
- **Next fix: rank by speaker.** Rank assistant memories and replies below the person's own unless the query is about the assistant ("you recommended", "you said", "remind me what you…"), and trim long assistant replies to the sentence that matches. Then rerun: the target is 8/8 on assistant questions with the other types back at the flag-off arm's level, about 0.92 overall.

Raw results: `memory-benchmarks/results/lme4/{off,on}`.

### 7.2 Speaker-aware ranking (2026-12-06 night)

What the assistant said now ranks lower unless the question is about it:
- `ASSISTANT_WEIGHT` = 0.5 on "Assistant …" memories (`memory.rs`) and on assistant messages, applied before the cut to `limit` (`conversation.rs`);
- `asks_about_assistant` lifts the weight on cues such as "you recommended", "you said", "our previous chat". On LongMemEval-S it matches 52 of 56 assistant questions and 0 of the other 444. A first version also had "you recommend", which caught new requests ("can you recommend…") and was dropped;
- a long assistant reply is cut to the part that matches the question (`best_passage`): 400 characters, or 2,000 when the question is about the assistant.

Re-searched over the §7.1 flag-on memories (same ingest, so only ranking differs), same settings:

| Type | Flag off | Flag on | On + ranking (1st) | On + ranking, cue fixed |
|---|---|---|---|---|
| single-session-user | 8/8 | 8/8 | 8/8 | 7/8 |
| single-session-assistant | 3/8 | 8/8 | 8/8 | 8/8 |
| single-session-preference | 8/8 | 7/8 | 7/8 | 7/8 |
| multi-session | 6/8 | 5/8 | 6/8 | 6/8 |
| temporal-reasoning | 8/8 | 6/8 | 6/8 | 6/8 |
| knowledge-update | 7/8 | 7/8 | 7/8 | 7/8 |
| **Overall** | **40 (0.833)** | **41 (0.854)** | **42 (0.875)** | **41 (0.854)** |
| Items the answerer saw (mean) | 47 | 22 | 45 | — |
| Search p50 / p95 | 1.2 / 1.5 s | 1.1 / 1.5 s | 0.63 / 1.25 s | 0.64 / 1.5 s |

- **The crowding is fixed.** The answerer again sees about 45 items, as with the flag off, and the multi-session question lost to crowding ("how many fish") came back. Search is faster because short passages replace long replies.
- **What remains is not ranking:**
  - *Two temporal questions*: the flag-on ingest is a separate extraction run, and it wrote wrong event dates, e.g. "Billie Eilish concert on 7 April 2023" from "I've been to a lot of great concerts lately". The ranking can't fix that. It is improvement 2/4 territory: only date an event when the message gives one.
  - *The preference question*: with the cue fixed, assistant items rank 14th and below and 43 items reach the answerer; the judge still failed the answer for mixing in unrelated topics.
  - *The shampoo question*: same retrieval in both reruns, and once the answerer said "the brand wasn't specified": answer noise.
- **Net:** flag on plus ranking is 41–42 of 48 against 40 with the flag off: +1 to +2 questions, all from assistant questions, within run-to-run noise elsewhere. The 0.92 hoped for needs the extraction-date fix too. Keep the flag opt-in; recommend it for assistants whose users ask "what did you suggest".

Raw results: `memory-benchmarks/results/lme5/on` (first ranking) and `results/lme6/on` (cue fixed).

### 7.3 Extraction no longer invents event dates (2026-12-06 late)

Change in `memory.rs`:
- A new prompt rule: date an event only from what the message says about when. For a vague time ("lately", "recently"), write "mentioned on <day said>" and leave the date empty.
- A check after extraction (`date_is_grounded`). If an event date differs from the day the message was sent, and no user message carries a digit or a time word ("yesterday", "last", "ago", a month, …), the date is dropped and the text is rewritten to "mentioned on <day>" (`without_event_date`).

Both arms were freshly ingested on the new binary (`bin/llm-wiki-server-dates`) with the same settings as lme4, so extraction is new in both.

| Type (8 each) | lme4 off | lme4 on | lme6 on (ranking) | **lme7 off** | **lme7 on** |
|---|---|---|---|---|---|
| single-session-user | 8 | 8 | 7 | 7 | 8 |
| single-session-assistant | 3 | 8 | 8 | 4 | 8 |
| single-session-preference | 8 | 7 | 7 | 8 | 8 |
| multi-session | 6 | 5 | 6 | 7 | 7 |
| temporal-reasoning | 8 | 6 | 6 | 7 | 7 |
| knowledge-update | 7 | 7 | 7 | 7 | 7 |
| **Overall** | 40 (0.833) | 41 (0.854) | 41 (0.854) | 40 (0.833) | **45 (0.938)** |

- **Flag on plus ranking plus the date fix: 45 of 48 (0.938)**, up from 41. For comparison on the same 48 questions: Mem0 OSS 0.750 and Cognee 0.708 (§7). Mem0's published ~95% is on all 500 questions with its own settings, so it is not directly comparable.
- **The invented dates are gone.** In the flag-on arm, 33% of retrieved memories now say "mentioned on <day>" (0.1% before). The "Summer Nights" question (gpt4_85da3956) is fixed in both arms.
- **The three remaining losses:**
  - *gpt4_d6585ce8, concert order (temporal)*: every date is right now, but the fifth concert (Queen + Adam Lambert, 15 April) was not in the top 50 for this ingest, so the answer lists four of five. That is a retrieval miss, not a date error.
  - *618f13b2, Converse count (knowledge-update)*: answered "four" against "six". It fails in every arm.
  - *7405e8b1, HelloFresh vs UberEats (multi-session)*: the first UberEats discount isn't tied to "first order". It fails in every arm.
- **Caveats:**
  - The flag-off arm stayed at 40 because its assistant questions are 4/8 by design. Its other types went from 37 to 36 of 40, within noise; the temporal gain and one single-session-user loss offset each other.
  - 48 questions means ±2 is noise. The 41 → 45 gain is mostly real: assistant 8/8 held, and the temporal and multi-session gains have clear causes.
  - The prompt change affects every extraction, so LoCoMo (91.3% baseline, temporal questions sensitive to dates) should be rerun before trusting it there.

Raw results: `memory-benchmarks/results/lme7/{off,on}`; logs `mem_wiki/lme7-{off,on}.log`. :8080 now runs `bin/llm-wiki-server-dates`.

### 7.4 LoCoMo check of the date fix (2026-12-07)

This is a fresh ingest on `bin/llm-wiki-server-dates` with the same settings as the 91.3% run: gpt-4o-mini, top 100, 8k-character budget, chunk size 2.

| Category | Before (eq_wiki_2) | Date fix (eq_wiki_dates) |
|---|---|---|
| single-hop (841) | 94.3% | 92.7% |
| multi-hop (282) | 91.5% | 91.5% |
| temporal (321) | 87.9% | 88.2% |
| open-domain (96) | 76.0% | 80.2% |
| **Overall (1540)** | **91.3%** | **90.8%** |

- **Temporal didn't regress.** It's up one question, which was the main worry.
- **Overall is down 8 questions (−0.5 pt).** 58 questions were lost and 50 won, so most of this is churn between two extraction runs. The net loss sits in single-hop detail questions (−13), such as "what did Mel and her kids paint", where the answer said the memories don't specify.
- **A likely cause is the new suffix.**
  - 51% of retrieved memories now end with "mentioned on <date>". Mean memory length went from 105 to 118 characters.
  - Under the 8k budget, the answerer sees 47.7 items instead of 50.5, so some detail memories fall off the end.
  - The date is already sent separately as `observedAt`, so the suffix is redundant when the caller shows dates.
  - A cheap follow-up: drop the date from the "mentioned on" text, or leave the date empty and say nothing, then rerun.
- The baseline binary predates the assistant and ranking changes and other sessions' working-tree changes, so not every difference is the date fix.

Raw results: `memory-benchmarks/results/eq_wiki_dates`; log `mem_wiki/eq_wiki_dates.log`.

### 7.5 Shorter memory text, without the "mentioned on" suffix (2026-12-07)

Extraction no longer appends ", mentioned on <date>". When a date isn't certain, the text now says nothing about it, because the day it was said is already stored as `observedAt`. Both benchmarks were rerun on `bin/llm-wiki-server-short`, with fresh ingests and the same settings as before.

**LoCoMo** (gpt-4o-mini, top 100, 8k-character budget, chunk size 2):

| Category | Before (eq_wiki_2) | Date fix (eq_wiki_dates) | Shorter text (eq_wiki_short) |
|---|---|---|---|
| single-hop (841) | 94.3% | 92.7% | 93.7% |
| multi-hop (282) | 91.5% | 91.5% | 91.1% |
| temporal (321) | 87.9% | 88.2% | 87.2% |
| open-domain (96) | 76.0% | 80.2% | 77.1% |
| **Overall (1540)** | **91.3%** | **90.8%** | **90.8%** |

- **The suffix is gone.** 0% of retrieved memories carry it, down from 51%. The mean retrieved item is 180 characters, against 184 before the date fix and 192 with the suffix.
- **Single-hop recovered 8 of the 13 lost questions.** Overall is 7 questions (−0.5 pt) under the 91.3% baseline. At n=1540 that is within run-to-run churn: one standard error is about 0.7 pt, and §7.4 saw 58 losses and 50 wins between two ingests.
- **Temporal is 2 questions lower than the date-fix run** and 2 under the baseline. That is churn, not a pattern.

**LongMemEval** (8 per type, gpt-5 answerer and judge, `assistant: true`):

| Type | Date fix (lme7 on) | Shorter text (lme8 on) |
|---|---|---|
| knowledge-update | 7/8 | 8/8 |
| multi-session | 7/8 | 7/8 |
| single-session-assistant | 8/8 | 8/8 |
| single-session-preference | 8/8 | 7/8 |
| single-session-user | 8/8 | 8/8 |
| temporal-reasoning | 7/8 | 7/8 |
| **Overall** | **45/48** | **45/48** |

- **The date fix's gain holds** without the suffix: still 45/48, and temporal reasoning is unchanged.
- **Decision:** keep the shorter text. It costs nothing on LongMemEval, and on LoCoMo it is no worse than the suffix while keeping memories short.
- **Caveat:** the server's OpenAI embedding calls failed 14 times during these runs ("error sending request"). Most were search-query embeddings. Two stored memories were left without a vector. Commit `1d9d6a0` adds retries, a shared HTTP client, and a re-embed step in consolidation. The runs used the build from before that fix.

Raw results: `memory-benchmarks/results/eq_wiki_short`, `memory-benchmarks/results/lme8/on`; logs `mem_wiki/eq_wiki_short.log`, `mem_wiki/lme8-on.log`.

## 8. Serving many users at once (2026-12-07)

All numbers are from this laptop: 10 cores, with Postgres 16 and pgvector 0.8.7
in Docker. The project is the LoCoMo bench, with 88,000 memories and 137,000
conversation messages. Search is called through the HTTP API with a tenant key.

### 8.1 What was built

| Commit | Change |
|---|---|
| 87986be | Memory and conversation vector search use partial HNSW indexes (one per embedding size). Added a per-caller request limit (token bucket, 429 with Retry-After). |
| ae42424 | Question embeddings are shared through Postgres (`llmwiki_query_embeddings`). Per-project write locks are Postgres advisory locks (`project_write_lock`). Graph build progress is kept in Postgres. Nothing needs Redis. |
| this step | Keyword search leaves out words that match more than 2,000 of the rows searched, with row counts cached for 5 minutes. Memory access stamps skip rows locked by another search. An API key's `last_used_at` is written at most once a minute. The request limit is shared by all instances through Postgres (unlogged `llmwiki_rate_buckets`, one statement per request, falling back to the instance's own bucket after 250 ms). |

### 8.2 Two servers on one Postgres

Two extra servers ran beside the live one on :8080, each with 24 handlers and
a pool of 24 connections. The test searched memories for 15 s at each level of
concurrent users, with no request limit.

| Build | Users | Requests/s | p50 | p95 |
|---|---:|---:|---:|---:|
| ae42424, 1 server | 8 | 4.3 | 1,550 ms | 3,167 ms |
| ae42424, 1 server | 48 | 4.2 | 9,853 ms | 13,302 ms |
| ae42424, 2 servers | 48 | 4.3 | 9,346 ms | 15,143 ms |
| this step, 1 server | 8 | 163 | 47 ms | 70 ms |
| this step, 1 server | 48 | 156 | 300 ms | 391 ms |
| this step, 2 servers | 48 | 142 | 338 ms | 569 ms |

There were no errors at any level.

- **What capped ae42424.** The keyword half of search ORs every word, and
  "user" is in 65,000 of the 88,000 memories. Each search therefore ranked
  about 74% of the table, which kept Postgres at 970% CPU.
- **What caps it now.** Postgres still saturates the laptop's CPU, so a second
  application server adds nothing here. The app servers use about 35% of a
  core each. Beyond about 150 searches a second, the next step is Postgres
  capacity, such as a larger instance or read replicas for search, rather
  than more app servers.
- **Shared question embeddings.** A question first asked on one server took a
  median of 422 ms there. The same question on the other server took 22 ms,
  read from Postgres. A new question on that server took 424 ms.
- **Writes.** 40 writers added 200 memories into one project through both
  servers in 2.9 s (68 per second, p95 727 ms). There were no errors, and no
  advisory locks were left afterwards.
- **Shared request limit.** 160 requests were sent at once across both
  servers, at the default 20/s with a burst of 60. 65 succeeded in total
  (37 + 28), compared with up to 60 on each server before this change.

### 8.3 Did dropping common words change results?

150 sampled LoCoMo questions were sent to the old build and the new build, and
the test checked whether the answer's words appear in the top 20 results.

| Search | Answer in top 20, old → new | Top-20 overlap | p50, old → new |
|---|---|---:|---|
| Scoped to the conversation (as the benchmark) | 84 → 86 | 88% | 416 → 51 ms |
| Whole project | 99 → 98 | 91% | 198 → 89 ms |

Some of the remaining difference is expected even without a code change:
every search updates the recency stamp, and recency feeds into ranking.

### 8.4 Open

- **Near-duplicate rule.** A statement written at 0.92 cosine similarity or
  more to an existing memory is treated as a repeat of it. The new text is
  dropped, and the API reports UPDATE. Template sentences that differ only in
  a name or number cross this line: in the load test, 189 of 200 distinct
  facts were folded together. The rule should also compare names and
  numbers, not only the vector.
- **Connections.** Each instance can open its main, lock and side pools
  (32 + 16 + 4 by default). With Postgres `max_connections` at 100, more than
  one full-size instance needs smaller pools or PgBouncer in transaction mode.
- **Other keyword searches.** Source-chunk and graph keyword search still OR
  every word. They should get the same common-word rule if they show up
  under load.

## 9. Neo4j Community beside the server (2026-12-08)

Neo4j Community 5.26 (GPLv3) runs next to the server, so the knowledge
graph can be queried with Cypher without depending on an Aura plan.
Postgres stays the source of truth. The code is in `server/neo4j.rs`.

- **Starts with the server.** When `LLM_WIKI_NEO4J` is unset or set to
  `managed`, the server ensures a Docker container named `llmwiki-neo4j`
  (from `neo4j:5`) is running.
  - Its ports are bound to 127.0.0.1, and its data lives under the data
    folder.
  - The password is generated once and stored in a file only the owner
    can read; it is never passed on the command line.
  - The container keeps running when the server stops, like Postgres.
  - A URL instead of `managed` uses a Neo4j run elsewhere (the compose
    file's `neo4j` service). `off` turns it off.
- **What is copied.** Projects opt in, and only their shared graph is
  copied: entities and current facts with an empty ACL. Facts learned
  from one person's chats stay out.
  - Each entity becomes an `:Entity` node plus a label for its type
    (`:Person`).
  - Each fact becomes a relationship typed by its predicate (`PART_OF`),
    or points to a `:Value` node for a literal value.
  - Every element carries `project` and `pg_id`.
  - The copy is refreshed every 5 minutes when the graph's fingerprint
    changes, or on demand. A Postgres advisory lock stops two servers
    syncing the same project at once.
- **Querying.** The Cypher console sends `Access-Mode: READ`, so Neo4j
  itself refuses writes, and returns at most 500 rows. It is available
  to org admins of a single-organization installation only, because
  Neo4j Community cannot limit what a query reads.
- **Measured on the Company project.**
  - First sync: about 70 s, including Neo4j's own start-up. It copied
    16,231 nodes (11,820 entities and about 4,400 values) and 19,347
    relationships, matching the 19,347 shared facts.
  - Queries: a node-type count took 16 ms; a 100-row graph query took
    84 ms.
  - A `CREATE` query was refused: "Writing in read access mode not
    allowed".

## Sources

- Mem0 paper, arXiv 2504.19413; Mem0 OSS v2→v3 migration (graph memory removed from OSS): docs.mem0.ai/migration/oss-v2-to-v3
- Zep paper, arXiv 2501.13956; Graphiti: github.com/getzep/graphiti; Zep concepts (user and group graphs, entity types, fact invalidation): help.getzep.com/concepts
- Cognee: github.com/topoteretes/cognee and PyPI release notes (remember / recall / forget / improve)
- Letta: letta.com/blog/benchmarking-ai-agent-memory, letta.com/blog/sleep-time-compute, letta.com/blog/memory-blocks
- Benchmark disagreements: mem0.ai/blog/state-of-ai-agent-memory-2026; DolphinBench, arXiv 2609.24971; MemDelta, arXiv 2606.29914
- Our own measurements: [memory-and-learning.md §7](memory-and-learning.md)
