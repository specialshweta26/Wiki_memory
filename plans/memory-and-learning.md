# Memory and learning (2026-12-01)

How to run every test and benchmark mentioned here: [evals/README.md](../evals/README.md).

What Agilitas-Mind now learns from use, how it is kept private, and how it is measured. These close the gaps listed against Cognee in [cognee-comparison.md](cognee-comparison.md).

## 1. Conversations become knowledge

- **The messages as written.** Every message given to the memory API, and everything a person writes in the app's chat, is kept word for word with its speaker, date and the message before it (`commands/conversation.rs`). It's searched by meaning and keywords next to memories: the memory search API returns `messages` beside `memories`, and chat includes relevant messages from earlier conversations. Memories hold the gist; the messages hold details the summary dropped.

- **Memories.** After each chat answer in the app, a background task extracts lasting facts from the exchange into the person's memories. The answer never waits for it.
  - The extractor writes facts about named people ("Caroline joined a support group"), not only about "the user".
  - Events get absolute dates: each message carries the day it was said, and "yesterday" or "next month" is resolved against it.
  - Duplicates are merged, and changed facts replace older ones with history kept (`commands/memory.rs`).
- **Graph facts.** What the person states also becomes knowledge-graph facts, with evidence pointing at the conversation (`conversations/<session id>`), extracted the same way as from documents (`knowledge_graph::learn_from_conversation`). Since 2026-12-05 this happens in every project, with or without a document graph (see [memory-graph-research.md](memory-graph-research.md)).
- **Who triggers it.** The app's chat sets `learn: true` on its requests. API and MCP callers opt in, so scripts and tests do not fill anyone's memory.

## 1b. Answering from memory

`POST /projects/{id}/memories/answer` {question, userId/agentId/runId, limit, plan} answers a question from memories and past messages (`commands/memory_answer.rs`). It's also the `answer` action of the `llm_wiki_memory` MCP tool.

1. **Several searches.** A question that combines several people, events or periods is split into up to three searches (one quick model call). The question's own search runs while that plan is made.
2. Each search covers memories and the messages as written. The results are merged by rank, so items found by several searches come first.
3. **Inference.** The answer may conclude what the evidence implies without stating it ("Likely not; her own struggles were why she chose counselling"). It says it doesn't know only when nothing relates.

## 2. Private by default on the hosted server

- Memories are always the signed-in person's.
- Graph facts and entities learned from a person's chat carry an access list with only that person (`acl`). Every graph read checks it: knowledge-graph search, the facts shown with answers, the Evidence graph screen and the agent API. Shared document facts have an empty list and are visible to everyone who can open the project.
- If a document later states the same fact, it becomes shared.
- On the desktop app (one local person) learned facts belong to the project.
- The agent API always acts as the key's owner, whatever `userId` a request sends.

## 3. Session memory

Facts learned earlier in the current conversation are always included in the chat context, under "Learned earlier in this conversation", even after the turns that taught them leave the 12-message history window (`memory::session_memories`).

## 4. Feedback on answers

- 👍 and 👎 under each answer (hover the answer), with an optional comment on 👎. Anyone who can read a project can rate.
- Each rating is stored with the question and its embedding, the answer, and the passages it used (`commands/feedback.rs`, table `llmwiki_answer_feedback`).
- **Ranking:** for a later question at least 0.85 similar in meaning to a rated one, passages behind liked answers score up to 25% higher and those behind disliked answers up to 25% lower.
- **Review:** owners, editors and admins see rated answers in the admin console (Answers tab), filtered to 👎 by default, with the person's comment and the sources used.

## 5. "What changed?" questions

Questions such as "What changed in December 2026?", "What's new since 1 November 2026?" or "How does the update differ from the baseline?" get a dated changes summary ahead of the passages (`commands/changes.rs`):

- newer document versions and the sections of the older version they replace or confirm (for example Northstar Update v2.0, effective 2026-12-01, replacing seven sections of the v1.0 baseline);
- re-imports of the same file, with sections added, changed and removed.

Periods are read from the question: a year, a month and year, "since" or "before" a date, or a range between two dates.

## 6. Custom graph models (ontologies)

A project can define its own graph model in `ontology.json` at its root:

