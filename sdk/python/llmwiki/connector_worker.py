"""The connector runner: runs the connectors set up in the Agilitas-Mind web
app (Settings → Connectors). The server starts one itself when it finds a
Python with this package and dlt; run more by hand, anywhere:

    pip install -e "sdk/python[dlt]"
    LLM_WIKI_SERVER_URL=http://127.0.0.1:8080 LLM_WIKI_WORKER_TOKEN=... \\
    LLM_WIKI_CONNECTOR_ROOTS=/srv/shared-notes python -m llmwiki.connector_worker

It checks in with the kinds it can run (``llmwiki.connectors``: built-in ones
plus the modules in ``LLM_WIKI_CONNECTOR_PLUGINS``), answers the app's quick
questions (test a connection, list tables, browse folders), then claims due
connectors and runs each as a dlt pipeline acting as the connector's owner.
Everything it syncs goes through ``POST /projects/{id}/sync/{connector}``, so
the owner's access applies and the server's ledger keeps it idempotent.

Environment:

- ``LLM_WIKI_SERVER_URL``, ``LLM_WIKI_WORKER_TOKEN``: as for the ingest worker.
- ``LLM_WIKI_CONNECTOR_ROOTS``: folders (``:``-separated) that folder and
  file fields may point into; anything outside is refused. Unset: none.
- ``LLM_WIKI_CONNECTOR_STATE``: where each connector's dlt state is kept
  (default ``~/.llm-wiki-connectors``). Keep it between runs.
- ``LLM_WIKI_CONNECTOR_PLUGINS``: your own connector kinds (module names).
- Secrets: typed in the app (stored encrypted, handed to the runner with a
  run), or ``"env:NAME"`` read from this process's environment. Install the
  database's driver here (``psycopg2-binary``, ``pymysql``, ``pyodbc``).
"""

from __future__ import annotations

import json
import os
import socket
import sys
import threading
import time
import traceback
import uuid
import urllib.error
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

from llmwiki.client import MemoryClient

from llmwiki import connectors as kinds
from llmwiki.connectors import resolve_env, sqlalchemy_url  # noqa: F401 - re-exported

SUMMARY_KEYS = ("added", "updated", "unchanged", "deleted", "unknown", "errors")
HELLO_EVERY = 30.0
# How often the side loop asks for the app's quick questions.
PROBE_POLL = 2.0


def allowed_roots(raw: str | None = None) -> list[Path]:
    text = os.environ.get("LLM_WIKI_CONNECTOR_ROOTS", "") if raw is None else raw
    return [Path(p).expanduser().resolve() for p in text.split(":") if p.strip()]


def check_folder(path: str, roots: list[Path]) -> Path:
    """The folder, if it is inside an allowed root (symlinks resolved)."""
    return kinds.Context(roots=roots).check_folder(path)


def build_source(connector: dict[str, Any], roots: list[Path], secrets: dict[str, str] | None = None) -> Any:
    """The dlt source a connector describes."""
    config = dict(connector.get("config") or {})
    config.pop("mapping", None)
    return kinds.build_source(str(connector.get("kind")), config, secrets, kinds.Context(roots=roots))


def run_connector(
    connector: dict[str, Any],
    *,
    server: str,
    token: str,
    state_root: Path,
    roots: list[Path],
    client: MemoryClient | None = None,
    secrets: dict[str, str] | None = None,
) -> dict[str, int]:
    """Run one connector as its owner; returns totals of the sync results."""
    import dlt

    from llmwiki.dlt import agilitas_mind

    target = client or MemoryClient(
        base_url=server,
        api_key=token,
        prefix="/api/v1/agent",
        project_id=connector["projectPath"],
        headers={"x-llm-wiki-act-as": connector["ownerId"]},
    )
    totals: Counter[str] = Counter()

    def count(result: dict[str, Any]) -> None:
        for key, value in (result.get("summary") or {}).items():
            if isinstance(value, int):
                totals[key] += value

    kind = kinds.get_kind(str(connector.get("kind")))
    given = kinds.mapping_for(kind, kinds.form_values(kind, connector.get("config") or {}, secrets))
    mapping: dict[str, Any] = {k: v for k, v in given.items() if k in ("id_column", "title_column", "url_column")}
    mode = connector.get("mode") or kind.default_mode
    if mode == "records" and isinstance(given.get("records"), dict):
        mapping["records"] = given["records"]
    # A database is read in full each run: a snapshot, so rows deleted upstream go too.
    snapshot = kind.snapshot and mode != "messages"
    run_id = f"run_{uuid.uuid4().hex}" if snapshot else None
    tables: list[str] = []
    destination = agilitas_mind(
        connector=connector["connector"],
        client=target,
        mode=mode,
        on_result=count,
        run_id=run_id,
        on_table=lambda name: tables.append(name) if name not in tables else None,
        **mapping,
    )
    pipeline = dlt.pipeline(
        f"connector_{connector['id']}",
        destination=destination,
        pipelines_dir=str(state_root / connector["id"]),
    )
    info = pipeline.run(build_source(connector, roots, secrets))
    info.raise_on_failed_jobs()
    if run_id:
        for name in tables:
            count(target.sync_finish(connector["connector"], table=name, run_id=run_id))
    return {key: totals.get(key, 0) for key in SUMMARY_KEYS}


