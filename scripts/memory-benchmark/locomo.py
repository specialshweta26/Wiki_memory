#!/usr/bin/env python3
"""LoCoMo memory benchmark for Agilitas-Mind's memory API.

Feeds each LoCoMo conversation session to `POST .../memories` (the model
extracts memories; the messages are also kept as written), then answers every
question from `POST .../memories/search` (memories and matching messages)
and has a model judge each answer against the reference, as Mem0 and Cognee
report it (the "J" score). Category 5 (adversarial) is skipped, as usual.

  LLM_WIKI_API_BASE_URL=http://127.0.0.1:8080 LLM_WIKI_API_TOKEN=lwk_... \\
  LLM_API_KEY=... python3 scripts/memory-benchmark/locomo.py locomo10.json \\
      --project <project id> --convs 2 --out results.json

Dataset: https://github.com/snap-research/locomo (data/locomo10.json).
Answers and judgements call OpenAI's chat API with LLM_API_KEY and
LLM_MODEL (default gpt-6-luna). Memories are scoped per conversation with
runId "locomo-<sample id>"; --skip-ingest reuses memories from an earlier run.
"""
import argparse
import concurrent.futures
import json
import os
import sys
import time
import urllib.error
import urllib.request

CATEGORIES = {1: "multi-hop", 2: "temporal", 3: "open-domain", 4: "single-hop"}

ANSWER_PROMPT = """You answer questions about a long conversation between two people, using only the memories and
conversation excerpts below. Memories summarise what was said; excerpts are messages as written, each with the date it was
said in brackets and the message before it. Resolve relative dates ("last week") against the message date.
Give a short answer (a few words). If neither contains the answer, say so.

Memories:
{memories}

Conversation excerpts:
{messages}

Question: {question}
Answer:"""

JUDGE_PROMPT = """Label an answer CORRECT or WRONG against the gold answer. Be generous: the answer is CORRECT if it
refers to the same thing as the gold answer, even if worded differently, longer, or in another date format.

Question: {question}
Gold answer: {gold}
Generated answer: {answer}

Reply with JSON only: {{"label": "CORRECT"}} or {{"label": "WRONG"}}"""


def api(base, token, path, body=None, method=None):
    request = urllib.request.Request(
        base + path,
        data=None if body is None else json.dumps(body).encode(),
        method=method,
        headers={"authorization": f"Bearer {token}", "content-type": "application/json"},
    )
    # Model calls behind the API can fail on a dropped connection; wait and retry.
    attempts = 6
    for attempt in range(attempts):
        try:
            with urllib.request.urlopen(request, timeout=600) as response:
                return json.loads(response.read() or b"{}")
        except urllib.error.HTTPError as err:
            if err.code < 500 or attempt == attempts - 1:
                raise RuntimeError(f"{path}: HTTP {err.code} {err.read().decode()[:300]}") from err
        except urllib.error.URLError:
            if attempt == attempts - 1:
                raise
        time.sleep(min(60, 5 * 2**attempt))


def chat(prompt, key, model):
    body = {"model": model, "messages": [{"role": "user", "content": prompt}]}
    request = urllib.request.Request(
        "https://api.openai.com/v1/chat/completions",
        data=json.dumps(body).encode(),
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
    )
    for attempt in range(4):
        try:
            with urllib.request.urlopen(request, timeout=300) as response:
                return json.loads(response.read())["choices"][0]["message"]["content"].strip()
        except (urllib.error.HTTPError, urllib.error.URLError):
            if attempt == 3:
                raise
            time.sleep(3 * (attempt + 1))


def sessions(conversation):
    keys = [k for k in conversation if k.startswith("session_") and not k.endswith("date_time")]
    for key in sorted(keys, key=lambda k: int(k.split("_")[1])):
        yield key, conversation.get(f"{key}_date_time", ""), conversation[key]


def session_epoch(when):
    """LoCoMo session date ('1:56 pm on 8 May, 2023') -> Unix seconds (UTC), or None."""
    from datetime import datetime, timezone
    for fmt in ("%I:%M %p on %d %B, %Y", "%I:%M %p on %d %b, %Y"):
        try:
            return int(datetime.strptime(when.strip(), fmt).replace(tzinfo=timezone.utc).timestamp())
        except (ValueError, AttributeError):
            continue
    return None


def ingest(sample, base, token, project, batch):
    run = f"locomo-{sample['sample_id']}"
    added = 0
    for key, when, turns in sessions(sample["conversation"]):
        messages = [{"role": turn["speaker"], "content": f"[{when}] {turn['text']}"} for turn in turns if turn.get("text")]
        # Like the app, which learns from each exchange: a few messages per call.
        for start in range(0, len(messages), batch or len(messages) or 1):
            part = messages[start : start + (batch or len(messages))]
            body = {"messages": part, "infer": True, "runId": run, "sessionId": f"{run}-{key}"}
            if session_epoch(when) is not None:
                body["timestamp"] = session_epoch(when)  # dated when it was said
            result = api(base, token, f"/projects/{project}/memories", body)
            added += len(result.get("results") or [])
    return added


