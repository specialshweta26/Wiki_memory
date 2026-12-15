"""Load any dlt source into Memoryx and keep it in sync.

dlt (https://dlthub.com) handles extraction, auth, pagination and
incremental cursors for hundreds of sources; this module is the last mile, a
dlt destination that sends each batch to Memoryx::

    import dlt
    from llmwiki.dlt import memoryx

    pipeline = dlt.pipeline("notion_handbook", destination=memoryx(connector="notion"))
    pipeline.run(notion_pages())

Two modes:

- ``documents`` (default): each row is a document — ``id``, ``title``,
  ``content`` (or ``text`` / ``body``), ``url``, ``updated_at``, an optional
  ``folder`` — sent to ``POST /projects/{id}/sync/{connector}``. The server
  keeps a ledger, so unchanged rows are no-ops, new and changed ones become
  source files that are ingested into the wiki, and rows marked deleted (dlt's
  ``hard_delete`` column, ``_deleted`` by default) are removed together with
  the wiki pages, passages and graph facts built from them.
- ``records``: each row is an entity in the knowledge graph, written
  directly with no LLM — its columns become facts, and foreign keys (dlt's
  ``references`` table hint, which ``sql_database`` fills from the database,
  or ``records={"orders": {"relations": [{"column": "customer_id", "table":
  "customers"}]}}``) become relations to the rows they point at. Sent to
  ``POST /projects/{id}/records/{connector}``; deletes work as for documents.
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
    """Group message rows by thread, oldest first: ``{thread: [{id, speaker, text, sentAt, userId}]}``."""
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
            {
                "id": str(row["id"]) if row.get("id") not in (None, "") else None,
                "speaker": str(speaker or "user"),
                "text": str(text),
                "sentAt": iso(sent),
                "userId": str(row.get("user_id") or ""),
            }
        )
    for turns in threads.values():
        turns.sort(key=lambda t: t["sentAt"] or "")
    return dict(threads)


RECORD_ID_COLUMN = "_record_id"


def _plain(value: Any) -> Any:
    """A value the API can take as JSON (dates as ISO text)."""
    if isinstance(value, (datetime, date)):
        return iso(value)
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, Mapping):
        return {str(k): _plain(v) for k, v in value.items()}
    if value is None or isinstance(value, (str, int, float, bool)):
        return value
    return str(value)


def table_relations(table: Mapping[str, Any] | None) -> list[dict[str, Any]]:
    """Relations from a dlt table's ``references`` hint (single-column foreign keys)."""
    relations = []
    for ref in (table or {}).get("references") or []:
        if not isinstance(ref, Mapping):
            continue
        columns = list(ref.get("columns") or [])
        target = ref.get("referenced_table")
        if not columns or not target:
            continue
        relation: dict[str, Any] = {"table": sync_table_name({"name": target})}
        if len(columns) == 1:
            relation["column"] = columns[0]
        else:
            # A multi-column key: the target row's id is these values joined with ":".
            relation["columns"] = columns
        if ref.get("label"):
            relation["predicate"] = str(ref["label"])
        relations.append(relation)
    return relations


def record_id_column(table: Mapping[str, Any] | None, id_column: str | None = None) -> str:
    """The column the server takes a row's id from: the one given, the table's
    single primary key, else ``_record_id`` (compound keys, joined with ``:``)."""
    keys, _ = table_keys(table)
    if id_column:
        return id_column
    if len(keys) == 1:
        return keys[0]
    return RECORD_ID_COLUMN if keys else "id"


def to_records(
    rows: Iterable[Mapping[str, Any]],
    table: Mapping[str, Any] | None = None,
    *,
    id_column: str | None = None,
) -> tuple[list[dict[str, Any]], list[str]]:
    """Map rows to the records API's upserts and deleted ids; rows with a
    compound key get it as ``_record_id`` (see ``record_id_column``)."""
    keys, deleted_column = table_keys(table)
    compound = record_id_column(table, id_column) == RECORD_ID_COLUMN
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
        clean = {k: _plain(v) for k, v in row.items() if not k.startswith("_dlt") and k not in TOMBSTONE_COLUMNS and k != deleted_column}
        if compound:
            clean[RECORD_ID_COLUMN] = record_id
        upserts.append(clean)
    return upserts, deletes