def _post(server: str, token: str, path: str, body: dict[str, Any]) -> dict[str, Any]:
    request = urllib.request.Request(
        server.rstrip("/") + path,
        data=json.dumps(body).encode(),
        headers={"content-type": "application/json", "x-llm-wiki-worker": token},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=60) as response:
        return json.loads(response.read() or b"{}")


def hello(server: str, token: str, worker_id: str, roots: list[Path]) -> None:
    """Check in with the kinds this runner can run (also its heartbeat)."""
    from llmwiki import __name__ as package

    info = {
        "python": sys.version.split()[0],
        "host": socket.gethostname(),
        "roots": [str(r) for r in roots],
        "managed": os.environ.get("LLM_WIKI_CONNECTOR_MANAGED") == "1",
        "package": package,
    }
    _post(server, token, "/api/v1/worker/connectors/hello", {"workerId": worker_id, "kinds": kinds.catalog(), "info": info})


def answer_probe(probe: dict[str, Any], roots: list[Path], state_root: Path) -> dict[str, Any]:
    """Answer one of the app's quick questions; never raises."""
    ctx = kinds.Context(roots=roots, state_dir=state_root)
    try:
        result = kinds.run_probe(probe["kind"], probe["action"], probe.get("config") or {}, probe.get("secrets") or {}, ctx)
        return {"ok": True, "result": json.loads(json.dumps(result, default=str))}
    except Exception as exc:  # noqa: BLE001 - every failure goes back to the form
        return {"ok": False, "error": friendly_error(exc)}


def friendly_error(exc: BaseException) -> str:
    """The message a person can act on (drivers wrap the useful part)."""
    text = str(getattr(exc, "orig", None) or exc).strip().splitlines()
    first = next((line for line in text if line.strip()), type(exc).__name__)
    return first[:600]


class SideLoop(threading.Thread):
    """Check-ins and the app's quick questions, on their own thread.

    A sync can run for many minutes. Done between syncs, check-ins would stop
    and the app would call the runner offline ("no runner offers …"), and
    Test connection or Load tables would wait for the sync to end. Here they
    go on while a sync runs. It also ends the process when the server that
    started it is gone, even in the middle of a sync.
    """

    def __init__(self, server: str, token: str, worker_id: str, roots: list[Path], state_root: Path, *, hello_every: float = HELLO_EVERY, probe_poll: float = PROBE_POLL):
        super().__init__(name="connector-side-loop", daemon=True)
        self.server, self.token, self.worker_id = server, token, worker_id
        self.roots, self.state_root = roots, state_root
        self.hello_every, self.probe_poll = hello_every, probe_poll
        self.stopping = threading.Event()
        self.checked_in = threading.Event()

    def stop(self) -> None:
        self.stopping.set()

    def run(self) -> None:
        last_hello = 0.0
        while not self.stopping.is_set():
            if not parent_alive():
                print("[connectors] the server stopped; exiting", flush=True)
                os._exit(0)
            if time.time() - last_hello > self.hello_every:
                try:
                    hello(self.server, self.token, self.worker_id, self.roots)
                    last_hello = time.time()
                    self.checked_in.set()
                except (urllib.error.URLError, OSError, ValueError) as exc:
                    print(f"[connectors] check-in failed: {exc}", flush=True)
            # Answer queued questions back to back, then wait a little.
            if not self.answer_one():
                self.stopping.wait(self.probe_poll)

    def answer_one(self) -> bool:
        """Claim and answer one probe; whether there was one."""
        try:
            probe = _post(self.server, self.token, "/api/v1/worker/connectors/probes/claim", {"workerId": self.worker_id}).get("probe")
        except (urllib.error.URLError, OSError, ValueError) as exc:
            print(f"[connectors] probe claim failed: {exc}", flush=True)
            return False
        if not probe:
            return False
        answer = answer_probe(probe, self.roots, self.state_root)
        print(f"[connectors] probe {probe['kind']}/{probe['action']}: {'ok' if answer['ok'] else answer['error']}", flush=True)
        try:
            _post(self.server, self.token, f"/api/v1/worker/connectors/probes/{probe['id']}/finish", answer)
        except (urllib.error.URLError, OSError, ValueError) as exc:
            print(f"[connectors] probe reply failed: {exc}", flush=True)
        return True


