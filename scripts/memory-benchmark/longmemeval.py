#!/usr/bin/env python3
"""LongMemEval-S for Agilitas-Mind's memory API (plans/memory-graph-research.md §6).

Same pattern as locomo.py: each question's chat history (about 50 sessions
between a user and an assistant) is fed session by session to
`POST .../memories` (the model extracts memories; the messages are also kept),
scoped to its own runId "lme-<question id>". The question is answered from
`POST .../memories/search` and judged with locomo.py's prompt and models.

Scores are reported by type: single-session (user, assistant, preference),
multi-session, temporal reasoning, knowledge update, and abstention
(question ids ending "_abs", whose answer is that the history doesn't say).

  LLM_WIKI_API_TOKEN=lwk_... LLM_API_KEY=... python3 scripts/memory-benchmark/longmemeval.py \\
      longmemeval_s_cleaned.json --project <project id> --per-type 10 --out lme.json

Dataset: https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned
(longmemeval_s_cleaned.json, 500 questions). --per-type N takes the first N
questions of each of the five groups, in file order; --skip-ingest reuses an
earlier ingest of the same subset.
"""
import argparse
import concurrent.futures
import json
import os
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from locomo import JUDGE_PROMPT, api, chat  # noqa: E402

GROUPS = ["single-session", "multi-session", "temporal-reasoning", "knowledge-update", "abstention"]

ANSWER_PROMPT = """You answer a question about a long history of chats between a user and an AI assistant, using only
the memories and chat excerpts below. Memories summarise what was said; excerpts are messages as written, each with the
date of its chat in brackets. The question is asked on {date}: resolve relative dates ("last week", "how many days ago")
against that date and the message dates. If the information changed over time, give the latest. Give a short answer.
If the memories and excerpts don't contain the answer, say you don't know.

Memories:
{memories}

Chat excerpts:
{messages}

Question (asked on {date}): {question}
Answer:"""


def group(item):
    if item["question_id"].endswith("_abs"):
        return "abstention"
    kind = item["question_type"]
    return "single-session" if kind.startswith("single-session") else kind


def subset(data, per_type):
    picked, counts = [], {g: 0 for g in GROUPS}
    for item in data:
        g = group(item)
        if counts[g] < per_type:
            counts[g] += 1
            picked.append(item)
    return picked


def post(base, token, path, body, attempts=3):
    """One API call with a short retry (locomo.api waits minutes on a 500)."""
    request = urllib.request.Request(base + path, data=json.dumps(body).encode(), method="POST",
                                     headers={"authorization": f"Bearer {token}", "content-type": "application/json"})
    for attempt in range(attempts):
        try:
            with urllib.request.urlopen(request, timeout=600) as response:
                return json.loads(response.read() or b"{}")
        except urllib.error.HTTPError as err:
            if err.code < 500 or attempt == attempts - 1:
                raise RuntimeError(f"{path}: HTTP {err.code} {err.read().decode()[:200]}") from err
        except urllib.error.URLError:
            if attempt == attempts - 1:
                raise
        time.sleep(5 * (attempt + 1))


def epoch(when):
    """'2023/05/30 (Tue) 23:40' -> Unix seconds (UTC), or None."""
    import datetime
    import re
    m = re.match(r"(\d{4})/(\d{2})/(\d{2}) \(\w+\) (\d{2}):(\d{2})", when or "")
    if not m:
        return None
    return int(datetime.datetime(*map(int, m.groups()), tzinfo=datetime.timezone.utc).timestamp())


def add_messages(base, token, project, run, session, messages, skipped, when=None):
    """Add a session's messages; if the extractor's reply can't be used, add
    each half on its own, and skip (and count) a single message that fails."""
    try:
        body = {"messages": messages, "infer": True, "runId": run, "sessionId": session}
        if when is not None:
            body["timestamp"] = when  # memories are dated when it was said, not when ingested
        result = post(base, token, f"/projects/{project}/memories", body)
        return len(result.get("results") or [])
    except RuntimeError as err:
        if len(messages) == 1:
            skipped.append({"run": run, "session": session, "error": str(err)[:200]})
            return 0
        half = len(messages) // 2
        return (add_messages(base, token, project, run, session, messages[:half], skipped, when)
                + add_messages(base, token, project, run, session, messages[half:], skipped, when))


def ingest(item, base, token, project, skipped):
    run = f"lme-{item['question_id']}"
    added = 0
    for sid, when, turns in zip(item["haystack_session_ids"], item["haystack_dates"], item["haystack_sessions"]):
        messages = [{"role": t["role"], "content": f"[{when}] {t['content']}"} for t in turns if t.get("content")]
        if messages:
            added += add_messages(base, token, project, run, f"{run}-{sid}", messages, skipped, epoch(when))
    return added


