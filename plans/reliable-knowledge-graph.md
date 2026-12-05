# Reliable memory and knowledge graph (2026-12-04, research)

How Cognee turns structured data into a graph with dlt, what research says makes agent memory and knowledge
graphs reliable, where Agilitas-Mind stands after dlt phases 1–3 (see `plans/dlt-integration.md`), and what to
build next.

## 1. How Cognee's dlt path works

Read from the docs page and from the source in `cognee/tasks/ingestion/` on the `dev` branch.

- **Inputs.**
  - `cognee.remember(...)` / `add(...)` accepts a dlt resource or source, a connection string (SQLite, Postgres,
    MySQL, MSSQL, Oracle), or a CSV file.
  - CSV files go through `dlt_csv_loader`, which sniffs the delimiter from the first lines.
  - Snowflake and BigQuery need a hand-built `sql_database(..., resolve_foreign_keys=True)`.
  - Over HTTP, connection strings are refused unless the server sets `ALLOW_DATABASE_INGESTION=true`.
- **Staging.** dlt loads the data into a per-dataset staging database (`dlt_database_<name>`). Cognee then reads
  back the rows, primary keys and foreign keys from that database.
- **No LLM for rows.** Relational rows skip chunking, entity extraction and summarisation. The graph is built
  only from schema metadata and cell values.
- **Node types** (all ids are `uuid5`, so re-emitting a node is idempotent):
  - **`DltRow`**: one per row, named `table:pk`.
    - Its text is `Table: <t>` / `Row Data:` followed by one `key: value` line per cell
      (`_build_schema_context_text` in `resolve_dlt_sources.py`).
    - It is embedded in its own vector collection, kept out of document-chunk search. Hybrid and temporal search
      read that collection.
  - **`SchemaTable`**: one per table. It holds the columns, primary key, FKs, sample rows and a row count. It is
    linked from rows by `is_row_of`. If the table name exactly matches an ontology class, it also gets a
    `realizes` edge to that class.
  - **`SchemaColumn`**: one per column (`table:column`), linked to its table by `is_column_of`. It lets a search
    ask "every value of `genre:name`".
  - **`SchemaRelationship`**: one per FK definition, connected to tables by `has_foreign_key` and
    `references_table` edges.
  - **`ColumnValue` / `DltColumn`**: one shared node per unique (table, column, value). Each row has an edge to it
    named after the column, so rows with the same value meet at one node. Key and FK columns get no value nodes.
  - **`Timestamp`**: shared time nodes for date-like cells, normalised to UTC. These let temporal search rank rows
    inside the question's time window first.
- **Foreign keys.**
  - Row-to-row edges are named `<fk columns>_references_<table>` (for example `dept_id_references_departments`).
  - An edge is made only when **both rows are loaded by the same `add()` call**. A target missing from that call
    is logged and skipped.
  - Loading related tables in separate calls does not help: the second call is skipped as "already ingested".
- **Updates and deletes.**
  - The source is one record with id `dlt_source:{dataset}:{source}`. A plain re-add is a **no-op even if the data
    changed**.
  - Re-ingesting needs `incremental_loading=False` (or `update()`). The next `cognify` then **purges every artifact
    of the source and re-emits the current rows** (`purge_stale_dlt_source_artifacts.py`).
  - Deleted rows disappear, and so do **old values: there is no history**.
  - Until the re-cognify finishes, search returns the old rows.
- **Costs called out by the docs.** Value nodes and time edges add one embedding per unique value and per column,
  and they inflate the graph. Both can be switched off (`DLT_COLUMN_VALUE_COLUMNS`, `DLT_TEMPORAL_COLUMNS`).

## 2. What makes memory and knowledge graphs reliable (research)

- **Bi-temporal, non-lossy facts** (Zep / Graphiti):
  - Each fact has two timelines: when it was true in the world, and when the system learned it.
  - A contradicted edge is **invalidated, not deleted**, so the history stays queryable.
  - Entities are resolved against existing ones (embedding candidates, then LLM confirmation) before they are
    written.
  - The cost is a cascade of LLM calls per message: extraction, resolution, temporal parsing and invalidation.
- **Provenance on every node and edge.** Several 2026 preprints (unreviewed) make citations mandatory:
  - *Agent Zero Memory* uses citation-locked memory.
  - *MemORAI* stores source turns on each edge.
  - *RAGA* also logs **why two entities were merged**. It measures "provenance coverage", the share of graph
    objects traceable to a source chunk, as a health metric.