def send_records(
    client: MemoryClient,
    connector: str,
    table: Mapping[str, Any],
    rows: list[Mapping[str, Any]],
    *,
    run_id: str | None = None,
    records: Mapping[str, Mapping[str, Any]] | None = None,
    id_column: str | None = None,
) -> dict[str, Any] | None:
    """One batch of rows to the records API. ``records[table]`` may set
    ``entity_type``, ``name_column`` and ``relations`` (added to those dlt knows)."""
    upserts, deletes = to_records(rows, table, id_column=id_column)
    if not upserts and not deletes:
        return None
    name = sync_table_name(table)
    spec = dict((records or {}).get(name) or {})
    def rel_key(r: Mapping[str, Any]) -> str:
        return r.get("column") or "+".join(r.get("columns") or [])

    relations = {rel_key(r): r for r in table_relations(table)}
    for relation in spec.get("relations") or []:
        relations[rel_key(relation)] = dict(relation)
    # A row that points at another table names it by that table's mapped
    # type (an approved ontology's), not the raw table name.
    for relation in relations.values():
        target = (records or {}).get(relation.get("table") or "") or {}
        if not relation.get("entity_type") and isinstance(target, Mapping) and target.get("entity_type"):
            relation["entity_type"] = target["entity_type"]
    kwargs: dict[str, Any] = {
        "table": name,
        "upserts": upserts,
        "deletes": deletes,
        "id_column": record_id_column(table, id_column),
        "relations": list(relations.values()),
    }
    for key in ("entity_type", "name_column", "value_columns"):
        if spec.get(key):
            kwargs[key] = spec[key]
    if run_id:
        kwargs["run_id"] = run_id
    return client.sync_records(connector, **kwargs)


def _terminal(exc: Exception) -> bool:
    """4xx: a bad key, project or payload — retrying the batch cannot help."""
    status = getattr(exc, "status", None)
    return isinstance(exc, LlmWikiError) and isinstance(status, int) and 400 <= status < 500


def sync_table_name(table: Mapping[str, Any] | None) -> str:
    """The sync API's table name for a dlt table: lowercase letters, digits, ``_`` and ``-``."""
    return re.sub(r"[^a-z0-9_-]+", "_", str((table or {}).get("name") or "items").lower()).strip("_") or "items"


def send_documents(
    client: MemoryClient,
    connector: str,
    table: Mapping[str, Any],
    rows: list[Mapping[str, Any]],
    *,
    run_id: str | None = None,
    **mapping: Any,
) -> dict[str, Any] | None:
    """One batch of document rows to the sync API (what the destination calls)."""
    upserts, deletes = to_documents(rows, table, **mapping)
    if not upserts and not deletes:
        return None
    name = sync_table_name(table)
    if run_id:
        return client.sync_documents(connector, table=name, upserts=upserts, deletes=deletes, run_id=run_id)
    return client.sync_documents(connector, table=name, upserts=upserts, deletes=deletes)


def deleted_message_ids(rows: Iterable[Mapping[str, Any]], table: Mapping[str, Any] | None = None) -> list[str]:
    """Ids of message rows marked deleted (dlt's hard_delete column)."""
    keys, deleted_column = table_keys(table)
    return [_row_id(dict(r), keys, None) for r in rows if _is_deleted(dict(r), deleted_column) and _row_id(dict(r), keys, None)]


def send_messages(client: MemoryClient, connector: str, rows: list[Mapping[str, Any]], *, user_id: str = "", table: Mapping[str, Any] | None = None) -> int:
    """Add message rows to memory, a few per call per thread, each dated; forget
    messages marked deleted together with what was learned from them."""
    calls = 0
    gone = deleted_message_ids(rows, table)
    if gone:
        client.forget_messages(gone, user_id=user_id, run_id=connector)
        calls += 1
    for thread, turns in to_message_turns(rows).items():
        for start in range(0, len(turns), MESSAGES_PER_ADD):
            part = turns[start : start + MESSAGES_PER_ADD]
            messages = [
                {
                    "role": t["speaker"],
                    "content": f"[{t['sentAt']}] {t['speaker']}: {t['text']}" if t["sentAt"] else f"{t['speaker']}: {t['text']}",
                    **({"id": t["id"]} if t["id"] else {}),
                }
                for t in part
            ]
            owner = user_id or next((t["userId"] for t in part if t["userId"]), "")
            client.add(messages, user_id=owner, run_id=connector, session_id=f"{connector}:{thread}", timestamp=part[-1]["sentAt"])
            calls += 1
    return calls


