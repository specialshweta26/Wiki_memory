"""Load any dlt source into Agilitas-Mind and keep it in sync.

dlt (https://dlthub.com) handles extraction, auth, pagination and
incremental cursors for hundreds of sources; this module is the last mile, a
dlt destination that sends each batch to Agilitas-Mind::

    import dlt
    from llmwiki.dlt import agilitas_mind

    pipeline = dlt.pipeline("notion_handbook", destination=agilitas_mind(connector="notion"))
    pipeline.run(notion_pages())

Two modes:

- ``documents`` (default): each row is a document — ``id``, ``title``,
  ``content`` (or ``text`` / ``body``), ``url``, ``updated_at``, an optional
  ``folder`` — sent to ``POST /projects/{id}/sync/{connector}``. The server
  keeps a ledger, so unchanged rows are no-ops, new and changed ones become
  source files that are ingested into the wiki, and rows marked deleted (dlt's
  ``hard_delete`` column, ``_deleted`` by default) are removed together with
  the wiki pages, passages and graph facts built from them.
- ``messages``: each row is a chat message — ``id``, ``thread_id``,
  ``speaker``, ``text``, ``sent_at``, optional ``user_id`` — added to memory
  in threads, dated by ``sent_at``.

Use ``write_disposition="merge"`` with a primary key on the resource; a custom
destination applies no disposition itself, so merge and delete semantics live
on the server. Keep the pipeline's ``pipelines_dir`` between runs (dlt cannot
restore a custom destination's incremental state); if it is lost, the next run
re-reads everything and the ledger turns it into no-ops.

Needs ``pip install "llmwiki[dlt]"``.
"""

from __future__ import annotations

import re
from collections import defaultdict
from datetime import date, datetime
from typing import Any, Callable, Iterable, Mapping

from llmwiki.client import MemoryClient
from llmwiki.errors import LlmWikiError

CONTENT_COLUMNS = ("content", "text", "body", "markdown")
TOMBSTONE_COLUMNS = ("_deleted", "deleted", "is_deleted")
UPDATED_COLUMNS = ("updated_at", "last_edited_time", "modified_at", "modification_date", "updated")
FOLDER_COLUMNS = ("folder", "path", "relative_path")
MESSAGE_TEXT_COLUMNS = ("text", "content", "body", "message")
MESSAGE_TIME_COLUMNS = ("sent_at", "ts", "timestamp", "created_at", "date")
MESSAGE_SPEAKER_COLUMNS = ("speaker", "author", "user", "sender", "from")
THREAD_COLUMNS = ("thread_id", "thread", "channel", "conversation_id", "session_id")
# Messages per memory call: the size LoCoMo was measured with keeps detail.
MESSAGES_PER_ADD = 8

_SPACE_TIME = re.compile(r"^(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}(:\d{2}(\.\d+)?)?([+-]\d{2}:?\d{2}|Z)?)$")


def iso(value: Any) -> str | None:
    """A timestamp as ISO 8601 with ``T``; dlt hands out datetimes, and its
    text form (``2026-11-01 00:00:00+00:00``) uses a space the API rejects."""
    if value is None or value == "":
        return None
    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, date):
        return value.isoformat()
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return datetime.fromtimestamp(value / 1000 if value > 1e11 else value).astimezone().isoformat()
    text = str(value).strip()
    match = _SPACE_TIME.match(text)
    return f"{match.group(1)}T{match.group(2)}" if match else text


def table_keys(table: Mapping[str, Any] | None) -> tuple[list[str], str | None]:
    """Primary key columns and the hard-delete column from a dlt table schema."""
    columns = (table or {}).get("columns") or {}
    keys = [name for name, col in columns.items() if isinstance(col, Mapping) and col.get("primary_key")]
    deleted = next((name for name, col in columns.items() if isinstance(col, Mapping) and col.get("hard_delete")), None)
    return keys, deleted


def _is_deleted(row: Mapping[str, Any], column: str | None) -> bool:
    """dlt's hard_delete rule: a bool column deletes on True; any other type on a non-null value."""
    for name in ([column] if column else []) + [c for c in TOMBSTONE_COLUMNS if c != column]:
        if name in row:
            value = row[name]
            if isinstance(value, bool):
                return value
            if name == column:
                return value is not None
    return False


