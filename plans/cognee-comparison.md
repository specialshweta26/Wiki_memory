# Cognee vs Agilitas-Mind: retrieval and answers (2026-12-01)

Same 20 questions (`evals/tutor-retrieval.json`), same six source files (the Tutor project: History of India, the Agilitas MSA and PRD, two Northstar policy documents, and the Lucid Air car manual as a distractor), same models (OpenAI `gpt-6-luna`, `text-embedding-3-large`).

- **Agilitas-Mind, web app:** a fresh private project "Tutor eval" on the local llm-wiki-server. Files uploaded through the web app, converted to text and indexed by the server (1,187 passages). There are no wiki pages or knowledge-graph facts, because the full import was skipped to save model calls. Questions went through the web app's agent API (`/api/v1/agent`, with a personal key).
- **Agilitas-Mind, desktop:** the existing Tutor project, with a full wiki and knowledge graph.
- **Cognee 1.6.11:** run locally in single-user mode, on the same extracted text. It was tested twice: with its default passage size (about 17,000 characters) and with 1,500-token passages (about 6,000 characters, close to Agilitas-Mind's 5,800).

## Passage retrieval

A question counts as found at rank k when the k-th passage comes from the right document and contains the expected text.

| System | First hit | Top 3 | Top 5 | Top 10 | MRR | Median time |
|---|---|---|---|---|---|---|
| Agilitas-Mind web app (hybrid) | **0.80** | 0.90 | 0.95 | 0.95 | **0.860** | 750 ms |
| Agilitas-Mind desktop (hybrid with graph signal) | 0.70 | 0.90 | 0.95 | 0.95 | 0.813 | 670 ms |
| Cognee, matched size, keyword (BM25) | 0.75 | 0.95 | 1.00 | 1.00 | 0.854 | 260 ms |
| Cognee, matched size, vector | 0.60 | 0.90 | 0.95 | 0.95 | 0.752 | 590 ms |
| Cognee, default 17k-character passages, vector | 0.70 | 0.90 | 1.00 | 1.00 | 0.817 | 520 ms |

Cognee's default passages are three times larger, which makes "contains the text" easier. At a matched size its vector search is weaker than Agilitas-Mind's hybrid search, and its keyword search is about level.

## Answers (judged by hand)

| System | Correct of 20 | Median time |
|---|---|---|
| Cognee graph completion (matched size) | **19** | 3.3 s |
| Cognee hybrid completion (matched size) | 18 | 2.6 s |
| Agilitas-Mind desktop chat | 17 | 7.3 s |
| Agilitas-Mind web app chat | 16 | 5.6 s |

Where Agilitas-Mind lost answers:
- **MSA term end date (Q8):** Agilitas-Mind worked out "one year from 8 September 2026" instead of reading the stated dates. Cognee's graph had the stated start and end dates as facts.
- **Non-solicitation period (Q9):** the passage given to the chat model held the clause heading but not its text, so the model said it couldn't tell. Cognee answered correctly.
- **Customer Operations Manager (Q12):** the web app named the wrong person. The desktop app, which has wiki pages, was right.
- **Returns intelligence (Q13):** all four systems were vague; none named the ECM-03 requirement.

## After the fix and a full import (same day)

Two changes, then the same 20 questions on the web-app project:
1. **Passage fix (commit b87ac2f):** a long passage group used to be cut from its start, so the chunk that matched could be dropped. The non-solicitation clause reached the model as a bare heading. Groups now keep the matching chunk whole and grow around it.
2. **Full import in the web app:** all six files were imported by the server's worker in 31 minutes. That produced 117 wiki pages and a knowledge graph of 1,640 entities and 3,280 facts. While doing this, a queue bug was found and fixed: a stalled job whose file had been queued again blocked every claim.

| System | Correct answers of 20 | Median time | First hit | MRR |
|---|---|---|---|---|
| **Agilitas-Mind web app, after fix and full import** | **19** | 5.6 s | 0.80 | 0.863 |
| Cognee graph completion | 19 | 3.3 s | 0.60 (vector) / 0.75 (BM25) | 0.752 / 0.854 |
| Cognee hybrid completion | 18 | 2.6 s | | |
| Agilitas-Mind desktop (older build) | 17 | 7.3 s | 0.70 | 0.813 |
| Agilitas-Mind web app, before (sources only) | 16 | 5.6 s | 0.80 | 0.860 |

- Q9 (non-solicitation) is now right, because of the passage fix.
- Q12 (Customer Operations Manager) is now right, because of the wiki pages.
- Q8 (MSA term) gives both the MSA's one-year term and the statement of work's dates (to 13 September 2027).
- Q13 (returns intelligence) is still vague, as it is for every system.

Agilitas-Mind now matches Cognee on answers and finds passages better. Cognee is still about 2 seconds faster per answer; Agilitas-Mind's chat runs a wiki search and a source search before answering.

## Latency and graph relevance (same day, later)

- **One model call per question.** Standard chat used to ask the model which searches to run (about 2 to 3 s), search, then ask it again for the answer. It now runs the wiki and source searches first, as Faithful mode always did, and makes one model call. The model can still search again if it needs more. Questions about the assistant's skills or tools, very short messages, explicit skills and shell commands still let the model plan.
- **One embedding per question.** The wiki search and the source search each embedded the same question; recent query embeddings are now reused (10 minutes, 256 entries). The source search went from about 0.9 s to 0.2 s.
- **Graph facts that fit the question.** A vague question ("planning for tanhoe january trip") had shown history facts about Mohenjodaro: one shared word matched a fact, and the graph's own suggested passages vouched for it. Facts matched by wording alone now need two words of the question, and only passages found by the question's text or meaning can back a fact. Facts are also matched by meaning: facts extracted from the passages closest to the question are shown, when those passages are close (cosine distance at most 0.70).

| | Agilitas-Mind web app now | Cognee (best mode) |
|---|---|---|
| Correct answers of 20 | **19** | 19 |
| Median answer time | 3.8 s (was 5.6 s) | 2.6 s (hybrid) / 3.3 s (graph) |
| Slowest answer | 5.8 s | not measured |
| Right passage first | **80%** (MRR 0.863) | 75% (BM25), 60% (vector) |
| Time to make a document searchable | 55 s for 1.2 MB (embeddings only); full wiki and graph 31 min | 2 to 4 min (graph extraction) |

The remaining time is mostly the one model call: about 3 s on a prompt of about 50,000 characters. Standard mode sends up to 40,000 characters of source passages.

## What this means

- Agilitas-Mind's passage search is as good as Cognee's or better. Cognee doesn't need to replace it.
- Cognee's answers are better and faster for two reasons. Its graph stores exact facts, such as dates, amounts and durations, and its answer step reads those facts. Agilitas-Mind's chat sometimes gets a passage cut before the needed sentence.
- Cost: Cognee runs the model over every passage at import (about 2 to 4 minutes for these 1.2 MB). Agilitas-Mind's web-app index only computes embeddings (55 s), and its desktop wiki and graph import also uses the model.

Worth doing in Agilitas-Mind, in order:
1. ~~**Fix the cut-off passages in chat.**~~ Done (b87ac2f).
2. **Knowledge-graph facts in answers:** already in place. Chat context includes graph facts whose evidence is in the retrieved passages, once a project has a graph (the full import builds one).
3. **Add BM25 keyword search** as its own ranked list in the hybrid merge. Cognee's keyword search was strong here.

## Reproducing

The scripts and raw results are in the session scratchpad, not in the repo. The Agilitas-Mind side uses this repo's `scripts/retrieval-eval.mjs`, which now accepts a personal `lwk_` key and `--project` to run against the web app:

```bash
LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… node scripts/retrieval-eval.mjs evals/tutor-retrieval.json --project <project id>
```

## Memory and learning (later the same day)

The memory gaps listed above are now built: learning from conversations (memories and private graph facts), session memory, answer feedback used in ranking, "what changed" questions, and per-project graph models. Agilitas-Mind memory scores 0.823 on LoCoMo (all ten conversations, 1,540 questions, J score), up from 0.202 at the start of the day. Run through the same script with the same models and judge, Cognee 1.6.11 scores 0.799 (hybrid completion; graph completion 0.682), though it answers twice as fast. Cognee publishes 0.91 and Mem0 about 0.67 from their own setups. See [memory-and-learning.md](memory-and-learning.md).


The evaluation and benchmarking guide, with commands for every run above, is [evals/README.md](../evals/README.md).