def parent_alive() -> bool:
    """A runner the server started stops when the server does."""
    parent = os.environ.get("LLM_WIKI_PARENT_PID")
    if not parent:
        return True
    try:
        os.kill(int(parent), 0)
        return os.getppid() == int(parent)
    except (OSError, ValueError):
        return False


def main() -> int:
    server = os.environ.get("LLM_WIKI_SERVER_URL", "http://127.0.0.1:8080").rstrip("/")
    token = os.environ.get("LLM_WIKI_WORKER_TOKEN", "")
    if not token:
        print("LLM_WIKI_WORKER_TOKEN is required", file=sys.stderr)
        return 2
    state_root = Path(os.environ.get("LLM_WIKI_CONNECTOR_STATE", "~/.llm-wiki-connectors")).expanduser()
    state_root.mkdir(parents=True, exist_ok=True)
    roots = allowed_roots()
    poll = float(os.environ.get("LLM_WIKI_CONNECTOR_POLL", "15"))
    once = "--once" in sys.argv
    worker_id = f"connectors-{socket.gethostname()}-{os.getpid()}"
    os.environ.setdefault("RUNTIME__DLTHUB_TELEMETRY", "false")
    plugins = kinds.load_plugins()
    print(
        f"[connectors] {worker_id} polling {server}; kinds: {', '.join(k['id'] for k in kinds.catalog())}"
        f"{f' (plugins: {chr(44).join(plugins)})' if plugins else ''}; folders allowed under: {', '.join(map(str, roots)) or '(none)'}",
        flush=True,
    )
    side = SideLoop(server, token, worker_id, roots, state_root, probe_poll=float(os.environ.get("LLM_WIKI_CONNECTOR_PROBE_POLL", str(PROBE_POLL))))
    side.start()
    # Claim connectors only once the server knows this runner and its kinds.
    side.checked_in.wait(timeout=HELLO_EVERY)
    while True:
        try:
            claimed = _post(server, token, "/api/v1/worker/connectors/claim", {"workerId": worker_id})
        except (urllib.error.URLError, OSError, ValueError) as exc:
            print(f"[connectors] claim failed: {exc}", flush=True)
            claimed = {}
        connector = claimed.get("connector")
        if connector:
            started = time.time()
            try:
                totals = run_connector(connector, server=server, token=token, state_root=state_root, roots=roots, secrets=claimed.get("secrets") or {})
                outcome = {"ok": True, "summary": {**totals, "seconds": round(time.time() - started, 1)}}
                print(f"[connectors] {connector['name']} ({connector['id']}): {json.dumps(totals)}", flush=True)
            except Exception as exc:  # noqa: BLE001 - report every failure to the server
                outcome = {"ok": False, "error": friendly_error(exc)[:2000], "summary": {"seconds": round(time.time() - started, 1)}}
                print(f"[connectors] {connector['name']} ({connector['id']}) failed: {exc}", flush=True)
                traceback.print_exc()
            try:
                _post(server, token, f"/api/v1/worker/connectors/{connector['id']}/finish", outcome)
            except (urllib.error.URLError, OSError, ValueError) as exc:
                print(f"[connectors] reporting failed: {exc}", flush=True)
            if once:
                return 0 if outcome["ok"] else 1
            continue
        if once:
            return 0
        time.sleep(poll)


if __name__ == "__main__":
    sys.exit(main())
