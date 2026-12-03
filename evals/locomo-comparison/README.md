# LoCoMo: Agilitas-Mind vs Mem0 vs Cognee

Run on 2–3 December 2026 with Mem0's own open benchmark harness,
[mem0ai/memory-benchmarks @ 4b61c5d](https://github.com/mem0ai/memory-benchmarks/tree/4b61c5d31b9c668a12b4f5e78064248a02c82d2b/benchmarks).
One pipeline (ingest, then search, answer and judge) drives all three systems. Only the memory backend changes.
Agilitas-Mind was tested as the **web app**: `llm-wiki-server` (release build) with Postgres/pgvector, called through
`/api/v1/agent` with an `lwk_` agent key.

## Results

All 10 LoCoMo conversations, 1,540 questions (categories 1–4; adversarial excluded, as published results do).
J score = share of answers the judge labels CORRECT.

| System | Single-hop | Multi-hop | Open-domain | Temporal | Overall | Retrieval latency p50 (ms) | p95 (ms) |
|---|---|---|---|---|---|---|---|
| Mem0 (OSS 2.2.1) | 92.4 | **93.3** | 81.2 | 72.9 | 87.8 | **604** | 7904 |
| **Agilitas-Mind (web app)** | **94.5** | 90.1 | **83.3** | **88.5** | **91.8** | 614 | **884** |
| Cognee (1.6.11) | 89.9 | 83.3 | 76.0 | 83.5 | 86.5 | 1286 | 4707 |

Questions per category: Single-hop 841, Multi-hop 282, Open-domain 96, Temporal 321.
Every system answered every question: no empty retrievals and no failed answer or judge calls.
Machine-readable: [`results/comparison.json`](results/comparison.json).

## What was held equal

| | Setting (identical for all three) |
|---|---|
| Input | The same LoCoMo message stream: `[<session date>] Speaker: text`, with image captions inlined as the harness does |
| Ingest granularity | One add call per 2 messages (one exchange, as in Mem0's published LoCoMo method). Cognee receives each call as one document and builds its graph once per conversation |
| Extraction / embedding models | gpt-4o-mini / text-embedding-3-small in all three systems |
| Retrieval depth | Up to 100 items per question, ranked by each system's own search |
| Answer context | The answerer sees each system's best-ranked items until an **8,000-character budget** is used up (the item that crosses it is cut). All three filled the budget (average 7,995–8,000 characters) |
| Answerer and judge | gpt-4o-mini, the harness's own answer and judge prompts, one top-100 cutoff |
| Session dates | Shown to the answerer as each item's date (Mem0 keeps it in metadata, since Mem0 OSS rejects a timestamp) |

What each system returns is its own native retrieval: Mem0 returns extracted memories; Agilitas-Mind returns extracted
memories plus the stored messages, merged by score; Cognee returns its `GRAPH_COMPLETION` context (`only_context=True`,
10 triplets) followed by `CHUNKS`. In all three, the harness's shared answerer writes the answer, not the system.

## Caveats

- **Mem0 Temporal (72.9).** Mem0 OSS resolves relative dates ("yesterday") against the wall clock at ingest time,
  not the message date. Its add call rejects a reference timestamp. Every system got the same dated text, so this is
  measured behaviour, but Mem0's cloud API (which accepts a timestamp) may score higher on Temporal.
- **Latency** is the time of the search call per question (HTTP round trip for Mem0 and Agilitas-Mind; in-process inside the
  container for Cognee, two searches in parallel). The harness runs all 10 conversations at once, so many searches
  overlapped other conversations' ingestion. That load explains Mem0's p95 (its server runs one worker for ingest and
  search). It applies to all three, but these are not isolated, idle-system latencies.
- **One run each**, judged by gpt-4o-mini. Differences of a point or two (for example, Single-hop) are within what a
  re-run or a different judge could move.
- **Cognee**: LanceDB raised "Too many concurrent writers" while building the graphs for conversations 6 and 9.
  The adapter retried, and both completed on the second attempt (all 10 graphs were built).
- **Mem0 search threshold** set to 0 (mem0ai default 0.1) so it can fill the same retrieval depth and context budget
  as the others. With 0.1 it returned fewer items than the budget allows.

## Files

| Path | What it is |
|---|---|
| `harness/memory-benchmarks.patch` | Changes to memory-benchmarks @ 4b61c5d: Wiki and Cognee backends (`benchmarks/common/backends.py`), `--backend wiki\|cognee`, `--chunk-size`, `--context-char-budget`, `--date-in-content`, Mem0 OSS server fixed for mem0ai 2.2.1 (the pinned `feat/v3-pipeline` branch no longer exists), Cognee runner image |
| `scripts/run_locomo.sh` | Runs one backend with the settings above |
| `scripts/report.py` | Builds the results table from the harness output |
| `scripts/cognee.env`, `scripts/wiki-server.example.env` | Model and storage settings for Cognee and for the Agilitas-Mind server (no keys) |
| `results/comparison.md`, `results/comparison.json` | The table above |
| `results/locomo-<system>-full.tar.gz` | Everything the harness wrote per system: one JSON per question (retrieved items with scores and dates, generated answer, judge label and reason, context size, latency), the run's aggregate results file, and ingestion checkpoints |

## Reproduce

```bash
git clone https://github.com/mem0ai/memory-benchmarks.git && cd memory-benchmarks
git checkout 4b61c5d31b9c668a12b4f5e78064248a02c82d2b
git apply /path/to/Wiki_memory/evals/locomo-comparison/harness/memory-benchmarks.patch
pip install -r requirements.txt            # Python 3.10+
echo "OPENAI_API_KEY=sk-..." > .env
docker compose up -d --build               # Mem0 OSS + Qdrant on :8888
docker build -t locomo-cognee-runner docker/cognee-runner
```

Agilitas-Mind web app: build the server (`cargo build --release --bin llm-wiki-server` in `src-tauri`; it needs `protoc`,
and empty `mcp-server/dist` and `mcp-server/node_modules` folders as in `Dockerfile.server`) and the web app
(`npm run build:server-web`). Start it with `scripts/wiki-server.example.env` filled in. Sign in as the admin, create an
agent key (`POST /api/v1/auth/keys`), and export it as `LLM_WIKI_API_TOKEN`.

```bash
export BENCH=$PWD
S=/path/to/Wiki_memory/evals/locomo-comparison/scripts
$S/run_locomo.sh mem0   eq-mem0   results/eq_mem0
$S/run_locomo.sh wiki   eq-wiki   results/eq_wiki
$S/run_locomo.sh cognee eq-cognee results/eq_cognee
python3 $S/report.py Mem0=results/eq_mem0 "Agilitas-Mind"=results/eq_wiki Cognee=results/eq_cognee
```

Time for this run: all three in parallel on one Mac took about 1 hour 20 minutes (Agilitas-Mind finished in 48 minutes,
Mem0 in 56, Cognee in 79), with gpt-4o-mini throughout.
