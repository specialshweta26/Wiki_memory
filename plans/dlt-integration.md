# dlt integration (2026-12-03, design)

Goal: any source dlt can read (Notion, Slack, Jira, Zendesk, Google Drive, SQL databases, REST APIs, files in S3/GCS) flows into
Agilitas-Mind and **stays in sync**: new and changed records are learned, deleted records are forgotten, and nothing is
learned twice. dlt ([dlthub.com/docs](https://dlthub.com/docs)) already solves extraction, pagination, auth, incremental
cursors and schema inference for 30+ verified sources and any REST API, so we build only the last mile.

Reference: Cognee's dlt integration ([docs.cognee.ai/integrations/dlt-integration](https://docs.cognee.ai/integrations/dlt-integration),
code read from cognee 1.6.11: `cognee/tasks/ingestion/ingest_dlt_source.py`, `resolve_dlt_sources.py`, `connectors/notion.py`).

## 1. What Cognee does, and what to copy

- **Two modes.** *Relational* sources (connection strings, `sql_database`, CSV) skip the LLM: tables, primary keys and foreign
  keys become graph nodes and edges deterministically, each row an embedded document. *Document* sources (Notion, Gmail,
  Linear, Slack…) yield rows with `id`, `title`, `content`, `url`, which go through normal LLM extraction.
- **A row contract for document connectors.** `primary_key="id"`, `write_disposition="merge"`, a `_deleted` bool column with
  dlt's `hard_delete` hint for tombstones, plus optional JSON columns for grouping (`cognee_node_set`) and tree position
  (`cognee_structure`: ancestors, nearest first).
- **Staging copy.** dlt loads into a staging database per dataset (Postgres or SQLite via dlt's `sqlalchemy` destination);
  Cognee reads rows back, hashes each one, and only new or changed rows are re-processed. A re-run of an unchanged source is
  a no-op; the next `cognify` purges artifacts of rows that changed or disappeared.
- **Costs of that choice.** Two copies of the data (staging + Cognee), `forget()` does not erase the staging copy
  (`drop_dlt_dataset` does), staging is keyed by dataset name only, and orphan cleanup runs only in foreground runs with delete
  permission.

Copy: the document row contract, tombstones via `hard_delete`, per-row content hashes, stable identity per
`(source, table, id)`, and the split between "learn with the LLM" and "map deterministically". Do not copy: the extra staging
database — Agilitas-Mind can keep a small sync ledger instead (§4.3).

## 2. Verified dlt behaviour (dlt 1.30, offline spike)

A `@dlt.destination` callable was fed three runs of a `merge` resource with a `hard_delete` column and an
`updated_at` incremental cursor (run 2: one row changed, one deleted, one new; run 3: the same data again, new process):

| Check | Result |
|---|---|
| Destination sees the schema | Yes: `write_disposition: merge`, `primary_key` on `id`, `hard_delete` on `_deleted`, column types |
| Tombstones reach the destination | Yes, as partial rows: `{"id": "a", "updated_at": …, "_deleted": true}` |
| Unchanged data on re-run | Skipped entirely (no destination call); incremental state persisted in `pipelines_dir` across processes |
| Timestamp format | `"2026-11-01 00:00:00+00:00"` (space, not `T`) — normalise before calling the API |

From the docs: a custom destination applies **no** write disposition (merge and delete are ours to implement), the batch is the
unit of retry (5 retries; `DestinationTerminalException` stops), calls may run on several threads, and its incremental state is
**not** restored from the destination — losing `pipelines_dir` means the next run re-reads everything. Every write must
therefore be idempotent, which the ledger provides.

## 3. Agilitas-Mind today: three lanes data can take

| Lane | Today | Fits |
|---|---|---|
| **Documents → wiki** | Files under `raw/sources/` become ingest jobs (`POST /api/v1/ingest` `enqueue`), which the Node worker runs through the two-step `autoIngest`; unchanged files are skipped by SHA-256 cache; source passages are indexed in pgvector | Notion pages, Confluence, Google Drive docs, Zendesk articles, web pages, PDFs |
| **Conversations → memory** | `POST /projects/{id}/memories` extracts memories and keeps messages as written, now with `timestamp` and event dates | Slack/Teams threads, support tickets' comment streams, email, meeting transcripts |
| **Records → knowledge graph** | Graph facts are LLM-extracted from passages; `ontology.json` sets entity types and relations | CRM, HR, project trackers, SQL tables |

Gaps that block a sync connector:

1. **No API to write or delete a source file with an agent key.** `/api/v1/upload` and `/api/v1/ingest` are session routes;
   the agent API can write wiki pages (`pages/write`) but not `raw/sources/`.
2. **No headless delete cascade.** Removing a source's wiki pages (`deleteSourceFiles` in `src/lib/source-lifecycle.ts`) runs
   in the app or browser. On the server nothing processes a deleted source unless a browser is open.
3. **No idempotency key.** Re-sending the same record creates `name (2).md` (upload keeps both files).

## 4. Design

### 4.1 Shape

```
dlt source (verified source / rest_api / sql_database / filesystem)
   │  incremental cursor, auth, pagination  (dlt)
   ▼
agilitas_mind destination  (@dlt.destination, Python, sdk/python: llmwiki.dlt)
   │  maps each batch by mode, normalises timestamps, one HTTP call per batch
   ▼
POST /api/v1/agent/projects/{id}/sync/{connector}   (new, idempotent, lwk_ key)
   │  sync ledger: (project, connector, table, external_id) → path, content hash, deleted
   ├─ documents → write raw/sources/<connector>/<table>/<slug>.md, enqueue ingest; tombstone → delete job
   ├─ messages  → memories add with timestamp, sessionId = thread, runId = connector
   └─ records   → (phase 3) graph facts mapped by ontology, no LLM
```

### 4.2 The destination (client side, ships in the Python SDK)

```python
import dlt
from llmwiki.dlt import agilitas_mind

dest = agilitas_mind(project_id="prj_handbook", connector="notion", mode="documents")  # LLM_WIKI_API_BASE_URL / TOKEN from env
pipeline = dlt.pipeline("notion_handbook", destination=dest, pipelines_dir=".dlt-state")
pipeline.run(notion_pages())          # any resource that yields the row contract below
```

- `@dlt.destination(batch_size=50, name="agilitas_mind", max_table_nesting=0)`: nested data stays JSON; `skip_dlt_columns_and_tables=True`.
- Reads `table["columns"]` to find the primary key and the `hard_delete` column, so any source's tombstone convention works.
- One HTTP request per batch (the retry unit); the server is idempotent, so a retried batch is harmless.
- `max_parallel_load_jobs=1` by default (the ingest queue is serial anyway).
- Raises `DestinationTerminalException` on 4xx (bad key, unknown project) so dlt does not retry hopeless batches.

**Row contract** (`mode="documents"`, same as Cognee's so its connectors port directly):

| Column | Use |
|---|---|
| `id` (primary key) | stable external id; ledger key |
| `title`, `content` (or `text`) | the document; Markdown preferred |
| `url` | provenance, kept in frontmatter and citations |
| `updated_at` | cursor; becomes the document date |
| `_deleted` (`hard_delete`) | tombstone → forget |
| `folder` or `structure` (JSON ancestors) | path under `raw/sources/<connector>/…` and the ingest folder context |
| anything else | kept as frontmatter (`metadata`) |

`mode="messages"`: `id`, `thread_id`, `speaker`, `text`, `sent_at`, optional `user_id` → memories with `timestamp=sent_at`,
`sessionId=thread_id`, `runId=connector`, batched per thread so extraction sees the exchange (2–8 messages per call, as
measured in the LoCoMo runs).

### 4.3 The server side: one sync endpoint and a ledger

`POST /api/v1/agent/projects/{id}/sync/{connector}` with `{ "table": "pages", "mode": "documents", "upserts": [...], "deletes": ["id", …] }`.

Ledger table `llmwiki_source_sync(project_key, connector, table_name, external_id, path, content_hash, updated_at, deleted_at)`:

- **Upsert:** hash `title + content + url + metadata`. Same hash → no-op (`"unchanged"`). New or changed → write
  `raw/sources/<connector>/<table>/<slug>-<shortid>.md` (frontmatter: `external_id`, `url`, `connector`, `updated_at`), record the
  hash, enqueue an ingest job (the existing unique index already collapses duplicate pending jobs).
- **Delete:** mark the ledger row, delete the file, enqueue a **delete job** (new job kind) that the worker runs through the
  same `deleteSourceFiles` cascade the app uses — this closes gap 2 for every source, not only dlt.
- **Full refresh** (`replace` disposition, or `?snapshot=true`): ids in the ledger but absent from the snapshot are deleted
  (Cognee's "database mirroring", without a staging copy).
- Returns per-row results (`added`, `updated`, `unchanged`, `deleted`) so the destination can log a sync summary.
- Permissions: the key's owner must be editor/owner on the project; files belong to that workspace like uploads.

Because the ledger lives in Postgres next to the project, losing the dlt `pipelines_dir` only costs a re-read, never duplicates.

### 4.4 Where pipelines run

1. **Phase 1 — client side.** Users run dlt themselves (laptop, cron, CI, Airflow) with the SDK destination. No secrets reach
   our server; every dlt source works on day one.
2. **Phase 2 — managed connectors.** A Python *connector worker* beside the Node ingest worker: connectors configured in the web
   app (source, schedule, project), credentials encrypted at rest like LLM keys, `pipelines_dir` on the worker volume, runs
   reported in the Activity panel. Start with Notion, Google Drive (filesystem `gdrive://`), Slack, Jira, Zendesk, `rest_api`.
3. **Phase 3 — structured records.** `mode="records"` maps tables to `ontology.json` entity types and foreign keys to relations,
   writing graph facts directly (no LLM), each row also embedded as a passage — Cognee's relational mode, on our graph.

## Status (2026-12-03): phase 1 built

- **Server:** `commands/source_sync.rs` — ledger `llmwiki_source_sync`, `POST /projects/{id}/sync/{connector}`
  (`{ table, upserts: [{id, title, content, url, updatedAt, folder, metadata}], deletes: [id] }`, at most 500 per
  request; editor or owner). Results per record: `added`, `updated`, `unchanged`, `deleted`, `unknown`, `error`.
  A record's file never moves, so a renamed page updates in place. Timestamps are read with or without the `T`.
- **Queue:** ingest jobs have a `kind`; `delete` jobs run the app's own cascade in the worker (`deleteSourceFiles`
  with the file already gone: wiki pages, passages, graph facts). The latest intent for a waiting source wins. On
  the desktop the sync rescans, and the file-change queue does the same.
- **SDK:** `llmwiki.dlt.agilitas_mind(connector=…, mode="documents" | "messages")` (`pip install "llmwiki[dlt]"`),
  `MemoryClient.sync_documents(...)`, and `examples/dlt_sync_folder.py` (a folder of notes, with tombstones for
  deleted files). Messages mode adds threads to memory, each message dated.
- **Checked end to end** on the local web app: two notes added and ingested; a re-run sent nothing; one note
  edited (re-ingested in place) and one deleted (its file and all five wiki pages built from it removed).

## Status (2026-12-03, later): deletes and phase 2 built

- **Snapshot deletes.** A full load (dlt `replace`, or any source that only lists what exists) sends a `runId` with
  each batch; `POST /projects/{id}/sync/{connector}/finish` (`{table, runId, allowEmpty?}`) then removes every
  record of that table the run did not mention. A run that mentioned nothing is refused with 409 unless
  `allowEmpty`, so an empty or failed extract never wipes a source. SDK: `llmwiki.dlt.sync_snapshot(data, …)`, or
  `MemoryClient.sync_finish(...)`.
- **Messages-mode deletes.** Messages keep their id: the conversation log stores it, and each memory extracted from
  a batch records the ids of the messages it was drawn from (by the words they share; every id in the batch when
  nothing tells them apart, so a forget never leaves something behind). `POST /projects/{id}/memories/forget-messages`
  (`{ids, userId?, agentId?, runId?}`) removes those messages and those memories; tombstoned message rows in
  `mode="messages"` call it.
- **Managed connectors (phase 2, web app).** Settings → Connectors stores a connector per project (`folder` or
  `rest_api` with dlt's `rest_api_source` config; documents or messages mode; manual, hourly, 6-hourly or daily)
  in `llmwiki_connectors`. "Run now" queues a run; `python -m llmwiki.connector_worker` claims due connectors
  (`/api/v1/worker/connectors/claim`), runs them as a dlt pipeline acting as the connector's owner through the same
  sync endpoint, and reports counts or the error (`…/finish`), shown on the connector. Secrets are never stored:
  a config value `"env:NAME"` is read from the worker's environment, and any inline value under a secret-looking
  key is refused. Folder connectors may only read under `LLM_WIKI_CONNECTOR_ROOTS`. A run stuck for two hours is
  claimed again.
- **Checked end to end** on the local web app: a folder connector added 2 notes; with one edited and one deleted
  the next run reported `updated 1, deleted 1` and the deleted note's file was gone; a third run reported nothing;
  a folder outside the allowed roots failed with that reason on the connector; a snapshot of 2 then 1 records
  removed the missing one and an empty snapshot was refused; forgetting one message removed only the memory drawn
  from it.
- **Not yet (then):** records mode — built next, below.

## Status (2026-12-03, latest): phase 3 records mode built

- **Server:** `POST /projects/{id}/records/{connector}` `{table, entityType?, idColumn?, nameColumn?, relations:
  [{column, table, predicate?, entityType?}], upserts: [row], deletes: [id], runId?}`
  (`source_sync::sync_records`). Rows go through the same ledger as documents, so unchanged rows are no-ops and
  deletes and snapshot runs (`…/sync/{connector}/finish`) work the same.
- **Graph, no LLM** (`knowledge_graph::store_record_graph`):
  - Each row is an entity of `entityType` (default: the table name made singular), named by `nameColumn` (default:
    name, title, full_name, …, else "<type> <id>").
  - Each other column is a fact, and every row also gets `listed_in: <connector>/<table>`.
  - Each relation is a link to the entity of the row whose id the column holds.
  - Rows are found again by (connector, table, id) in `llmwiki_kg_records`, not by name, so two customers called
    "Acme" stay apart.
  - A row whose name matches an entity that documents already mention, and that no other row claims, joins it, so
    CRM rows connect to what the wiki says.
  - A row pointed at before it is synced is a placeholder ("customer c1"); when it arrives, its name and the
    statements that pointed at it are updated.
  - A changed value closes the old fact (kept as history) and opens the new one, as for documents.
- **Passages:** each row is also a small Markdown file marked `source_mode: records`. Ingest only indexes its
  passage, with no wiki pages and no LLM (`src/lib/record-source.ts`). Evidence is cut the way the passage index cuts
  it, so facts cite real passages. The graph's LLM build skips these sources.
- **SDK:** `MemoryClient.sync_records(...)` and `agilitas_mind(mode="records", records={table: {entity_type,
  name_column, relations}})`. Foreign keys come from dlt's `references` table hint, which `sql_database(...,
  resolve_foreign_keys=True)` fills from the database; given relations are added to them. A table's single primary
  key is the id; compound keys are joined as `_record_id`. Managed connectors accept mode `records` (Settings →
  Connectors, mapping under `config.mapping.records`).
- **Checked end to end** on the local web app with a two-table SQLite database (customers, orders with a foreign
  key) through `sql_database` and `sync_snapshot`:
  - 7 entities and one `customer` relation per order. Orders were loaded before customers, and every relation still
    resolved to the customer's name.
  - 7 passages indexed with no LLM call and no wiki pages; every evidence row matches a passage.
  - After changing a plan and deleting an order, a reload updated 1 row and removed the order with its 3 facts, and
    the old plan was closed. A third run changed nothing.
  - Graph search for "Which orders did Halcyon Freight place?" returns the customer and its orders with evidence.
- **Not yet:** ready-made Notion / Slack / Google Drive kinds in the Connectors UI (today: `rest_api` configs or
  client-side pipelines), and multi-column foreign keys (single-column only).
- **Since then (2026-12-04):** CSV sources import as records, and a "SQL database" connector kind syncs a
  database on a schedule. See `plans/reliable-knowledge-graph.md`, status section.

## 5. Plan and checks

| Step | Work | Done when |
|---|---|---|
| 1 | Ledger table + `POST …/sync/{connector}` (documents mode) + delete job kind in the worker | Same batch twice → second all `unchanged`; changed row → one new ingest job; tombstone → file, pages and passages gone |
| 2 | `llmwiki.dlt` destination (documents + messages modes), timestamp normalisation, terminal errors | The §2 spike pointed at a real server: run 1 adds 2 docs, run 2 updates 1 / deletes 1 / adds 1, run 3 sends nothing |
| 3 | Examples: Notion (Cognee's `notion_source` row shape), filesystem folder of Markdown/PDF, Slack → memories | Each syncs into a test project and answers a question with a citation back to the source URL |
| 4 | Connector worker + UI (phase 2) — **done** | A scheduled sync shows runs and counts on the connector in Settings → Connectors |
| 5 | Records mode (phase 3) — **done** | A two-table SQL source yields entities and one relation per foreign key, no LLM calls |

## 6. Risks and open questions

- **Cost:** every changed document is one two-step ingest (two LLM calls). Large first syncs (Notion caps at 10k rows in Cognee)
  need a budget/preview ("this sync will ingest 4,312 documents") and the ingest queue's pause.
- **Rate limits** are dlt's problem on the source side; ours is the ingest queue, already serial with retries.
- **Edits to synced files in the app** would be overwritten on the next change upstream. Mark synced sources read-only in the
  Sources view, or keep local edits as wiki pages only.
- **Privacy:** messages mode writes memories as the key owner (private by default on the server); documents become shared
  project knowledge. The connector config must say which.
- **Deletes across lanes:** a tombstone in messages mode should forget the stored message and the memories extracted from it —
  needs a link from memories to their source message ids (today only `session_id` and `quote`).
