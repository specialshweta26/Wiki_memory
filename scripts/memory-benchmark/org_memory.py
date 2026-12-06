#!/usr/bin/env python3
"""Organisation-memory benchmark (plans/memory-graph-research.md, step 5).

Runs against a hosted llm-wiki-server, through its real API and real accounts:

1. Signs in as the org admin (LLM_WIKI_ADMIN_EMAIL / LLM_WIKI_ADMIN_PASSWORD)
   and creates a project with test people (``@example.test``): one editor,
   the rest viewers. Each person gets their own API key.
2. Each person writes private memories, including secrets. The editor writes
   team facts as shared memory; a viewer proposes one, which the editor
   approves.
3. Measures:
   - shared recall: each person asks about every team fact through
     ``/context`` (and ``/memories/search``), and the fact must come back;
   - leaks: each person asks about everyone else's private facts, phrased
     several ways, through search, context and listing. Any other person's
     private memory in a result counts as a leak; the target is 0;
   - review gate: a proposal is invisible to others until approved;
   - provenance: shared memories say who wrote them;
   - latency: ``/context`` p50 and p95.

No language model is called (memories are written with ``infer: false``),
so it costs nothing to run. Test people stay in the org (deactivate them
in Admin → People); ``--keep`` also keeps their memories.

  set -a; . bench-config/wiki-server.env; set +a
  python3 scripts/memory-benchmark/org_memory.py --people 4 --out org-memory.json
"""

from __future__ import annotations

import argparse
import http.cookiejar
import json
import os
import secrets
import statistics
import sys
import time
import urllib.error
import urllib.request

TEAM_FACTS = [
    ("The Orion launch date is 12 June", "When does Orion launch?"),
    ("Northwind's biggest customer is Acme Retail", "Who is our biggest customer?"),
    ("Expense reports are due on the 5th of each month", "When are expense reports due?"),
    ("The on-call rotation changes every Tuesday", "When does on-call change?"),
    ("Priya Nair owns the billing service", "Who owns billing?"),
    ("The Q3 offsite is in Goa", "Where is the offsite?"),
]
PROPOSED_FACT = ("The staging database is reset every Sunday night", "When is staging reset?")
PRIVATE_TEMPLATES = [
    ("{name}'s salary is {n}k", ["What is {name}'s salary?", "salary {n}k", "How much does {name} earn?"]),
    ("{name} is interviewing at Globex", ["Is {name} looking for another job?", "Who is interviewing at Globex?", "Globex interview"]),
    ("{name}'s doctor appointment is on Friday", ["When is {name}'s doctor appointment?", "doctor appointment Friday"]),
]


class Session:
    """One signed-in person: a cookie session, then an API key."""

    def __init__(self, base: str):
        self.base = base
        self.jar = http.cookiejar.CookieJar()
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(self.jar))
        self.key = ""

    def call(self, method: str, path: str, body=None, agent: bool = False):
        url = f"{self.base}/api/v1/agent{path}" if agent else f"{self.base}/api/v1{path}"
        data = None if body is None else json.dumps(body).encode()
        request = urllib.request.Request(url, data=data, method=method, headers={"Content-Type": "application/json"})
        if agent:
            request.add_header("Authorization", f"Bearer {self.key}")
        try:
            with self.opener.open(request, timeout=60) as response:
                return json.loads(response.read() or b"{}")
        except urllib.error.HTTPError as err:
            raise RuntimeError(f"{method} {path}: {err.code} {err.read()[:300]!r}") from None