```json
{
  "entityTypes": [{ "name": "customer", "description": "A company that buys from us" }, { "name": "sku" }],
  "relations": [{ "name": "signed contract", "description": "customer signed a contract" }],
  "instructions": "Record contract values with their currency."
}
```

Its entity types join the built-in ones, its relations become preferred predicates, and its instructions are added to the extraction prompt. Editing the file makes the next graph build re-extract every passage with the new model.

## 6b. Event time, history and recency (2026-12-03)

Following the gap analysis against Mem0's memory-management guide, three changes to `commands/memory.rs`:

- **Event time apart from storage time.** Memories get `observed_at` (when it was said) and `valid_from` (when it became true); messages get `observed_at`. Callers send `timestamp` (unix seconds, as Mem0 does, or any date) or `observedAt`; without one, a leading `[date]` on a message is used, else now. The extractor returns a `date` for each memory, which becomes `valid_from`. The answer step shows each memory with that date.
- **Replaced memories stay searchable.** A replaced memory is still closed, but `valid_to` is now when its replacement became true (never before the old one started), not when the row changed. Search takes `includeReplaced`: `true` includes them at 0.6× their score (full score when the question asks about the past), `false` never, absent includes them only for questions about the past ("before", "used to", "changed", a year). The answer step always includes them and marks each "(no longer current since …)". Storage stays add-only in spirit: extraction never overwrites or deletes; it only adds and links.
- **Recency.** Each search stamps the memories it returns (`last_accessed_at`, `access_count`). Ranking multiplies relevance by a factor from 1.2× (used today) down to 0.8× (idle for months, 30-day time constant). Preferences, procedures and corrections are never dampened. Candidates are re-ranked before the cut to `limit`, so a recent memory can move up into the results.

Schema changes are `ADD COLUMN IF NOT EXISTS`, so existing databases upgrade on start; older rows fall back to `created_at` for both dates. Manual edits still overwrite text in place (history keeps the old text); making them a new version is a follow-up.

## 6c. Entities, profiles, trust, async adds, expiry and budgets (2026-12-03)

The rest of the gap analysis (items 4–10), in `commands/memory.rs`, `memory_profile.rs` and `memory_events.rs`:

- **Entity signal.** Memories store `entities` (lowercased names): the extractor names who and what each memory is about, and the content's own names are always added (`memory::entity_keys`, the name finder the answer step already used). Search fuses a third ranked list, memories sharing names with the query, with the vector and keyword lists. A duplicate's CONFIRM merges new names into the existing memory.
- **Contradictions beyond the top 10.** Before extraction the model now sees the 10 most similar memories plus up to 10 more about the people and things the new messages name, so "Caroline left Acme" finds "Caroline works at Acme" even when it is not among the closest matches.
- **Trust in ranking.** Stated memories (confidence 0.9) rank at 1.08×, inferred ones (0.6) at 1.02×; corrections ×1.1 more.
- **Profile.** `GET …/memories/profile?userId=…` folds the scope's current memories (up to 300) into a Markdown profile (Who, Work and projects, People, Preferences and standing instructions, Plans, Recent events). It is cached with a fingerprint of those memories and rebuilt by the model only on the next read after one changes (`refresh=true` forces it). Delete-all drops the cached profile.
- **Async add.** `POST …/memories` with `async: true` answers at once with `eventId` and status PENDING; `GET …/memories/events/{id}` reports SUCCEEDED with the usual results, or FAILED with the error. Only the event's owner can read it; finished events are kept 7 days.
- **Default expiry per kind**, opt-in: `LLM_WIKI_MEMORY_TTL={"project_context": 180}` (days). Unset, nothing expires by default — hiding memories silently is worse than keeping them.
- **Search budget and reranker.** `maxTokens` caps the returned text (≈4 characters per token; memories first, then messages, best first, the best item always kept). `rerank: true` reorders the best 40 memories with the configured reranker, blending its order into the scores (its top item gains up to 2×).

Not done: running LongMemEval and BEAM (gap 11), and making manual edits a new version.

## 7. Measuring memory: LoCoMo

`scripts/memory-benchmark/locomo.py` runs the public LoCoMo benchmark through the memory API:
1. Feed each conversation session to `POST /memories` (the model extracts memories).
2. Answer each question from `POST /memories/search`.
3. Have the model judge each answer against the reference: the "J" score Mem0 and Cognee report.

