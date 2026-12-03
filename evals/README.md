# Evaluation and benchmarking guide

How Agilitas-Mind's search, answers and memory are measured, how to run every test, how to compare fairly with other systems, and what the results have been so far.

**Contents**
1. [Principles](#1-principles)
2. [What is measured](#2-what-is-measured)
3. [Metrics](#3-metrics)
4. [Setup](#4-setup)
5. [Suite A: passage retrieval](#5-suite-a-passage-retrieval)
6. [Suite B: chat answers](#6-suite-b-chat-answers)
7. [Suite C: memory (LoCoMo)](#7-suite-c-memory-locomo)
8. [Comparing with another system (Cognee)](#8-comparing-with-another-system-cognee)
9. [Automated tests](#9-automated-tests)
10. [Fairness checklist](#10-fairness-checklist)
11. [Reporting a result](#11-reporting-a-result)
12. [Results so far](#12-results-so-far)
13. [Lessons and pitfalls](#13-lessons-and-pitfalls)
14. [Extending the suites](#14-extending-the-suites)

---

## 1. Principles

- **Measure the product, not a prompt in a test script.** When a test asks for an answer, the answer comes from the product's own API (`/chat`, `/memories/answer`). Test scripts only collect results and judge them.
- **Change one thing at a time.** Re-run the same suite on the same data after each change, and say what changed.
- **Compare like with like.** Two systems are compared only on the same data, the same chat and embedding models, and the same judge. Published vendor numbers are context, not comparisons.
- **Report what failed.** Errors, retries, re-runs and anything left untested go in the report.
- **Never commit keys or answers that contain private data.** Keys come from the environment. Results stay out of the repository except as summary numbers in documents.

## 2. What is measured

| Layer | Question it answers | Suite | Script |
|---|---|---|---|
| Passage retrieval | Does search put the passage that answers the question near the top? | A | `scripts/retrieval-eval.mjs` |
| Chat answers | Is the chat's answer correct, and how long does it take? | B | `scripts/answer-eval.mjs` |
| Memory | Can the system remember long conversations and answer about them? | C | `scripts/memory-benchmark/locomo.py` |
| Comparison | How does another system do on the same suite? | A, B, C | `scripts/memory-benchmark/locomo_cognee.py` (memory); see §8 for documents |
| Correctness of code | Do the pieces behave as designed (privacy, ranking rules, parsing)? | Tests | `cargo test`, `npm test`, MCP tests |

## 3. Metrics

**Passage retrieval (suite A)**
- A question is **found at rank k** when the k-th passage returned comes from the case's `source` (a substring of the path or title) and contains the case's `text`.
- **recall@k** is the share of questions found at rank k or better (reported for k = 1, 3, 5, 10). "Right passage first" is recall@1.
- **MRR** (mean reciprocal rank) is the average of 1/rank, counting 0 when not found in the top 10. It rewards being near the top, not just present.
- **Latency** is the median search time.
- Knowledge-graph summaries are excluded from ranking; only passages count.

**Chat answers (suite B)**
- The script records whether the answer contains the expected text. This is only a quick signal: it misses correct answers in other words ("Vikramashila" for "Vikramasila", "dhamma" for "dharma") and can pass a wrong answer that mentions the right words.
- **Report answers judged by hand** (or by a model judge, as in suite C): correct, partially correct (counts as wrong), or wrong. Say who judged.
- **Latency:** median and slowest answer, measured end to end through the API.

**Memory (suite C), the "J score"**
- For each question, a model judge compares the generated answer with the reference answer and labels it CORRECT or WRONG.
- The judge is told to be generous: the same thing in other words, a longer answer, or another date format still counts as correct.
- The J score is the share labelled CORRECT, reported per category and overall. This is the metric Mem0 and Cognee publish.
- LoCoMo's categories: 1 multi-hop, 2 time (temporal), 3 open-domain (inference), 4 single-hop. Category 5 (adversarial) is excluded, as in published results.
- The judge prompt is `JUDGE_PROMPT` in `scripts/memory-benchmark/locomo.py`; the judge model is `LLM_MODEL` (default `gpt-6-luna`).

## 4. Setup

1. **Run the system under test.**
   - Hosted web app: `scripts/run-local-server.sh` (port 8080) and `scripts/run-local-worker.sh` for imports.
   - Desktop app: its local API on port 19828, enabled in Settings → API + MCP.
2. **Get a key.**
   - Web app: account badge → **API keys for agents** → Create key (`lwk_…`). The key acts as you, and sees only projects you can open.
   - Desktop: the API token from Settings → API + MCP.
3. **Find the project id:** `GET /api/v1/agent/projects` (web app) or `GET /api/v1/projects` (desktop).
4. **Environment variables:**

   | Variable | Used by | Meaning |
   |---|---|---|
   | `LLM_WIKI_API_BASE_URL` | all scripts | `http://127.0.0.1:8080` (web app) or `http://127.0.0.1:19828` (desktop) |
   | `LLM_WIKI_API_TOKEN` | all scripts | the key; an `lwk_` key selects the web app's agent routes |
   | `LLM_WIKI_API_PREFIX` | A, B | override the route prefix (`/api/v1/agent` or `/api/v1`) |
   | `LLM_API_KEY` | C | OpenAI key for the judge (and the script-side answer mode) |
   | `LLM_MODEL` | C | judge model, default `gpt-6-luna` |
   | `LLM_WIKI_TEST_PG_URL` | Postgres tests | a disposable test database, never one holding real data |

5. **Keep test data apart.** Use dedicated projects ("Tutor eval", "Memory benchmark") so test memories and ratings never mix with real use.

## 5. Suite A: passage retrieval

**Data:** `evals/tutor-retrieval.json`. Each case has a question `q`, the `source` it must come from, and a `text` the passage must contain. Twenty questions over six documents: a history textbook, an MSA contract, a product PRD, two versions of a policy document, and a car manual as a distractor.

**Run against the web app:**

```bash
LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… node scripts/retrieval-eval.mjs evals/tutor-retrieval.json --project <project id> --json results.json
```

**Run against the desktop app** (the suite's `project` path is used when `--project` is omitted):

```bash
LLM_WIKI_API_TOKEN=<desktop token> node scripts/retrieval-eval.mjs evals/tutor-retrieval.json
```

**Options:** `--top N` (passages considered, default 10); `--max-chars N` (evidence budget, default 24000); `--min-recall5 0.8` (exit non-zero below it, for CI).

**Reading the output:** each line shows ✓ (found first), `@k` (found at rank k) or ✗ (not in the top 10), with the top passage for misses. Look at misses first: is the right passage absent, ranked low, or cut before the expected text?

**Before reporting:** run the suite twice. Ranking is deterministic for a fixed index, but embeddings and the graph build involve model calls.

## 6. Suite B: chat answers

```bash
LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… node scripts/answer-eval.mjs evals/tutor-retrieval.json --project <project id> --out answers.json
```

**Judging by hand**, per answer:
- **Correct:** states the expected fact. Spelling variants and extra correct detail are fine.
- **Wrong:** a different or missing fact, a refusal, or only vaguely related content.
- **Note**, but don't count, citation format and tone.
- Where the expected text is debatable (for example "the term ends 13 September 2027" when the contract and its statement of work give different dates), note how you judged it.

**Watch for:** answers in the wrong language, very slow outliers (report the slowest), and errors. Re-run one-off failures (three times) before calling them a regression.

## 7. Suite C: memory (LoCoMo)

**Dataset:** LoCoMo, from <https://github.com/snap-research/locomo> (`data/locomo10.json`, about 2.8 MB). It has 10 long two-person conversations with 19 to 32 dated sessions each, and 1,986 questions, of which 1,540 are in categories 1 to 4. Download it into a folder outside the repository.

**Use a dedicated project.** Create one (for example "Memory benchmark") so benchmark memories never reach anyone's chats. Each conversation is scoped by `runId = locomo-<sample id>`.

**What the script does**
1. **Ingest:** each session's messages go to `POST /projects/{id}/memories` with `infer: true`, each message prefixed with its session date. The server extracts memories and keeps the messages as written.
2. **Answer:**
   - with `--product`, through `POST /projects/{id}/memories/answer` (the product's own answer step);
   - without it, the script searches memories and messages and asks the model itself (useful for experiments, not for reporting).
3. **Judge:** each answer against the reference, as in §3.

**Typical commands**

```bash
export LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_… LLM_API_KEY=…
D=locomo10.json; P=<project id>

# Quick check: two conversations (233 questions), ingest and answer
python3 scripts/memory-benchmark/locomo.py $D --project $P --convs 2 --batch 8 --product

# Full run: all ten conversations, ingesting four at a time
python3 scripts/memory-benchmark/locomo.py $D --project $P --convs 10 --batch 8 --ingest-workers 4 --product --workers 6 --out full.json

# Answer again without re-ingesting (after a change to search or answering)
python3 scripts/memory-benchmark/locomo.py $D --project $P --convs 10 --skip-ingest --product --workers 6 --out full.json

# Resume after a failed ingest: load only conversation 8 (index 7), then answer all
python3 scripts/memory-benchmark/locomo.py $D --project $P --convs 8 --ingest-from 7 --batch 8 --ingest-only
```

**Options**

| Option | Meaning |
|---|---|
| `--convs N` | first N conversations (2 for iteration, 10 for reporting) |
| `--batch N` | messages per memory call. Use 8: the app learns per exchange, and whole sessions lose detail |
| `--ingest-workers N` | conversations ingested at once (each stays in order) |
| `--ingest-from I`, `--ingest-only`, `--skip-ingest` | resume and re-answer without re-loading |
| `--product` | answer with the server's `memories/answer` (report these numbers) |
| `--no-plan` | with `--product`: one search per question, no per-name searches |
| `--limit N` | memories and messages per question (default 20; list questions get twice as many) |
| `--workers N` | questions answered at once |

**Starting over:** delete a conversation's memories and messages with `DELETE /api/v1/agent/projects/{id}/memories?runId=locomo-<sample id>`. Re-ingest after any change to extraction or to how messages are stored.

**Cost and time** (with `gpt-6-luna` and `text-embedding-3-large`):

| Step | Model calls | Time |
|---|---|---|
| Ingesting all ten | about 750 extraction calls (5,882 messages ÷ 8) | about 50 minutes, four at a time |
| Answering all 1,540 | 1,540 answers and 1,540 judge calls | about 20 to 30 minutes, six at a time |
| Two conversations | about 100 extraction calls, 466 answer and judge calls | about 15 minutes |

**Iterate on two conversations, report on ten.** Two-conversation scores have been within about 2 points of the ten-conversation scores, but a change that gains on two can be flat on ten.

**BEAM** (100,000 to 10 million token conversations; Cognee publishes 0.79 on BEAM 100K) is not run yet. The same three steps apply. Add a runner beside `locomo.py` that loads the conversations through the same memory API and judges with the same judge.

## 8. Comparing with another system (Cognee)

**Install it apart from the project:** a separate Python environment (for example `uv venv --python 3.12` in a scratch folder, then `uv pip install cognee`; tested with 1.6.11), with its data folders pointed at scratch space.

**Configure it like Agilitas-Mind:** the same chat model (`LLM_MODEL=openai/gpt-6-luna`) and embedding model (`EMBEDDING_MODEL=openai/text-embedding-3-large`, `EMBEDDING_DIMENSIONS=3072`). Use single-user mode (`ENABLE_BACKEND_ACCESS_CONTROL=false`) and `CACHING=false`. Set `SYSTEM_ROOT_DIRECTORY` and `DATA_ROOT_DIRECTORY` to scratch folders.

**Memory (LoCoMo):**

```bash
# in the Cognee environment, with the variables above and LLM_API_KEY
python scripts/memory-benchmark/locomo_cognee.py ingest locomo10.json --convs 10 --parallel 3
python scripts/memory-benchmark/locomo_cognee.py answer locomo10.json --convs 2 --mode GRAPH_COMPLETION --out g.json
python scripts/memory-benchmark/locomo_cognee.py answer locomo10.json --convs 2 --mode HYBRID_COMPLETION --out h.json
python scripts/memory-benchmark/locomo_cognee.py answer locomo10.json --convs 10 --mode <better mode> --out cognee10.json
```

**How the runner works:**
- **Loading:** each conversation becomes one Cognee dataset. Each session becomes one document, with the session date on every message, built with Cognee's defaults (`add` and `cognify`).
- **Answering:** `cognee.search` with the chosen mode on that conversation's dataset.
- **Judging:** the runner imports the judge from `locomo.py`, so both systems are judged identically.
- **Choosing the mode:** try Cognee's main modes on two conversations, and report its best.

**Documents (suites A and B):**
- Give the other system the same extracted text Agilitas-Mind indexed (`raw/sources/.cache/*.txt`), so PDF parsing doesn't decide the result.
- Score its passage search with the same rank rule.
- Compare at matched passage sizes as well as at its default. Larger passages make "contains the expected text" easier: Cognee's default passages were about 17,000 characters, against Agilitas-Mind's 5,800.

## 9. Automated tests

Run these before any benchmark, and after every change:

```bash
cd src-tauri && cargo test --lib                     # unit tests (Rust)
LLM_WIKI_TEST_PG_URL=postgres://localhost/<test db> cargo test --lib knowledge_graph:: -- --ignored --test-threads=1
LLM_WIKI_TEST_PG_URL=postgres://localhost/<test db> cargo test --lib source_index:: -- --ignored --test-threads=1
LLM_WIKI_TEST_PG_URL=postgres://localhost/<test db> cargo test --lib memory:: -- --ignored --test-threads=1
LLM_WIKI_TEST_PG_URL=postgres://localhost/<test db> cargo test --lib conversation:: -- --ignored --test-threads=1
cd .. && npm run test:mocks && npx tsc --noEmit -p .  # frontend
cd mcp-server && npm test                             # MCP server
```

- The Postgres tests are marked `#[ignore]` and need `LLM_WIKI_TEST_PG_URL`. Point it at a **disposable** database: the tests write rows and clean them up.
- Pass one name filter per `cargo test` run.
- Tests worth knowing:
  - `conversation_facts_are_private_to_their_person`: one person's chat facts never reach another;
  - `keeps_and_finds_messages_per_person`: messages are kept and searched per person;
  - `seed_window_keeps_the_match_and_grows_after_it_first`: passage trimming keeps the match;
  - `wording_only_fact_matches_need_two_words`: graph-fact relevance;
  - `project_ontology_shapes_extraction`: custom graph models;
  - `recognises_list_questions` and `splits_questions_that_name_several_people`: memory answer planning.
- `npm run test:llm` runs tests against fake model servers that need local network access. Six of them fail in this environment with or without recent changes; they're not counted.

## 10. Fairness checklist

Before publishing a comparison, confirm each line:

- [ ] Same dataset, same questions, same categories excluded.
- [ ] Same chat and embedding models for both systems; same judge prompt and judge model.
- [ ] Each system used through its own normal pipeline, on its defaults or its best documented mode (and the choice reported).
- [ ] The same evidence budget, or the difference stated (for example passage sizes).
- [ ] Product answers, not a test-script prompt, for the system you build.
- [ ] Errors and retries counted; failed runs re-run and reported.
- [ ] Vendor figures quoted as theirs, with their setup, not mixed into your table as if measured.
- [ ] Results reproducible from scripts in the repository, with commands in the report.

## 11. Reporting a result

Record results in `plans/` (for example `plans/memory-and-learning.md`, `plans/cognee-comparison.md`), using this shape:

```markdown
### <Suite> — <change being measured> (<date>)
- System: <commit>, web app / desktop, models <chat>/<embedding>
- Data: <suite file or dataset>, <how many questions>
- Command: <exact command>
| Category | Before | After |
|---|---|---|
| ... | ... | ... |
- Median / slowest time: ...
- What changed: ...
- Wins / losses question by question: ...
- Not covered / caveats: ...
```

## 12. Results so far

**Passage retrieval (suite A, 20 questions)**

| Date | System | Right passage first | MRR |
|---|---|---|---|
| 2026-11-30 | Desktop, graph weight 1.0 | 0.65 | 0.767 |
| 2026-11-30 | Desktop, graph weight 0.1 | 0.70 | 0.812 |
| 2026-12-01 | Web app, after full import | **0.80** | **0.863** |
| 2026-12-01 | Cognee 1.6.11, matched passage size, keyword (BM25) | 0.75 | 0.854 |
| 2026-12-01 | Cognee 1.6.11, matched passage size, vector | 0.60 | 0.752 |

**Chat answers (suite B, 20 questions, judged by hand)**

| Date | System | Correct | Median time |
|---|---|---|---|
| 2026-12-01 | Web app, sources only | 16 | 5.6 s |
| 2026-12-01 | Web app, after the passage fix and full import | 19 | 5.6 s |
| 2026-12-01 | Web app, one model call and one embedding per question | 19 | **3.8 s** |
| 2026-12-01 | Cognee 1.6.11, graph completion, matched passage size | 19 | 3.3 s |

**Memory (suite C, LoCoMo J score)**

| Stage | Questions | Multi-hop | Time | Open-domain | Single-hop | **Overall** | Median answer |
|---|---|---|---|---|---|---|---|
| Facts about "the user" only | 233 | 0.163 | 0.048 | 0.308 | 0.289 | 0.202 | |
| Named people, absolute dates | 233 | 0.256 | 0.635 | 0.462 | 0.500 | 0.489 | |
| 8 messages per call | 233 | 0.372 | 0.698 | 0.385 | 0.596 | 0.571 | |
| Messages kept as written | 233 | 0.558 | 0.921 | 0.462 | 0.833 | 0.785 | |
| Product answer step (several searches, inference) | 233 | 0.605 | 0.937 | 0.615 | 0.842 | 0.811 | 4.3 s |
| Same, all ten conversations | 1,540 | 0.610 | 0.857 | 0.615 | 0.906 | **0.823** | 4.9 s |
| **Cognee 1.6.11 hybrid, all ten, same judge** | 1,540 | 0.613 | 0.819 | 0.521 | 0.886 | **0.799** | 2.3 s |
| No planning call; more evidence for list questions | 233 | 0.628 | 0.952 | 0.923 | 0.833 | 0.833 | 2.9 s |
| **Same, all ten conversations** | 1,540 | 0.606 | 0.875 | 0.573 | 0.895 | **0.818** | **3.2 s** |

The last change made answers 35% faster (4.9 s → 3.2 s on all ten) with accuracy unchanged within noise (0.823 → 0.818). Its gains on two conversations (0.811 → 0.833) did not hold on all ten, which is why ten-conversation runs are the ones to report. Against Cognee on the same 1,540 questions: 1,139 right in both, 111 only Agilitas-Mind, 82 only Cognee, 197 neither.

Vendors' own LoCoMo figures, for context only (different setups and judges): Cognee 0.91, Mem0 about 0.67.

## 13. Lessons and pitfalls

- **"Contains the expected text" flatters large passages.** Compare at matched sizes, or judge answers instead.
- **Exact-text checks on answers are unreliable.** Judge by hand or with a model judge.
- **A summary is lossy.** Extracted memories alone scored 0.57 on LoCoMo; keeping the messages as written raised it to 0.79. Half the earlier errors were details never stored.
- **Measure where the time goes before optimising.** A planning model call ran for every question but helped only some; removing it cut the median answer from 4.9 to 3.2 seconds on all ten conversations, with accuracy unchanged.
- **Gains on a two-conversation sample can vanish on ten.** More evidence for list questions looked like +2 points on two conversations and was flat on ten.
- **Dropped connections happen on long runs.** The scripts retry model failures with growing waits (up to six attempts) and can resume from a given conversation.
- **Cognee's local stores aren't safe for parallel first use.** Load one conversation first, so its default user exists, then the rest in parallel.
- **Graph signals can vouch for themselves.** A fact must be backed by a passage the question's own text or meaning found, not one the graph suggested.
- **Restart the server after building.** The benchmark uses the running server; a new build changes nothing until it restarts. Don't restart during a run.
- **Answers in the wrong language** happened once in about 60 answers and didn't repeat in three re-runs. Report such cases, but don't chase single occurrences.

## 14. Extending the suites

- **New retrieval or answer cases:** add objects to `evals/tutor-retrieval.json` (or a new suite file with the same shape): `{"q": "...", "source": "<file name part>", "text": "<exact words the right passage contains>"}`. Choose `text` that only the right passage contains. Cover every document, and include questions whose answer changed between versions.
- **New projects:** a suite file's `project` is a path for the desktop; pass `--project <id>` for the web app.
- **New memory benchmarks** (BEAM, LongMemEval): add a runner beside `locomo.py`. Reuse its `api`, `chat` and `JUDGE_PROMPT`, keep the dataset outside the repository, and record results as in §11.
- **New comparison systems:** add a runner beside `locomo_cognee.py`. Use the same data preparation, the system's own pipeline and defaults, and the imported judge.
