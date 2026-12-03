"""LoCoMo through Cognee, judged exactly like Agilitas-Mind's run.

Needs a Python environment with `pip install cognee` (tested with 1.6.11) and
Cognee's usual settings in the environment (LLM_API_KEY, LLM_MODEL,
EMBEDDING_MODEL, ENABLE_BACKEND_ACCESS_CONTROL=false, SYSTEM_ROOT_DIRECTORY).

  ingest:  python locomo_cognee.py ingest locomo10.json [--convs 10]
  answer:  python locomo_cognee.py answer locomo10.json --mode GRAPH_COMPLETION [--convs 2] --out results.json

Each conversation is one Cognee dataset; each session is one document with
the session date on every message. Cognee's defaults build the graph
(cognify). Answers come from cognee.search with the chosen mode on that
conversation's dataset; the judge prompt and model are imported from
Agilitas-Mind's scripts/memory-benchmark/locomo.py.
"""
import argparse
import asyncio
import importlib.util
import json
import os
import time

import cognee
from cognee import SearchType

spec = importlib.util.spec_from_file_location("locomo", os.path.join(os.path.dirname(os.path.abspath(__file__)), "locomo.py"))
locomo = importlib.util.module_from_spec(spec)
spec.loader.exec_module(locomo)

CATEGORIES = locomo.CATEGORIES


def dataset(sample):
    return "locomo_" + sample["sample_id"].replace("-", "_")


def session_docs(sample):
    conv = sample["conversation"]
    a, b = conv.get("speaker_a", ""), conv.get("speaker_b", "")
    docs = []
    for key, when, turns in locomo.sessions(conv):
        lines = [f"Conversation between {a} and {b}, {key.replace('_', ' ')}, {when}."]
        lines += [f"[{when}] {t['speaker']}: {t['text']}" for t in turns if t.get("text")]
        docs.append("\n".join(lines))
    return docs


async def ingest(data, parallel):
    sem = asyncio.Semaphore(parallel)

    async def one(sample):
        async with sem:
            started = time.time()
            name = dataset(sample)
            await cognee.add(session_docs(sample), dataset_name=name)
            await cognee.cognify(datasets=[name])
            print(f"ingested {sample['sample_id']} in {time.time() - started:.0f}s", flush=True)

    # The first load creates Cognee's default user and stores; the rest run in parallel.
    if data:
        await one(data[0])
    await asyncio.gather(*(one(s) for s in data[1:]))


def text_of(result):
    if isinstance(result, str):
        return result
    if isinstance(result, list):
        return " ".join(text_of(r) for r in result)
    if isinstance(result, dict):
        for k in ("search_result", "answer", "text", "content"):
            if result.get(k):
                return text_of(result[k])
        return json.dumps(result, default=str)
    value = getattr(result, "search_result", None)
    return text_of(value) if value is not None else str(result)


async def answer(data, mode, workers, out):
    key = os.environ["LLM_API_KEY"]
    model = os.environ.get("JUDGE_MODEL", "gpt-6-luna")
    items = [
        {"run": dataset(s), "question": q["question"], "gold": str(q.get("answer", "")), "category": q["category"]}
        for s in data
        for q in s["qa"]
        if q.get("category") in CATEGORIES
    ]
    sem = asyncio.Semaphore(workers)
    rows = []

    async def one(item):
        async with sem:
            started = time.time()
            for attempt in range(4):
                try:
                    res = await cognee.search(item["question"], query_type=getattr(SearchType, mode), datasets=[item["run"]])
                    break
                except Exception as err:  # noqa: BLE001 - retry dropped model calls
                    if attempt == 3:
                        res = f"(error: {err})"
                    await asyncio.sleep(5 * (attempt + 1))
            ans = text_of(res).strip()
            ms = int((time.time() - started) * 1000)
            raw = await asyncio.to_thread(
                locomo.chat, locomo.JUDGE_PROMPT.format(question=item["question"], gold=item["gold"], answer=ans), key, model
            )
            correct = '"CORRECT"' in raw.upper().replace("'", '"') or raw.strip().upper().startswith("CORRECT")
            rows.append({**item, "answer": ans, "correct": correct, "ms": ms})
            if len(rows) % 25 == 0:
                print(f"answered {len(rows)}/{len(items)}", flush=True)

    await asyncio.gather(*(one(i) for i in items))
    print(f"\nCognee {mode} LoCoMo J score, {len(data)} conversation(s), {len(rows)} questions")
    for category, name in CATEGORIES.items():
        part = [r for r in rows if r["category"] == category]
        if part:
            print(f"  {name:12} {sum(r['correct'] for r in part) / len(part):.3f}  ({len(part)})")
    print(f"  {'overall':12} {sum(r['correct'] for r in rows) / len(rows):.3f}")
    ms = sorted(r["ms"] for r in rows)
    print(f"  answer median {ms[len(ms) // 2]} ms")
    if out:
        json.dump(rows, open(out, "w"), indent=2)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("step", choices=["ingest", "answer"])
    p.add_argument("data")
    p.add_argument("--convs", type=int, default=10)
    p.add_argument("--first", type=int, default=0)
    p.add_argument("--mode", default="GRAPH_COMPLETION")
    p.add_argument("--workers", type=int, default=6)
    p.add_argument("--parallel", type=int, default=3)
    p.add_argument("--out")
    a = p.parse_args()
    data = json.load(open(a.data))[a.first : a.convs]
    if a.step == "ingest":
        asyncio.run(ingest(data, a.parallel))
    else:
        asyncio.run(answer(data, a.mode, a.workers, a.out))


if __name__ == "__main__":
    main()