Category 5 (adversarial) is skipped, as usual. Results on the first two conversations (233 questions), with `gpt-6-luna`:

| Run | Multi-hop (43) | Time (63) | Open-domain (13) | Single-hop (114) | Overall |
|---|---|---|---|---|---|
| Before: facts about "the user" only, no dates | 0.163 | 0.048 | 0.308 | 0.289 | **0.202** |
| Named people and absolute dates, a whole session per call | 0.256 | 0.635 | 0.462 | 0.500 | **0.489** |
| Same, 8 messages per call (closer to the app, which learns per exchange) | 0.372 | 0.698 | 0.385 | 0.596 | **0.571** |
| Plus the messages kept as written and searched next to memories | 0.558 | 0.921 | 0.462 | 0.833 | **0.785** |
| Plus the product's answer step: several searches per question, and inference (`--product`) | 0.605 | 0.937 | 0.615 | 0.842 | **0.811** |

**All ten conversations (1,540 questions), the same scope as published results:**

| Multi-hop (282) | Time (321) | Open-domain (96) | Single-hop (841) | **Overall** |
|---|---|---|---|---|
| 0.610 | 0.857 | 0.615 | 0.906 | **0.823** |

- Per conversation, scores range from 0.78 (conv-42) to 0.88 (conv-41).
- 272 answers were wrong; only 19 of them said the answer wasn't known. Most errors are now wrong or partial combinations, especially on multi-hop questions.
- The median answer, including the planning call, takes 4.9 s.
- Reference points (vendors' own figures): Cognee 0.91, Mem0 about 0.67.

**Cognee on the same benchmark, same models, same judge** (`scripts/memory-benchmark/locomo_cognee.py`). Each conversation was loaded as a Cognee dataset (one document per session, dates on every message) and built with Cognee's defaults (`add` and `cognify`, version 1.6.11). Answers came from `cognee.search` on that dataset. Hybrid completion was Cognee's better mode on the first two conversations (0.837 against 0.682 for graph completion), so it ran on all ten.

| | Multi-hop (282) | Time (321) | Open-domain (96) | Single-hop (841) | **Overall** | Median answer |
|---|---|---|---|---|---|---|
| **Agilitas-Mind** | 0.610 | **0.857** | **0.615** | **0.906** | **0.823** | 4.9 s |
| Cognee, hybrid completion | **0.613** | 0.819 | 0.521 | 0.886 | 0.799 | **2.3 s** |

**After removing the planning call and widening list questions** (all ten conversations): **0.818** overall (multi-hop 0.606, time 0.875, open-domain 0.573, single-hop 0.895), median answer **3.2 s** (was 4.9 s). Accuracy is unchanged within noise, and answers are 35% faster; Cognee answers in 2.3 s.

Of the questions both systems answered (first comparison), 1,143 were right in both, 114 only in Agilitas-Mind, 78 only in Cognee, and 194 in neither. Agilitas-Mind is ahead on time, inference and single-fact questions; Cognee is level on multi-hop and twice as fast. On these settings Cognee scores 0.80, not its published 0.91, which comes from its own setup and judge.

Memory search takes about 0.7 to 0.9 s (median); the full answer step about 4 s (median 4.3 s, including the planning call). With the raw messages, answers that said "the memories don't say" fell from 51 to 5 of 233. Giving each answer 40 memories instead of 20 made no difference (0.571).

Next steps that would likely raise the score further:
- run the extraction with more context (the previous session's summary);
- link memories to the knowledge graph for multi-hop questions;
- a re-ranker over the merged memories and messages before answering;
- for list-style questions ("what activities has she done?"), retrieve more and include the messages around each hit: Cognee's wins are mostly these;
- answer faster: now 3.2 s against Cognee's 2.3 s (was 4.9 s).

Re-run:

```bash
LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… LLM_API_KEY=… \
  python3 scripts/memory-benchmark/locomo.py locomo10.json --project <project id> --convs 2 --batch 8
```

## Checks after these changes

- The 20 Tutor questions in the web app: right passage first 80%, MRR 0.863 (unchanged); median answer time 3.9 s.
- One answer came back in Indonesian once; three re-runs of the same question answered in English.
