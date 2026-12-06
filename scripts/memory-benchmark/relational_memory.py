#!/usr/bin/env python3
"""Relational memory benchmark: do graph hops help multi-hop questions?
(plans/memory-graph-research.md §6, step 5.)

Builds a small company as memories, one relation per memory:

  {person} reports to {manager}.          {manager} reports to {director}.
  {manager} owns project {project}.       {project}'s main customer is {org}.
  {org} is headquartered in {city}.

plus distractors about the same names (offices, hobbies, mentoring, release
months, renewals), so every name has several memories competing for slots.
Questions need a chain of 1–4 of those memories, for example
"Who is the main customer of the project owned by Asha's manager?" needs
Asha → manager → project → customer.

Each arm asks every question and checks which chain memories come back:
  search  POST …/memories/search {graph: false|true}
  context POST …/context        {graph: false|true}
Scores per hop count:
  chain   all of the chain's memories came back (the question is answerable);
  answer  the memory holding the answer came back;
  share   mean share of the chain that came back.
No language model is called (memories use ``infer: false``), so it costs
nothing. Reads stamp ``last_accessed_at`` (recency ranking), so every run of
every arm gets a fresh project holding the same world; ``--seeds`` worlds,
``--repeats`` runs per arm and world.

  set -a; . ../bench-config/wiki-server.env; set +a
  python3 scripts/memory-benchmark/relational_memory.py --seeds 2 --repeats 2 --out relational.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.cookiejar
import json
import os
import random
import secrets
import sys
import time
import urllib.error
import urllib.request

PEOPLE = [
    "Asha", "Ravi", "Meera", "Kabir", "Zoya", "Dev", "Ira", "Neel", "Tara", "Arjun", "Leela", "Vikram", "Nisha",
    "Rohan", "Anika", "Farhan", "Divya", "Sameer", "Pooja", "Kunal", "Ritu", "Manav", "Sana", "Yash", "Esha",
    "Omar", "Priya", "Tanvi", "Aditya", "Nandini", "Harsh", "Kavya", "Siddharth", "Aisha", "Gaurang", "Mira",
    "Varun", "Jaya", "Rehan", "Lata", "Imran", "Shreya", "Kiran", "Naveen", "Bhavna", "Tushar", "Uma", "Zubin",
    "Chitra", "Abhay", "Gita", "Pranav", "Rekha", "Vivek", "Heena", "Ishaan",
]
PROJECTS = ["Orion", "Lyra", "Vega", "Draco", "Cygnus", "Pavo", "Hydra", "Lepus", "Carina", "Fornax", "Indus", "Volans"]
ORGS = ["Acme", "Globex", "Initech", "Umbrella", "Hooli", "Vandelay", "Stark", "Wayne", "Wonka", "Tyrell", "Cyberdyne", "Soylent"]
CITIES = ["Pune", "Leeds", "Austin", "Osaka", "Lagos", "Lyon", "Perth", "Quito", "Hanoi", "Turin", "Tampa", "Bergen", "Dakar", "Kyoto"]
HOBBIES = ["chess", "climbing", "pottery", "cycling", "baking", "sailing", "birdwatching", "running", "gardening", "painting"]
MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"]
STACKS = ["Postgres", "Kafka", "Redis", "Spark", "Elastic", "Kubernetes"]


def world(seed: int, managers: int, reports: int) -> tuple[list[str], list[dict]]:
    """Memories (texts) and questions, each with its chain of memories."""
    rng = random.Random(seed)
    names = PEOPLE[:]
    rng.shuffle(names)
    need = 2 + managers + managers * reports
    if need > len(names) or managers > len(PROJECTS):
        raise SystemExit(f"too big: {need} people, {managers} projects")
    directors, mgrs = names[:2], names[2 : 2 + managers]
    staff = names[2 + managers : need]
    projects, orgs, cities = rng.sample(PROJECTS, managers), rng.sample(ORGS, managers), rng.sample(CITIES, managers)
    mem: list[str] = []
    rel: dict[tuple, str] = {}

    def add(text: str, key: tuple | None = None) -> str:
        mem.append(text)
        if key:
            rel[key] = text
        return text

    manager_of: dict[str, str] = {}
    for i, m in enumerate(mgrs):
        add(f"{m} reports to {directors[i % 2]}.", ("reports", m))
        add(f"{m} owns project {projects[i]}.", ("owns", m))
        add(f"{projects[i]}'s main customer is {orgs[i]}.", ("customer", projects[i]))
        add(f"{orgs[i]} is headquartered in {cities[i]}.", ("hq", orgs[i]))
        for j in range(reports):
            p = staff[i * reports + j]
            manager_of[p] = m
            add(f"{p} reports to {m}.", ("reports", p))
    project_of = dict(zip(mgrs, projects))
    customer_of = dict(zip(projects, orgs))
    hq_of = dict(zip(orgs, cities))
    everyone = directors + mgrs + staff
    # Distractors: other facts about the same names, including other relations.
    for p in everyone:
        add(f"{p} works from the {rng.choice(CITIES)} office.")
        add(f"{p} enjoys {rng.choice(HOBBIES)} on weekends.")
        add(f"{p} is mentoring {rng.choice([q for q in everyone if q != p])}.")
    for proj in projects:
        add(f"{proj} ships its next release in {rng.choice(MONTHS)}.")
        add(f"{proj} runs on {rng.choice(STACKS)}.")
        add(f"{proj} had a design review with {rng.choice(everyone)}.")
    for org in orgs:
        add(f"{org} renewed its contract in {rng.choice(MONTHS)}.")
        add(f"{org} has asked for a security audit of {rng.choice(projects)}.")
    rng.shuffle(mem)

    qs: list[dict] = []

    def q(hops: int, kind: str, question: str, chain: list[str], answer: str):
        qs.append({"hops": hops, "kind": kind, "question": question, "chain": chain, "answer": answer})

    for p, m in manager_of.items():
        proj = project_of[m]
        org = customer_of[proj]
        q(1, "manager", f"Who does {p} report to?", [rel[("reports", p)]], m)
        q(2, "manager-project", f"Which project does {p}'s manager own?", [rel[("reports", p)], rel[("owns", m)]], proj)
        q(3, "manager-project-customer", f"Who is the main customer of the project owned by {p}'s manager?",
          [rel[("reports", p)], rel[("owns", m)], rel[("customer", proj)]], org)
        q(4, "manager-project-customer-hq", f"In which city is the main customer of {p}'s manager's project headquartered?",
          [rel[("reports", p)], rel[("owns", m)], rel[("customer", proj)], rel[("hq", org)]], hq_of[org])
    for m in mgrs:
        proj = project_of[m]
        org = customer_of[proj]
        q(1, "project", f"Which project does {m} own?", [rel[("owns", m)]], proj)
        q(2, "project-customer", f"Who is the main customer of the project {m} owns?", [rel[("owns", m)], rel[("customer", proj)]], org)
        q(3, "project-customer-hq", f"In which city is the main customer of {m}'s project headquartered?",
          [rel[("owns", m)], rel[("customer", proj)], rel[("hq", org)]], hq_of[org])
    return mem, qs


class Session:
    def __init__(self, base: str):
        self.base = base
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))
        self.key = ""

    def call(self, method: str, path: str, body=None, agent: bool = False):
        url = f"{self.base}/api/v1/agent{path}" if agent else f"{self.base}/api/v1{path}"
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
        if agent:
            request.add_header("Authorization", f"Bearer {self.key}")
        for attempt in range(5):
            try:
                with self.opener.open(request, timeout=120) as response:
                    return json.loads(response.read() or b"{}")
            except urllib.error.HTTPError as err:
                if err.code < 500 or attempt == 4:
                    raise RuntimeError(f"{method} {path}: {err.code} {err.read()[:300]!r}") from None
            except urllib.error.URLError:
                if attempt == 4:
                    raise
            time.sleep(2 * (attempt + 1))


def returned(route: str, payload: dict) -> tuple[set[str], str]:
    """Memory texts a read returned, and the context block (for /context)."""
    result = payload.get("result") if isinstance(payload.get("result"), dict) else payload
    texts = {m.get("content", "") for m in result.get("memories") or []}
    return texts, result.get("context", "") if route == "context" else ""


def ask(person: Session, project: str, route: str, graph: bool, item: dict, limit: int, max_tokens: int) -> dict:
    if route == "search":
        body = {"query": item["question"], "limit": limit, "graph": graph}
        payload = person.call("POST", f"/projects/{project}/memories/search", body, agent=True)
    else:
        body = {"query": item["question"], "limit": limit, "graph": graph, "maxTokens": max_tokens}
        payload = person.call("POST", f"/projects/{project}/context", body, agent=True)
    texts, block = returned(route, payload)
    got = [c in texts or bool(block and c in block) for c in item["chain"]]
    order = [m.get("content", "") for m in ((payload.get("result") if route == "context" else payload) or {}).get("memories") or []]
    return {"chain": all(got), "answer": got[-1], "share": sum(got) / len(got), "returned": len(texts), "got": got, "order": order}


def summarise(rows: list[dict]) -> dict:
    out = {}
    for hops in sorted({r["hops"] for r in rows}):
        part = [r for r in rows if r["hops"] == hops]
        out[f"{hops}-hop"] = {
            "n": len(part),
            "chain": round(sum(r["chain"] for r in part) / len(part), 3),
            "answer": round(sum(r["answer"] for r in part) / len(part), 3),
            "share": round(sum(r["share"] for r in part) / len(part), 3),
        }
    multi = [r for r in rows if r["hops"] >= 2]
    out["multi-hop (2–4)"] = {
        "n": len(multi),
        "chain": round(sum(r["chain"] for r in multi) / len(multi), 3),
        "answer": round(sum(r["answer"] for r in multi) / len(multi), 3),
        "share": round(sum(r["share"] for r in multi) / len(multi), 3),
    }
    return out


def fresh_project(admin: Session, person: Session, email: str, name: str, memories: list[str]) -> str:
    """A new project holding `memories`, written one by one in order."""
    project = admin.call("POST", "/projects", {"name": name, "visibility": "private"})
    project_id = (project.get("project") or project).get("id")
    admin.call("POST", f"/projects/{project_id}/members", {"email": email, "role": "editor"})
    for text in memories:
        person.call("POST", f"/projects/{project_id}/memories", {"content": text, "infer": False}, agent=True)
    return project_id


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--seeds", type=int, default=2, help="worlds")
    parser.add_argument("--first-seed", type=int, default=1)
    parser.add_argument("--managers", type=int, default=8)
    parser.add_argument("--reports", type=int, default=4, help="people per manager")
    parser.add_argument("--repeats", type=int, default=2, help="runs of each arm, each in a fresh project")
    parser.add_argument("--limit", type=int, default=10, help="memories per read")
    parser.add_argument("--max-tokens", type=int, default=1500, help="/context budget")
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--keep", action="store_true", help="keep the memories afterwards")
    parser.add_argument("--out")
    args = parser.parse_args()
    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080").rstrip("/")
    stamp = time.strftime("%Y%m%d%H%M%S")

    admin = Session(base)
    admin.call("POST", "/auth/login", {"email": os.environ["LLM_WIKI_ADMIN_EMAIL"], "password": os.environ["LLM_WIKI_ADMIN_PASSWORD"]})
    email = f"bench-{stamp}-relational@example.test"
    password = secrets.token_urlsafe(18)
    admin.call("POST", "/admin/users", {"email": email, "name": "Relational (bench)", "role": "member", "password": password})
    person = Session(base)
    person.call("POST", "/auth/login", {"email": email, "password": password})
    person.key = person.call("POST", "/auth/keys", {"label": "relational memory bench"})["key"]["key"]

    # Reads stamp last_accessed_at, which feeds recency ranking, so arms
    # sharing a project would disturb each other: every arm-run gets a fresh
    # project holding the same world, written in the same order.
    arms = [(route, graph) for route in ("search", "context") for graph in (False, True)]
    report: dict = {"limit": args.limit, "maxTokens": args.max_tokens, "worlds": [], "arms": {}}
    all_rows: dict[str, list[dict]] = {f"{r} graph={'on' if g else 'off'}": [] for r, g in arms}
    for seed in range(args.first_seed, args.first_seed + args.seeds):
        memories, questions = world(seed, args.managers, args.reports)
        report["worlds"].append({"seed": seed, "memories": len(memories), "questions": len(questions)})
        print(f"seed {seed}: {len(memories)} memories, {len(questions)} questions", flush=True)
        for repeat in range(args.repeats):
            for route, graph in arms:
                name = f"{route} graph={'on' if graph else 'off'}"
                project_id = fresh_project(admin, person, email, f"Relational bench {stamp} s{seed} r{repeat} {route} {graph}", memories)
                try:
                    with concurrent.futures.ThreadPoolExecutor(args.workers) as pool:
                        rows = list(pool.map(lambda item: {**item, **ask(person, project_id, route, graph, item, args.limit, args.max_tokens)}, questions))
                finally:
                    if not args.keep:
                        person.call("DELETE", f"/projects/{project_id}/memories?all=true", agent=True)
                for r in rows:
                    r.update(seed=seed, repeat=repeat, project=project_id)
                all_rows[name].extend(rows)
                s = summarise(rows)
                print(f"  run {repeat + 1} {name:18} " + "  ".join(f"{k} {v['chain']:.3f}" for k, v in s.items()), flush=True)
                report["arms"].setdefault(name, {}).setdefault("runs", []).append({"seed": seed, "repeat": repeat, **s})
    for name, rows in all_rows.items():
        report["arms"][name]["all"] = summarise(rows)
    print(json.dumps({k: v["all"] for k, v in report["arms"].items()}, indent=2))
    if args.out:
        json.dump({**report, "rows": all_rows}, open(args.out, "w"), indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
