# Cognee vs LLM Wiki: retrieval and answers (2026-12-01)

Same 20 questions (`evals/tutor-retrieval.json`), same six source files (the Tutor project: History of India, the Agilitas MSA and PRD, two Northstar policy documents, and the Lucid Air car manual as a distractor), same models (OpenAI `gpt-6-luna`, `text-embedding-3-large`).

- **LLM Wiki, web app:** a fresh private project "Tutor eval" on the local llm-wiki-server. Files uploaded through the web app, converted to text and indexed by the server (1,187 passages). There are no wiki pages or knowledge-graph facts, because the full import was skipped to save model calls. Questions went through the web app's agent API (`/api/v1/agent`, with a personal key).
- **LLM Wiki, desktop:** the existing Tutor project, with a full wiki and knowledge graph.
- **Cognee 1.6.11:** run locally in single-user mode, on the same extracted text. It was tested twice: with its default passage size (about 17,000 characters) and with 1,500-token passages (about 6,000 characters, close to LLM Wiki's 5,800).

## Passage retrieval

A question counts as found at rank k when the k-th passage comes from the right document and contains the expected text.

| System | First hit | Top 3 | Top 5 | Top 10 | MRR | Median time |
|---|---|---|---|---|---|---|
| LLM Wiki web app (hybrid) | **0.80** | 0.90 | 0.95 | 0.95 | **0.860** | 750 ms |
| LLM Wiki desktop (hybrid with graph signal) | 0.70 | 0.90 | 0.95 | 0.95 | 0.813 | 670 ms |
| Cognee, matched size, keyword (BM25) | 0.75 | 0.95 | 1.00 | 1.00 | 0.854 | 260 ms |
| Cognee, matched size, vector | 0.60 | 0.90 | 0.95 | 0.95 | 0.752 | 590 ms |
| Cognee, default 17k-character passages, vector | 0.70 | 0.90 | 1.00 | 1.00 | 0.817 | 520 ms |

Cognee's default passages are three times larger, which makes "contains the text" easier. At a matched size its vector search is weaker than LLM Wiki's hybrid search, and its keyword search is about level.

## Answers (judged by hand)

| System | Correct of 20 | Median time |
|---|---|---|
| Cognee graph completion (matched size) | **19** | 3.3 s |
| Cognee hybrid completion (matched size) | 18 | 2.6 s |
| LLM Wiki desktop chat | 17 | 7.3 s |
| LLM Wiki web app chat | 16 | 5.6 s |

Where LLM Wiki lost answers:
- **MSA term end date (Q8):** LLM Wiki worked out "one year from 8 September 2026" instead of reading the stated dates. Cognee's graph had the stated start and end dates as facts.
- **Non-solicitation period (Q9):** the passage given to the chat model held the clause heading but not its text, so the model said it couldn't tell. Cognee answered correctly.
- **Customer Operations Manager (Q12):** the web app named the wrong person. The desktop app, which has wiki pages, was right.
- **Returns intelligence (Q13):** all four systems were vague; none named the ECM-03 requirement.

## What this means

- LLM Wiki's passage search is as good as Cognee's or better. Cognee doesn't need to replace it.
- Cognee's answers are better and faster for two reasons. Its graph stores exact facts, such as dates, amounts and durations, and its answer step reads those facts. LLM Wiki's chat sometimes gets a passage cut before the needed sentence.
- Cost: Cognee runs the model over every passage at import (about 2 to 4 minutes for these 1.2 MB). LLM Wiki's web-app index only computes embeddings (55 s), and its desktop wiki and graph import also uses the model.

Worth doing in LLM Wiki, in order:
1. **Fix the cut-off passages in chat.** When a passage holds only a heading, also include the next passage.
2. **Use knowledge-graph facts in answers.** Put the exact facts (dates, amounts, durations) next to the passages in the chat context. The graph already extracts them; the 0.1 ranking weight only reorders passages.
3. **Add BM25 keyword search** as its own ranked list in the hybrid merge. Cognee's keyword search was strong here.

## Reproducing

The scripts and raw results are in the session scratchpad, not in the repo. The LLM Wiki side uses this repo's `scripts/retrieval-eval.mjs`, which now accepts a personal `lwk_` key and `--project` to run against the web app:

```bash
LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… node scripts/retrieval-eval.mjs evals/tutor-retrieval.json --project <project id>
```