def answer_one(item, base, token, project, key, model, limit, graph):
    run = f"lme-{item['question_id']}"
    started = time.time()
    body = {"query": item["question"], "runId": run, "limit": limit}
    if graph is not None:
        body["graph"] = graph
    found = api(base, token, f"/projects/{project}/memories/search", body)
    memories = [m.get("content", "") for m in found.get("memories") or []]
    messages = [f"- {m.get('speaker', '')}: {m.get('content', '')}" for m in found.get("messages") or []]
    search_ms = int((time.time() - started) * 1000)
    answer = chat(ANSWER_PROMPT.format(
        date=item["question_date"], question=item["question"],
        memories="\n".join(f"- {m}" for m in memories) or "(none)",
        messages="\n".join(messages) or "(none)",
    ), key, model)
    raw = chat(JUDGE_PROMPT.format(question=item["question"], gold=str(item["answer"]), answer=answer), key, model)
    correct = '"CORRECT"' in raw.upper().replace("'", '"') or raw.strip().upper().startswith("CORRECT")
    return {"id": item["question_id"], "type": item["question_type"], "group": group(item), "question": item["question"],
            "gold": str(item["answer"]), "answer": answer, "correct": correct, "memories": len(memories),
            "messages": len(messages), "search_ms": search_ms}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("data")
    parser.add_argument("--project", required=True)
    parser.add_argument("--per-type", type=int, default=10, help="questions per group (5 groups)")
    parser.add_argument("--limit", type=int, default=20, help="memories per question")
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--ingest-workers", type=int, default=4, help="questions' histories ingested at once")
    parser.add_argument("--skip-ingest", action="store_true")
    parser.add_argument("--progress", help="file of question ids already ingested (default: <out>.ingested)")
    parser.add_argument("--ingest-only", action="store_true")
    parser.add_argument("--graph", choices=["on", "off"], help="memory search with or without graph hops (default: the server's)")
    parser.add_argument("--out")
    args = parser.parse_args()

    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080").rstrip("/") + "/api/v1/agent"
    token = os.environ["LLM_WIKI_API_TOKEN"]
    key = os.environ["LLM_API_KEY"]
    model = os.environ.get("LLM_MODEL", "gpt-6-luna")
    items = subset(json.load(open(args.data)), args.per_type)
    sessions = sum(len(i["haystack_sessions"]) for i in items)
    print(f"{len(items)} questions, {sessions} sessions", flush=True)

    if not args.skip_ingest:
        # Resumable: questions listed in the progress file are done; any
        # other question's run is wiped first, in case it was half ingested.
        progress = args.progress or (args.out or "lme") + ".ingested"
        done_ids = set(open(progress).read().split()) if os.path.exists(progress) else set()
        todo = [i for i in items if i["question_id"] not in done_ids]
        print(f"ingesting {len(todo)} ({len(done_ids)} done before)", flush=True)
        started = time.time()
        skipped: list[dict] = []

        def one(item):
            run = f"lme-{item['question_id']}"
            api(base, token, f"/projects/{args.project}/memories?runId={run}", method="DELETE")
            n = ingest(item, base, token, args.project, skipped)
            with open(progress, "a") as f:
                f.write(item["question_id"] + "\n")
            return n

        with concurrent.futures.ThreadPoolExecutor(args.ingest_workers) as pool:
            for k, n in enumerate(pool.map(one, todo), 1):
                print(f"ingested {k}/{len(todo)} ({n} memory events, {time.time() - started:.0f}s, {len(skipped)} messages skipped)", flush=True)
        if skipped:
            json.dump(skipped, open(progress + ".skipped.json", "a"), indent=2)
    if args.ingest_only:
        return 0

    graph = None if args.graph is None else args.graph == "on"
    rows = []
    with concurrent.futures.ThreadPoolExecutor(args.workers) as pool:
        futures = [pool.submit(answer_one, item, base, token, args.project, key, model, args.limit, graph) for item in items]
        for future in concurrent.futures.as_completed(futures):
            rows.append(future.result())

    print(f"\nLongMemEval-S J score, {len(rows)} questions, graph={args.graph or 'default'}")
    for g in GROUPS:
        part = [r for r in rows if r["group"] == g]
        if part:
            print(f"  {g:20} {sum(r['correct'] for r in part) / len(part):.3f}  ({len(part)})")
    print(f"  {'overall':20} {sum(r['correct'] for r in rows) / len(rows):.3f}")
    ms = sorted(r["search_ms"] for r in rows)
    print(f"  memory search median {ms[len(ms) // 2]} ms")
    if args.out:
        json.dump(rows, open(args.out, "w"), indent=2)


if __name__ == "__main__":
    sys.exit(main())