- **Entity resolution is where real graphs fail**, more than extraction. Practitioner guidance treats it as
  continuous work, since a one-off clean-up decays as new sources arrive.
- **Graphs help aggregation and association, not detail lookups.**
  - HippoRAG 2 (personalised PageRank over a passage+entity graph) gains most on associative, multi-hop questions
    while keeping factual recall.
  - A systematic RAG-vs-GraphRAG study (unreviewed) finds graph methods help with "distributed" questions, while
    plain RAG stays stronger for detail-oriented retrieval.
  - Takeaway: keep both retrieval paths, as Agilitas-Mind does.
- **Numbers need a query engine.** Neither vectors nor graph traversal answer "total order value per customer
  last quarter" reliably. Cognee doesn't attempt it either.

## 3. Where Agilitas-Mind is already ahead of Cognee's dlt path

| Concern | Cognee | Agilitas-Mind (records mode, `source_sync.rs` + `knowledge_graph.rs`) |
|---|---|---|
| Re-running a sync | No-op unless forced; forced re-ingest purges and rebuilds the whole source | Per-row ledger keyed by content hash: unchanged rows are no-ops, changed rows rewrite only their own facts |
| Deletes | Only by re-ingesting the whole source | Per row (`deletes`, dlt `hard_delete`), and full loads via `…/finish` with a guard that refuses an empty run |
| FK across calls / out of order | Edge dropped if the target isn't in the same `add()` | Placeholder entity ("customer c1"), renamed (with the statements pointing at it) when the row arrives |
| History | Old values purged | Bi-temporal facts: a changed value closes the old fact (`invalid_at`) and opens the new one; evidence tied to passage hashes |
| Rows ↔ documents | Separate worlds (only table ↔ ontology class) | A row named like an entity that documents mention, and that no other row claims, joins it |
| Same name, different rows | Distinct by key | Distinct by key (`llmwiki_kg_records`), name disambiguated |
| LLM cost | None for rows | None for rows; ingest only indexes the row's passage |

## 4. Gaps, in priority order

Verified in our code:
- Entity matching is `canonical_key` + `alias_keys` + `phonetic_key`. There is no embedding-based resolution and
  no merge log.
- Graph facts close only when their evidence is retired. Two documents stating different values for the same
  single-valued relation both stay valid: nothing detects the contradiction.

| # | Gap | Why it matters | Effort |
|---|---|---|---|
| 1 | ✅ **CSV files → records mode** (built 2026-12-04, see below). A `.csv` dropped in sources goes through LLM ingest today. | Expensive and lossy for tabular data; Cognee routes CSV to its relational loader. Reuse `sync_records` with the header as columns and the first column or an `id` column as key. | S |
| 2 | ✅ **SQL database connector kind** (built 2026-12-04, see below). in Settings → Connectors. The connection string is `env:NAME` on the worker; optional table list; records mode by default. | Postgres/MySQL works today only from a script. | S |
| 3 | ✅ **Table / schema entities.** One entity per synced table, with columns, key, FKs and row count in its description. `listed_in` points at it instead of a plain string. | The agent can discover what structured data exists ("what do we know about customers?"), like Cognee's `SchemaTable`. | S |
| 4 | ✅ **Contradiction handling for single-valued relations from documents.** The ontology marks relations `functional` (CEO, headquarters, price). When a fact with a newer `valid_from` arrives for the same subject+predicate, the older one gets `valid_to`; conflicts with no dates are listed for review. | Today "CEO is A" and "CEO is B" are both current. This is Graphiti-style invalidation, but rule-based, with an LLM only for undated ties. | M |
| 5 | ✅ (partly: no embeddings) **Entity resolution beyond names.** Embedding candidates over entity names and descriptions, LLM adjudication only for ambiguous pairs, and a type-compatibility check before a record joins a document entity (a `customer` row must not join a `place`). Add a merge log with the reason, and un-merge. | False merges silently corrupt every answer that touches them; missed merges split facts. RAGA and Graphiti both treat this as core. | M–L |
| 6 | ✅ **Categorical values and dates in records.** Low-cardinality columns (country, status, plan) become shared value entities so traversal finds "customers in Norway". Date columns set the fact's `valid_from` / event time. | Matches Cognee's `ColumnValue` and `Timestamp` nodes, but opt-in per column to avoid graph bloat. | S–M |
| 7 | ✅ **Structured query tool for aggregates.** Keep synced rows as JSONB, one table per connector table, and give the agent a read-only, parameterised query tool (filters, group-by, sum/count), with results cited to the rows. | Counts and sums are where graph and vector answers are least reliable. | M–L |
| 8 | ✅ (LongMemEval not added) **Graph health report.** Provenance coverage (share of current facts with live evidence), duplicate-entity rate (near-identical names and embeddings), open contradictions, placeholder entities never filled, orphan entities. Shown per project. | Reliability you can't measure decays. Pair it with the existing LoCoMo harness and add LongMemEval for memory. | M |
| 9 | ✅ **Composite foreign keys.** Multi-column FKs; today single-column only. | Needed for order lines and similar join tables. | S |

