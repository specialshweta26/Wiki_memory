# Memory benchmarks

Wiki_memory (Memoryx) against Mem0 (open source) and Cognee on two public
long-term memory benchmarks, run through the same harness with the same
models, prompts and context budget for every system.

## LongMemEval-S

Each question comes with a chat history of about 50 sessions between a user
and an assistant. The history is fed to the memory system; the question is
then answered only from what the system retrieves.

**Setup:** 48 questions, 8 for each of the 6 question types (seed 42, the
same questions in every run). GPT-5 answers and judges. Top 50 results,
16,000-character context budget, 2 messages per add call, session dates in
the content.

### Head to head (run lme3: same code, same day, same questions)

| Question type | Wiki_memory | Mem0 | Cognee |
|---|---|---|---|
| Single-session (user) | **100.0** | **100.0** | 75.0 |
| Single-session (assistant) | 37.5 | 50.0 | **100.0** |
| Single-session (preference) | **87.5** | **87.5** | **87.5** |
| Multi-session | **87.5** | 50.0 | 25.0 |
| Temporal reasoning | **87.5** | 62.5 | 62.5 |
| Knowledge update | 87.5 | **100.0** | 75.0 |
| **Overall** | **81.3** (39/48) | 75.0 (36/48) | 70.8 (34/48) |

### Wiki_memory over later versions (same 48 questions)

`assistant on` means the assistant's own replies are stored as memories too
(`wiki_assistant`). That setting fixed the weak "single-session (assistant)"
type above, where the question asks what the assistant said.

| Run | Assistant replies stored | User | Assistant | Preference | Multi-session | Temporal | Update | **Overall** |
|---|---|---|---|---|---|---|---|---|
| lme3 | no | 100 | 37.5 | 87.5 | 87.5 | 87.5 | 87.5 | **81.3** |
| lme4 | no | 100 | 37.5 | 100 | 75.0 | 100 | 87.5 | **83.3** |
| lme4 | yes | 100 | 100 | 87.5 | 62.5 | 75.0 | 87.5 | **85.4** |
| lme5 | yes | 100 | 100 | 87.5 | 75.0 | 75.0 | 87.5 | **87.5** |
| lme6 | yes | 87.5 | 100 | 87.5 | 75.0 | 75.0 | 87.5 | **85.4** |
| lme7 | no | 87.5 | 50.0 | 100 | 87.5 | 87.5 | 87.5 | **83.3** |
| lme7 | yes | 100 | 100 | 100 | 87.5 | 87.5 | 87.5 | **93.8** |
| lme8 (latest) | yes | 100 | 100 | 87.5 | 87.5 | 87.5 | 100 | **93.8** (45/48) |

Mem0 and Cognee were run only in lme3, so the 93.8 is Wiki_memory's later
version against their lme3 scores, not a same-day comparison.

## LoCoMo

10 long conversations, 1,540 questions (all questions in the four scored
categories). GPT-4o-mini answers and judges; top 100 results, 8,000-character
context budget.

| System | Single-hop | Multi-hop | Open-domain | Temporal | **Overall** | Latency p50 | Latency p95 |
|---|---|---|---|---|---|---|---|
| Wiki_memory | **94.5** | 90.1 | **83.3** | **88.5** | **91.8** | 614 ms | **884 ms** |
| Mem0 | 92.4 | **93.3** | 81.2 | 72.9 | 87.8 | **604 ms** | 7,904 ms |
| Cognee | 89.9 | 83.3 | 76.0 | 83.5 | 86.5 | 1,286 ms | 4,707 ms |

Latency is retrieval (search) time per question, on one machine.

## Read with care

- **LongMemEval here is a sample**: 48 of the 500 questions. One question is
  2.1 points, so differences of a question or two are within noise. The
  ranking is useful; the absolute numbers are not a full-benchmark score.
- Abstention questions (where the right answer is "the history doesn't say")
  were not in the sample.
- An LLM judges the answers (GPT-5 for LongMemEval, GPT-4o-mini for LoCoMo),
  with the harness's judge prompt.
- Mem0 is the open-source library with its default settings (backend `oss`),
  not Mem0's hosted platform. Cognee ran in process with its defaults.
- All systems were run by us, not by their authors.

## Files

| Path | What |
|---|---|
| `results/longmemeval/*.json.gz` | Every run: settings (`metadata`), scores by type (`metrics_by_cutoff`), and each question with the retrieved context, the answer and the judge's verdict (`evaluations`). Email addresses from the dataset's chats are replaced with `[email]`. |
| `results/locomo/comparison.{md,json}` | LoCoMo scores and settings per system |
| `harness/` | Our changes to the benchmark harness: `backends.py` adds the `wiki` (Memoryx agent API) and `cognee` backends; `memory-benchmarks.patch` wires them into the runners |

## Reproduce

1. Clone the harness, [mem0ai/memory-benchmarks](https://github.com/mem0ai/memory-benchmarks)
   (Apache-2.0), at commit `4b61c5d`. Apply `harness/memory-benchmarks.patch`
   and copy `harness/backends.py` to `benchmarks/common/`.
2. Run a Memoryx server and create an API key (Settings → API + MCP).
3. Get the data: LongMemEval `longmemeval_s_cleaned.json` from
   [xiaowu0162/longmemeval-cleaned](https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned);
   LoCoMo `locomo10.json` from [snap-research/locomo](https://github.com/snap-research/locomo).
4. Run, for example:
   ```bash
   LLM_WIKI_API_TOKEN=lwk_... OPENAI_API_KEY=sk-... python -m benchmarks.longmemeval.run \
     --backend wiki --dataset-path longmemeval_s_cleaned.json --per-type 8 --seed 42 \
     --top-k 50 --chunk-size 2 --context-char-budget 16000 --date-in-content --wiki-assistant \
     --answerer-model gpt-5 --judge-model gpt-5 --project-name lme-wiki
   ```
   The runner's `--help` lists every option; the settings of each run are in
   its result file's `metadata`.

`scripts/memory-benchmark/` in this repository has standalone versions
(`longmemeval.py`, `locomo.py`) that talk to the agent API directly, plus the
organisation-memory and relational-memory benchmarks.