def _first(row: Mapping[str, Any], names: Iterable[str]) -> tuple[str | None, Any]:
    for name in names:
        value = row.get(name)
        if value not in (None, ""):
            return name, value
    return None, None


def _row_id(row: Mapping[str, Any], keys: list[str], id_column: str | None) -> str:
    if id_column:
        return str(row.get(id_column) or "")
    if keys:
        return ":".join(str(row.get(k, "")) for k in keys)
    return str(row.get("id") or "")


def _folder(row: Mapping[str, Any]) -> str | None:
    # Cognee-style tree position: {"ancestors": [{"name": ...}, ...]}, nearest first.
    structure = row.get("cognee_structure") or row.get("structure")
    if isinstance(structure, Mapping) and isinstance(structure.get("ancestors"), list):
        names = [str(a.get("name") or "").strip() for a in structure["ancestors"] if isinstance(a, Mapping)]
        names = [n for n in reversed(names) if n]
        if names:
            return "/".join(names)
    _, value = _first(row, FOLDER_COLUMNS)
    return str(value).strip("/") if value else None


def _render_fields(row: Mapping[str, Any], skip: set[str]) -> str:
    """A row with no text column, as ``field: value`` lines (tables, CRM records)."""
    lines = []
    for name, value in row.items():
        if name in skip or name.startswith("_dlt") or value in (None, ""):
            continue
        lines.append(f"- **{name}**: {value}")
    return "\n".join(lines)


def to_documents(
    rows: Iterable[Mapping[str, Any]],
    table: Mapping[str, Any] | None = None,
    *,
    id_column: str | None = None,
    title_column: str = "title",
    url_column: str = "url",
) -> tuple[list[dict[str, Any]], list[str]]:
    """Map rows to the sync API's upserts and deleted ids."""
    keys, deleted_column = table_keys(table)
    upserts: list[dict[str, Any]] = []
    deletes: list[str] = []
    for raw in rows:
        row = dict(raw)
        record_id = _row_id(row, keys, id_column)
        if not record_id:
            continue
        if _is_deleted(row, deleted_column):
            deletes.append(record_id)
            continue
        content_column, content = _first(row, CONTENT_COLUMNS)
        updated_column, updated = _first(row, UPDATED_COLUMNS)
        used = {title_column, url_column, "id", "cognee_structure", "structure", "cognee_node_set", *keys, *TOMBSTONE_COLUMNS, *FOLDER_COLUMNS}
        used.update(c for c in (content_column, updated_column, id_column) if c)
        if content is None:
            content = _render_fields(row, used)
        metadata = {
            k: (iso(v) if isinstance(v, (datetime, date)) else v)
            for k, v in row.items()
            if k not in used and not k.startswith("_dlt") and isinstance(v, (str, int, float, bool, datetime, date)) and v != ""
        }
        doc: dict[str, Any] = {
            "id": record_id,
            "title": str(row.get(title_column) or ""),
            "content": str(content),
        }
        if row.get(url_column):
            doc["url"] = str(row[url_column])
        if updated is not None:
            doc["updatedAt"] = iso(updated)
        folder = _folder(row)
        if folder:
            doc["folder"] = folder
        if metadata:
            doc["metadata"] = metadata
        upserts.append(doc)
    return upserts, deletes


def to_message_turns(rows: Iterable[Mapping[str, Any]], *, default_thread: str = "default") -> dict[str, list[dict[str, Any]]]:
    """Group message rows by thread, oldest first: ``{thread: [{speaker, text, sentAt, userId}]}``."""
    threads: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for raw in rows:
        row = dict(raw)
        if _is_deleted(row, None):
            continue
        _, text = _first(row, MESSAGE_TEXT_COLUMNS)
        if not text:
            continue
        _, thread = _first(row, THREAD_COLUMNS)
        _, speaker = _first(row, MESSAGE_SPEAKER_COLUMNS)
        _, sent = _first(row, MESSAGE_TIME_COLUMNS)
        threads[str(thread or default_thread)].append(
            {"speaker": str(speaker or "user"), "text": str(text), "sentAt": iso(sent), "userId": str(row.get("user_id") or "")}
        )
    for turns in threads.values():
        turns.sort(key=lambda t: t["sentAt"] or "")
    return dict(threads)