**Suggested order:** 1 → 2 → 3 (cheap, they finish the structured-data story), then 4 and 5 (the main reliability
work), then 8 to measure it, with 6, 7 and 9 as demand shows.

## Status (2026-12-04): gaps 1 and 2 built

- **CSV → records.**
  - A `.csv` source with a header and at least two columns is imported by `commands/csv_records.rs`
    (`records_import_csv`, desktop command and web bridge) instead of LLM ingest.
  - The delimiter is sniffed from the first 20 lines (`,` `;` tab `|`), and a repeated header gets `_2`.
  - The key is an `id` column, else the first column when its values are unique, else the row number.
  - Rows go through `sync_records` under connector `csv`, table `<file name>-<path hash>`, with the entity type
    being the file name made singular. Ingest then indexes each row's passage (`src/lib/csv-records.ts`, hooked
    in `ingest.ts`).
  - Each import is a full load: changed rows are updated, rows gone from the file removed. Deleting the CSV
    removes its records (`records_remove_csv`, from `removeSourceFromIndex`).
  - Files with no header, a single column, more than 5,000 rows, or no source index fall back to document ingest.
- **SQL database connectors.**
  - Settings → Connectors → "SQL database (on the worker)": the name of an environment variable on the worker
    holding the connection string (stored as `config.connection = "env:NAME"`; a pasted string is refused), an
    optional table list and schema, and records mode by default.
  - The worker runs dlt `sql_database(..., resolve_foreign_keys=True)`, so foreign keys become relations. Each
    run is a full load (run id, then `…/finish` per table), so rows deleted upstream are removed.
  - `postgres://` URLs are accepted, and the worker needs the database driver (`psycopg2-binary`, `pymysql`, …).
- **Deletes are immediate for search and the graph.** A ledger delete (row tombstone, snapshot finish, CSV
  re-import or removal) now removes the record's passage and graph facts on the spot. The queued cascade still
  removes wiki pages afterwards.