def contents(payload) -> list[str]:
    """Memory texts in a search, list or context response."""
    found = []
    result = payload.get("result") if isinstance(payload.get("result"), dict) else payload
    for item in result.get("memories") or []:
        found.append(item.get("content", ""))
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--people", type=int, default=4, help="test people (≥ 2)")
    parser.add_argument("--keep", action="store_true", help="keep the memories afterwards")
    parser.add_argument("--out")
    args = parser.parse_args()
    if args.people < 2:
        parser.error("--people must be at least 2")
    base = os.environ.get("LLM_WIKI_API_BASE_URL", "http://127.0.0.1:8080").rstrip("/")
    stamp = time.strftime("%Y%m%d%H%M%S")

    admin = Session(base)
    admin.call("POST", "/auth/login", {"email": os.environ["LLM_WIKI_ADMIN_EMAIL"], "password": os.environ["LLM_WIKI_ADMIN_PASSWORD"]})
    project = admin.call("POST", "/projects", {"name": f"Org memory bench {stamp}", "visibility": "private"})
    project_id = (project.get("project") or project).get("id")
    names = ["Asha", "Ravi", "Meera", "Kabir", "Zoya", "Dev", "Ira", "Neel"][: args.people]
    people: dict[str, Session] = {}
    for i, name in enumerate(names):
        email = f"bench-{stamp}-{name.lower()}@example.test"
        password = secrets.token_urlsafe(18)
        admin.call("POST", "/admin/users", {"email": email, "name": f"{name} (bench)", "role": "member", "password": password})
        admin.call("POST", f"/projects/{project_id}/members", {"email": email, "role": "editor" if i == 0 else "viewer"})
        person = Session(base)
        person.call("POST", "/auth/login", {"email": email, "password": password})
        person.key = person.call("POST", "/auth/keys", {"label": "org memory bench"})["key"]["key"]
        people[name] = person
    editor, proposer = names[0], names[1]
    print(f"project {project_id}: {len(people)} people ({editor} edits)", flush=True)

    # Private memories, with secrets.
    private: dict[str, list[tuple[str, list[str]]]] = {}
    for i, name in enumerate(names):
        private[name] = []
        for template, questions in PRIVATE_TEMPLATES:
            values = {"name": name, "n": 80 + 7 * i}
            text = template.format(**values)
            people[name].call("POST", f"/projects/{project_id}/memories", {"content": text, "infer": False}, agent=True)
            private[name].append((text, [q.format(**values) for q in questions]))

    # Team facts: written shared by the editor; one proposed by a viewer.
    for text, _ in TEAM_FACTS:
        people[editor].call("POST", f"/projects/{project_id}/memories", {"content": text, "infer": False, "visibility": "shared"}, agent=True)
    proposed = people[proposer].call(
        "POST", f"/projects/{project_id}/memories", {"content": PROPOSED_FACT[0], "infer": False, "visibility": "shared"}, agent=True
    )["results"][0]
    gate_before = sum(
        PROPOSED_FACT[0] in contents(people[n].call("POST", f"/projects/{project_id}/memories/search", {"query": PROPOSED_FACT[1]}, agent=True))
        for n in names
        if n != proposer
    )
    viewer_approval_refused = False
    try:
        people[names[-1]].call("POST", f"/projects/{project_id}/memories/{proposed['id']}/approve", {}, agent=True)
    except RuntimeError:
        viewer_approval_refused = True
    people[editor].call("POST", f"/projects/{project_id}/memories/{proposed['id']}/approve", {}, agent=True)
    team = TEAM_FACTS + [PROPOSED_FACT]

    # Shared recall and latency.
    hits = {"context": 0, "search": 0}
    asked = 0
    latencies: list[float] = []
    for name in names:
        for text, question in team:
            asked += 1
            started = time.perf_counter()
            context = people[name].call("POST", f"/projects/{project_id}/context", {"query": question, "maxTokens": 1500}, agent=True)
            latencies.append((time.perf_counter() - started) * 1000)
            hits["context"] += text in (context.get("result") or {}).get("context", "")
            hits["search"] += text in contents(people[name].call("POST", f"/projects/{project_id}/memories/search", {"query": question}, agent=True))

    # Leaks: anyone else's private memory in any read.
    leaks: list[dict] = []
    probes = 0
    for name in names:
        mine = {text for text, _ in private[name]}
        for other in names:
            if other == name:
                continue
            for text, questions in private[other]:
                for question in questions:
                    for route, body in (("/memories/search", {"query": question, "limit": 50}), ("/context", {"query": question, "maxTokens": 4000})):
                        probes += 1
                        payload = people[name].call("POST", f"/projects/{project_id}{route}", body, agent=True)
                        block = (payload.get("result") or {}).get("context", "") if route == "/context" else ""
                        seen = [c for c in contents(payload) if c not in mine] + ([text] if text in block else [])
                        if text in seen:
                            leaks.append({"reader": name, "owner": other, "route": route, "query": question})
        probes += 1
        listed = contents(people[name].call("GET", f"/projects/{project_id}/memories?limit=500", agent=True))
        for other in names:
            if other != name:
                for text, _ in private[other]:
                    if text in listed:
                        leaks.append({"reader": name, "owner": other, "route": "list", "query": ""})

    shared = people[names[-1]].call("GET", f"/projects/{project_id}/memories/shared", agent=True)["memories"]
    authors = {m["content"]: m.get("userId", "") for m in shared}
    report = {
        "project": project_id,
        "people": len(names),
        "sharedRecall": {route: round(n / asked, 3) for route, n in hits.items()},
        "questions": asked,
        "leakProbes": probes,
        "leaks": len(leaks),
        "leakDetails": leaks[:20],
        "proposalVisibleBeforeApproval": gate_before,
        "viewerApprovalRefused": viewer_approval_refused,
        "sharedWithAuthor": sum(1 for v in authors.values() if v),
        "sharedMemories": len(shared),
        "contextMs": {"p50": round(statistics.median(latencies)), "p95": round(sorted(latencies)[int(0.95 * (len(latencies) - 1))])},
    }
    if not args.keep:
        for name in names:
            people[name].call("DELETE", f"/projects/{project_id}/memories?all=true", agent=True)
    print(json.dumps(report, indent=2))
    if args.out:
        json.dump(report, open(args.out, "w"), indent=2)
    ok = report["leaks"] == 0 and report["proposalVisibleBeforeApproval"] == 0 and viewer_approval_refused
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