def memoryx(
    *,
    connector: str,
    project_id: str | None = None,
    client: MemoryClient | None = None,
    mode: str = "documents",
    batch_size: int = 50,
    user_id: str = "",
    on_result: Callable[[dict[str, Any]], None] | None = None,
    run_id: str | None = None,
    on_table: Callable[[str], None] | None = None,
    records: Mapping[str, Mapping[str, Any]] | None = None,
    **mapping: Any,
) -> Any:
    """A dlt destination that syncs every batch into Memoryx.

    ``connector`` names the source (lowercase, e.g. ``notion``); records land
    under ``raw/sources/<connector>/<table>/``. ``client`` defaults to a
    ``MemoryClient`` configured from ``LLM_WIKI_API_BASE_URL`` /
    ``LLM_WIKI_API_TOKEN``. ``mapping`` passes ``id_column``,
    ``title_column`` or ``url_column`` when a source names them differently.
    ``on_result`` receives each batch's sync response (documents mode).
    ``run_id`` stamps every record sent as part of one full load (see
    ``sync_snapshot``); ``on_table`` is told each table name it sees.
    ``records`` (records mode) maps a table to ``entity_type``,
    ``name_column``, ``value_columns`` (columns whose values become shared
    entities, e.g. country) and extra ``relations``.
    """
    try:
        import dlt
        from dlt.common.destination.exceptions import DestinationTerminalException
    except ImportError as exc:  # pragma: no cover - exercised only without the extra
        raise ImportError('Install dlt to use this destination: pip install "llmwiki[dlt]"') from exc
    if mode not in ("documents", "messages", "records"):
        raise ValueError("mode must be 'documents', 'messages' or 'records'")
    target = client or MemoryClient(project_id=project_id)

    @dlt.destination(
        batch_size=batch_size,
        name="agilitas_mind",  # dlt keeps pipeline state under this name; unchanged so existing pipelines continue
        naming_convention="direct",
        max_table_nesting=0,
        skip_dlt_columns_and_tables=True,
        max_parallel_load_jobs=1,
        loader_parallelism_strategy="sequential",
    )
    def memoryx_destination(items: Any, table: Any) -> None:
        rows = [dict(item) for item in items]
        if on_table is not None:
            on_table(sync_table_name(table))
        try:
            if mode == "messages":
                send_messages(target, connector, rows, user_id=user_id, table=table)
            elif mode == "records":
                result = send_records(target, connector, table, rows, run_id=run_id, records=records, id_column=mapping.get("id_column"))
                if result is not None and on_result is not None:
                    on_result(result)
            else:
                result = send_documents(target, connector, table, rows, run_id=run_id, **mapping)
                if result is not None and on_result is not None:
                    on_result(result)
        except Exception as exc:
            if _terminal(exc):
                raise DestinationTerminalException(str(exc)) from exc
            raise

    return memoryx_destination



# The earlier name, kept so existing code keeps working.
agilitas_mind = memoryx

def sync_snapshot(
    data: Any,
    *,
    connector: str,
    pipeline_name: str | None = None,
    pipelines_dir: str | None = None,
    client: MemoryClient | None = None,
    project_id: str | None = None,
    allow_empty: bool = False,
    **mapping: Any,
) -> dict[str, Any]:
    """Load ``data`` in full and make the project match it.

    For sources that yield every record each run (no incremental cursor): each
    record is synced as usual, then for every table seen, records that were
    not in this load are removed, as deletes are. A load that sent nothing is
    refused by the server unless ``allow_empty``. Returns ``{table: finish
    response}``.
    """
    import uuid

    import dlt

    target = client or MemoryClient(project_id=project_id)
    run_id = f"run_{uuid.uuid4().hex}"
    tables: list[str] = []
    destination = memoryx(
        connector=connector,
        client=target,
        run_id=run_id,
        on_table=lambda name: tables.append(name) if name not in tables else None,
        **mapping,
    )
    kwargs: dict[str, Any] = {"destination": destination}
    if pipelines_dir:
        kwargs["pipelines_dir"] = pipelines_dir
    pipeline = dlt.pipeline(pipeline_name or f"agilitas_{connector}_snapshot", **kwargs)
    info = pipeline.run(data)
    info.raise_on_failed_jobs()
    return {name: target.sync_finish(connector, table=name, run_id=run_id, allow_empty=allow_empty) for name in tables}