def _terminal(exc: Exception) -> bool:
    """4xx: a bad key, project or payload — retrying the batch cannot help."""
    status = getattr(exc, "status", None)
    return isinstance(exc, LlmWikiError) and isinstance(status, int) and 400 <= status < 500


def send_documents(client: MemoryClient, connector: str, table: Mapping[str, Any], rows: list[Mapping[str, Any]], **mapping: Any) -> dict[str, Any] | None:
    """One batch of document rows to the sync API (what the destination calls)."""
    upserts, deletes = to_documents(rows, table, **mapping)
    if not upserts and not deletes:
        return None
    name = re.sub(r"[^a-z0-9_-]+", "_", str(table.get("name") or "items").lower()).strip("_") or "items"
    return client.sync_documents(connector, table=name, upserts=upserts, deletes=deletes)


def send_messages(client: MemoryClient, connector: str, rows: list[Mapping[str, Any]], *, user_id: str = "") -> int:
    """Add message rows to memory, a few per call per thread, each dated."""
    calls = 0
    for thread, turns in to_message_turns(rows).items():
        for start in range(0, len(turns), MESSAGES_PER_ADD):
            part = turns[start : start + MESSAGES_PER_ADD]
            messages = [
                {"role": t["speaker"], "content": f"[{t['sentAt']}] {t['speaker']}: {t['text']}" if t["sentAt"] else f"{t['speaker']}: {t['text']}"}
                for t in part
            ]
            owner = user_id or next((t["userId"] for t in part if t["userId"]), "")
            client.add(messages, user_id=owner, run_id=connector, session_id=f"{connector}:{thread}", timestamp=part[-1]["sentAt"])
            calls += 1
    return calls


def agilitas_mind(
    *,
    connector: str,
    project_id: str | None = None,
    client: MemoryClient | None = None,
    mode: str = "documents",
    batch_size: int = 50,
    user_id: str = "",
    on_result: Callable[[dict[str, Any]], None] | None = None,
    **mapping: Any,
) -> Any:
    """A dlt destination that syncs every batch into Agilitas-Mind.

    ``connector`` names the source (lowercase, e.g. ``notion``); records land
    under ``raw/sources/<connector>/<table>/``. ``client`` defaults to a
    ``MemoryClient`` configured from ``LLM_WIKI_API_BASE_URL`` /
    ``LLM_WIKI_API_TOKEN``. ``mapping`` passes ``id_column``,
    ``title_column`` or ``url_column`` when a source names them differently.
    ``on_result`` receives each batch's sync response (documents mode).
    """
    try:
        import dlt
        from dlt.common.destination.exceptions import DestinationTerminalException
    except ImportError as exc:  # pragma: no cover - exercised only without the extra
        raise ImportError('Install dlt to use this destination: pip install "llmwiki[dlt]"') from exc
    if mode not in ("documents", "messages"):
        raise ValueError("mode must be 'documents' or 'messages'")
    target = client or MemoryClient(project_id=project_id)

    @dlt.destination(
        batch_size=batch_size,
        name="agilitas_mind",
        naming_convention="direct",
        max_table_nesting=0,
        skip_dlt_columns_and_tables=True,
        max_parallel_load_jobs=1,
        loader_parallelism_strategy="sequential",
    )
    def agilitas_mind_destination(items: Any, table: Any) -> None:
        rows = [dict(item) for item in items]
        try:
            if mode == "messages":
                send_messages(target, connector, rows, user_id=user_id)
            else:
                result = send_documents(target, connector, table, rows, **mapping)
                if result is not None and on_result is not None:
                    on_result(result)
        except Exception as exc:
            if _terminal(exc):
                raise DestinationTerminalException(str(exc)) from exc
            raise

    return agilitas_mind_destination