- **Checked on the local web app:**
  - A `;`-separated `employees.csv`: 3 rows → 12 facts; a re-import changed nothing; after an edit and a removed
    row it reported 1 updated and 1 deleted, and the graph showed the new city.
  - A Postgres database (customers, orders with a foreign key) through a saved `sql_database` connector, run with
    the worker's code: 7 added; after a plan change and a deleted order, 1 updated and 1 deleted; then no change.
  - The connector card, the scheduled claim and the CSV path through the ingest queue were not exercised live
    (the project's queue was busy with a large PDF); they share code that the tests cover.

## Status (2026-12-05): gaps 3–9 built

- **Table entities (3).** Every synced table has an entity `<connector>/<table> table` (type `dataset_table`) whose
  description lists its row count, columns, key and links; each row's `listed_in` points at it.
- **Shared values and dates (6).**
  - `valueColumns` (records API, `records={table: {value_columns: [...]}}` in the SDK) turns a column's values into
    shared entities (`country: Norway`). A value joins an existing document entity of a compatible type.
  - CSV imports pick such columns automatically: repeated, short, non-numeric, non-date text.
  - A cell that is a date dates its fact (`valid_from`).
- **Composite foreign keys (9).** A relation may give `columns: [...]`; the target id is the values joined with `:`
  (as the SDK keys compound primary keys). dlt `references` with several columns map to it.
- **Exact counts and sums (7).**
  - Records mode also keeps each row as JSON (`llmwiki_record_rows`). `records_query` answers filters, group-by,
    count/sum/avg/min/max and sorted rows with one parameterised statement (column names and values are always
    parameters).
  - In chat, a counting question (or the planner choosing `records.query`) makes the model write a structured query,
    never SQL. The exact result is added as a cited reference.
  - Also exposed: `GET …/records/tables`, `POST …/records/query`, the `records.query` tool, and
    `MemoryClient.record_tables()` / `query_records()` in the SDK.
- **Contradictions (4).**
  - One-value relations: a default list (ceo, headquarters, founded, price, status, owner, …) plus ontology relations
    marked `"functional": true`.
  - After each source's graph build, disagreements are checked. If all are dated, the newest wins and the others get
    `valid_to`: kept, ranked lower in graph search, and shown to the agent as "until … replaced by a newer
    statement".
  - Undated disagreements are listed (`llmwiki_kg_conflicts`) and settled with "Keep this".
- **Entity resolution (5).**
  - Candidate pairs come from an alias match, the same name without company suffixes ("Acme" / "Acme Corp"), or the
    same sound. Types must be compatible (families such as customer ~ organization, country ~ place), and two
    different synced rows are never proposed.
  - A record only joins a document entity of a compatible type, so a customer "Mercury" stays apart from the planet.
  - Merges move facts, records and names to the entity kept. A fact the kept entity already states folds into it,
    with its evidence. Each merge is logged with its reason (`llmwiki_kg_merges`) and can be undone; an undone merge,
    or a "keep apart", is remembered (`llmwiki_kg_merge_decisions`).
  - "Review with AI" asks the model about up to 20 pairs. It merges those judged the same with confidence ≥ 0.85,
    keeps apart those clearly different, and leaves the rest as suggestions.
  - Not done: embedding-based candidates (names and aliases only).
- **Health (8).**
  - Settings → Graph health (desktop and web) shows: share of current facts with a live source, open contradictions,
    facts ended by newer ones, likely duplicates, merges, unfilled placeholders, entities with no facts, and facts by
    origin.
  - API: `GET …/kg/health`, `…/kg/conflicts`, `…/kg/duplicates`; `POST …/kg/conflicts/check`, `…/kg/conflicts/resolve`,
    `…/kg/merge`, `…/kg/unmerge`, `…/kg/keep-apart`, `…/kg/resolve`.
  - Not done: a LongMemEval run (LoCoMo remains the memory benchmark).
- **Checked live (test server on port 8081, real data):**
  - The Postgres demo re-synced into the new shape: table entities, `country` value entities, and exact totals
    through `…/records/query`.
  - Asked "total order amount per customer, and how many orders are still open?", chat ran one exact query (sum of
    amount by customer_id) and answered 60,000 / 3,200 and 2 open. Before this step, the same question added numbers
    from passages and misattributed an order.
  - On the Company project's document graph: 100% source coverage; 3 duplicate pairs (TPMS ~ Tire Pressure
    Monitoring System, Lucid Mobile App ~ mobile app, Trojan Battery Company LLC ~ Trojan Battery); and one
    contradiction that exposes an extraction error ("Lucid Air founded: Lucid Mobile App"). The model review merged
    nothing on a dry run: it agreed on TPMS and judged the other two different.
- **Tests:**
  - Postgres tests cover table and value entities, the type check, fact dates, composite keys, counts and sums,
    contradictions (dated and undated), merge with fold, undo, and health.
  - Records written before this round refresh once on their next sync, because the row shape version is part of each
    row's hash.

## Sources

- Cognee, dlt integration docs: https://docs.cognee.ai/integrations/dlt-integration
- Cognee source (`dev` branch): https://github.com/topoteretes/cognee
  - `cognee/tasks/ingestion/dlt_schema_graph.py`
  - `cognee/tasks/ingestion/resolve_dlt_sources.py`
  - `cognee/tasks/ingestion/purge_stale_dlt_source_artifacts.py`
- Rasmussen et al., *Zep: A Temporal Knowledge Graph Architecture for Agent Memory* (2025):
  https://arxiv.org/abs/2501.13956
- Graphiti: https://github.com/getzep/graphiti
- *Provenance-Aware Long-Term Memory for LLM Agents* (Agent Zero Memory), preprint, unreviewed:
  https://arxiv.org/html/2608.29606v1
- *RAGA: Reading-And-Graph-building-Agent*, preprint, unreviewed: https://arxiv.org/html/2605.17072
- Gutiérrez et al., *From RAG to Memory: Non-Parametric Continual Learning for LLMs* (HippoRAG 2):
  https://arxiv.org/abs/2502.14802
- *RAG vs. GraphRAG: A Systematic Evaluation and Key Insights*, preprint, unreviewed:
  https://arxiv.org/pdf/2502.11371
