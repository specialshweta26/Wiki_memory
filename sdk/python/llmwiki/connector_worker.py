"""Run the connectors configured in the Agilitas-Mind web app (Settings → Connectors).

    pip install -e "sdk/python[dlt]"
    LLM_WIKI_SERVER_URL=http://127.0.0.1:8080 LLM_WIKI_WORKER_TOKEN=... \\
    LLM_WIKI_CONNECTOR_ROOTS=/srv/shared-notes python -m llmwiki.connector_worker

The worker polls the server for a due connector (asked for with "Run now",
or its schedule has come), runs it as a dlt pipeline acting as the
connector's owner, and reports the outcome. Everything it syncs goes
through ``POST /projects/{id}/sync/{connector}``, so the owner's access
applies and the server's ledger keeps it idempotent.

Environment:

- ``LLM_WIKI_SERVER_URL``, ``LLM_WIKI_WORKER_TOKEN``: as for the ingest worker.
- ``LLM_WIKI_CONNECTOR_ROOTS``: folders (``:``-separated) that folder
  connectors may read; a folder outside them is refused. Unset: none.
- ``LLM_WIKI_CONNECTOR_STATE``: where each connector's dlt state is kept
  (default ``~/.llm-wiki-connectors``). Keep it between runs.
- Secrets: a config value ``"env:NAME"`` is read from this process's
  environment; secrets are never stored by the server. A ``sql_database``
  connector's connection string is always one (``"connection":
  "env:CRM_DB_URL"``); install the database's driver here (``psycopg2-binary``
  for Postgres, ``pymysql`` for MySQL).
"""

from __future__ import annotations

import json
import os
import socket
import sys
import time
import traceback
import uuid
import urllib.error
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

from llmwiki.client import MemoryClient

SUMMARY_KEYS = ("added", "updated", "unchanged", "deleted", "unknown", "errors")


def resolve_env(value: Any) -> Any:
    """Replace every ``"env:NAME"`` string with the environment variable's value."""
    if isinstance(value, str) and value.startswith("env:"):
        name = value[4:].strip()
        if name not in os.environ:
            raise KeyError(f"environment variable {name} is not set on the connector worker")
        return os.environ[name]
    if isinstance(value, dict):
        return {k: resolve_env(v) for k, v in value.items()}
    if isinstance(value, list):
        return [resolve_env(v) for v in value]
    return value


def sqlalchemy_url(url: str) -> str:
    """``postgres://`` (Heroku, Supabase, many dashboards) as SQLAlchemy spells it."""
    url = str(url or "").strip()
    return "postgresql://" + url[len("postgres://"):] if url.startswith("postgres://") else url


def allowed_roots(raw: str | None = None) -> list[Path]:
    text = os.environ.get("LLM_WIKI_CONNECTOR_ROOTS", "") if raw is None else raw
    return [Path(p).expanduser().resolve() for p in text.split(":") if p.strip()]


def check_folder(path: str, roots: list[Path]) -> Path:
    """The folder, if it is inside an allowed root (symlinks resolved)."""
    folder = Path(path).expanduser().resolve()
    if not any(folder == root or root in folder.parents for root in roots):
        raise PermissionError(f"{folder} is outside LLM_WIKI_CONNECTOR_ROOTS on the connector worker")
    return folder


def build_source(connector: dict[str, Any], roots: list[Path]) -> Any:
    """The dlt source a connector describes."""
    kind = connector.get("kind")
    config = dict(connector.get("config") or {})
    config.pop("mapping", None)
    if kind == "folder":
        from llmwiki.dlt_sources import folder_files

        return folder_files(str(check_folder(str(config.get("path", "")), roots)))
    if kind == "sql_database":
        from dlt.sources.sql_database import sql_database

        kwargs: dict[str, Any] = {"credentials": sqlalchemy_url(resolve_env(config.get("connection"))), "resolve_foreign_keys": True}
        if config.get("tables"):
            kwargs["table_names"] = list(config["tables"])
        if config.get("schema"):
            kwargs["schema"] = config["schema"]
        return sql_database(**kwargs)
    if kind == "rest_api":
        from dlt.sources.rest_api import rest_api_source

        return rest_api_source(resolve_env(config))
    raise ValueError(f"unknown connector kind: {kind}")


def run_connector(
    connector: dict[str, Any],
    *,
    server: str,
    token: str,
    state_root: Path,
    roots: list[Path],
    client: MemoryClient | None = None,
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

    given = (connector.get("config") or {}).get("mapping") or {}
    mapping: dict[str, Any] = {k: v for k, v in given.items() if k in ("id_column", "title_column", "url_column")}
    mode = connector.get("mode") or "documents"
    if mode == "records" and isinstance(given.get("records"), dict):
        mapping["records"] = given["records"]
    # A database is read in full each run: a snapshot, so rows deleted upstream go too.
    snapshot = connector.get("kind") == "sql_database" and mode != "messages"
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
    info = pipeline.run(build_source(connector, roots))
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
    print(f"[connectors] {worker_id} polling {server}; folders allowed under: {', '.join(map(str, roots)) or '(none)'}", flush=True)
    while True:
        try:
            connector = _post(server, token, "/api/v1/worker/connectors/claim", {"workerId": worker_id}).get("connector")
        except (urllib.error.URLError, OSError, ValueError) as exc:
            print(f"[connectors] claim failed: {exc}", flush=True)
            connector = None
        if connector:
            started = time.time()
            try:
                totals = run_connector(connector, server=server, token=token, state_root=state_root, roots=roots)
                outcome = {"ok": True, "summary": {**totals, "seconds": round(time.time() - started, 1)}}
                print(f"[connectors] {connector['name']} ({connector['id']}): {json.dumps(totals)}", flush=True)
            except Exception as exc:  # noqa: BLE001 - report every failure to the server
                outcome = {"ok": False, "error": str(exc)[:2000], "summary": {"seconds": round(time.time() - started, 1)}}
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