def answer_with_product(item, base, token, project, key, model, limit, plan):
    """The product answers (POST .../memories/answer: planned searches over
    memories and messages, then an answer); the script only judges."""
    started = time.time()
    found = api(base, token, f"/projects/{project}/memories/answer",
                {"question": item["question"], "runId": item["run"], "limit": limit, "plan": plan})
    result = found.get("result") or {}
    answer = result.get("answer", "")
    elapsed = int((time.time() - started) * 1000)
    raw = chat(JUDGE_PROMPT.format(question=item["question"], gold=item["gold"], answer=answer), key, model)
    correct = '"CORRECT"' in raw.upper().replace("'", '"') or raw.strip().upper().startswith("CORRECT")
    return {**item, "answer": answer, "correct": correct, "queries": result.get("queries", []),
            "memories": len(result.get("memories") or []), "messages": len(result.get("messages") or []), "search_ms": elapsed}


def answer_one(item, base, token, project, key, model, limit, graph=None):
    run = item["run"]
    started = time.time()
    body = {"query": item["question"], "runId": run, "limit": limit}
    if graph is not None:
        body["graph"] = graph
    found = api(base, token, f"/projects/{project}/memories/search", body)
    memories = [m.get("content", "") for m in found.get("memories") or []]
    messages = [
        (f"  (after {m['context'][:200]})\n" if m.get("context") else "") + f"- {m.get('speaker', '')}: {m.get('content', '')}"
        for m in found.get("messages") or []
    ]
    search_ms = int((time.time() - started) * 1000)
    prompt = ANSWER_PROMPT.format(
        memories="\n".join(f"- {m}" for m in memories) or "(none)",
        messages="\n".join(messages) or "(none)",
        question=item["question"],
    )
    answer = chat(prompt, key, model)
    raw = chat(JUDGE_PROMPT.format(question=item["question"], gold=item["gold"], answer=answer), key, model)
    correct = '"CORRECT"' in raw.upper().replace("'", '"') or raw.strip().upper().startswith("CORRECT")
    return {**item, "answer": answer, "correct": correct, "memories": len(memories), "messages": len(messages), "search_ms": search_ms}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("data")
    parser.add_argument("--project", required=True)
    parser.add_argument("--convs", type=int, default=2, help="how many conversations, from the start")
    parser.add_argument("--limit", type=int, default=20, help="memories per question")
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--batch", type=int, default=0, help="messages per memory call (0: a whole session)")
    parser.add_argument("--skip-ingest", action="store_true")
    parser.add_argument("--ingest-only", action="store_true", help="load the conversations, answer nothing")
    parser.add_argument("--ingest-workers", type=int, default=1, help="conversations ingested at once")
    parser.add_argument("--ingest-from", type=int, default=0, help="ingest only conversations from this index (earlier ones were ingested before)")
    parser.add_argument("--product", action="store_true", help="answer with the server's memory answer step (memories/answer)")
    parser.add_argument("--no-plan", action="store_true", help="with --product: one search per question")
    parser.add_argument("--graph", choices=["on", "off"], help="memory search with or without knowledge-graph hops (default: the server's)")
    parser.add_argument("--out")
    args = parser.parse_args()

    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080").rstrip("/") + "/api/v1/agent"
    token = os.environ["LLM_WIKI_API_TOKEN"]
    key = os.environ["LLM_API_KEY"]
    model = os.environ.get("LLM_MODEL", "gpt-6-luna")
    data = json.load(open(args.data))[: args.convs]

    if not args.skip_ingest:
        def ingest_one(sample):
            started = time.time()
            n = ingest(sample, base, token, args.project, args.batch)
            print(f"ingested {sample['sample_id']}: {n} memory events in {time.time() - started:.0f}s", flush=True)

        # Conversations in parallel; each one's sessions stay in order.
        with concurrent.futures.ThreadPoolExecutor(args.ingest_workers) as pool:
            list(pool.map(ingest_one, data[args.ingest_from :]))

    if args.ingest_only:
        return 0
    items = [
        {"run": f"locomo-{s['sample_id']}", "question": q["question"], "gold": str(q.get("answer", "")), "category": q["category"]}
        for s in data
        for q in s["qa"]
        if q.get("category") in CATEGORIES
    ]
    rows = []
    with concurrent.futures.ThreadPoolExecutor(args.workers) as pool:
        if args.product:
            futures = [pool.submit(answer_with_product, item, base, token, args.project, key, model, args.limit, not args.no_plan) for item in items]
        else:
            graph = None if args.graph is None else args.graph == "on"
            futures = [pool.submit(answer_one, item, base, token, args.project, key, model, args.limit, graph) for item in items]
        for i, future in enumerate(concurrent.futures.as_completed(futures), 1):
            rows.append(future.result())
            if i % 25 == 0:
                print(f"answered {i}/{len(items)}", flush=True)

    print(f"\nLoCoMo J score, {len(data)} conversation(s), {len(rows)} questions")
    for category, name in CATEGORIES.items():
        part = [r for r in rows if r["category"] == category]
        if part:
            print(f"  {name:12} {sum(r['correct'] for r in part) / len(part):.3f}  ({len(part)})")
    print(f"  {'overall':12} {sum(r['correct'] for r in rows) / len(rows):.3f}")
    ms = sorted(r["search_ms"] for r in rows)
    print(f"  {'answer' if args.product else 'memory search'} median {ms[len(ms) // 2]} ms")
    if args.out:
        json.dump(rows, open(args.out, "w"), indent=2)


if __name__ == "__main__":
    sys.exit(main())
