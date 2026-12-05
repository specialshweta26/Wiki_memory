# Data Intelligence: schemas → business meaning → ontology → knowledge graph

Status: phase 1 building (2026-12-05). Builds on in-app connectors
(plans/in-app-connectors.md) and the records graph (plans/reliable-knowledge-graph.md).

## Goal

Connect to the organization's databases, understand what the tables mean to
the business, let people and agents shape an ontology from that, turn the
approved model into the knowledge graph, and answer "what data should I look
at for this business question?" with tables, columns, joins, measures, gaps and
diagrams. Every interpretation says whether it was inferred, verified or
approved; every graph fact stays traceable to its source row.

## The eight capabilities and where they live

| # | Capability | Phase 1 (now) | Later |
|---|---|---|---|
| 1 | Universal connectivity | Connector kinds: PostgreSQL, MySQL/MariaDB, SQL Server, SQLite, Oracle, Snowflake, BigQuery, Redshift, Databricks, DuckDB (any SQLAlchemy URL), MongoDB; REST APIs, GitHub, folders. Drivers are installed on the runner. | Elasticsearch, data-lake files (Parquet/Delta) |
| 2 | Schema discovery | "Scan schema" on any connector: tables, columns, types, keys, foreign keys, row counts, distinct counts; snapshots kept, so changes between scans are listed (schema evolution). | Constraint and data-quality profiling |
| 3 | Business semantics | The model reads the schema (names, types, keys, a few sample values) and proposes, per table, a business name, description, concept and role (fact, dimension, master, event, link, reference); per column, a business name, meaning and kind (identifier, dimension, measure, date, attribute, PII); candidate KPIs. Each carries confidence and status inferred → verified/edited by a person. | Cross-source conflict detection beyond same-name concepts |
| 4 | Ontology management | Ontology Studio: entity types (description, synonyms, parent for hierarchies, attributes, mapped tables), relations (from, to, cardinality, mapped foreign keys), metrics (formula over mapped columns), rules. Create, edit, delete; "Propose from schema" drafts one. Versions with draft → approved, history, diff summary and rollback. Approving writes `ontology.json` (used by extraction) and the table → entity type mapping used by records sync. | Multi-step approval roles |
| 5 | Knowledge graph generation | Records sync already turns rows into entities, foreign keys into relations and shared values into entities, with provenance per row; approved mappings name those entities by business type (Customer, Sales Order). | — |
| 6 | Requirement-based discovery | "Ask about your data": a business question → concepts, recommended tables and columns (with why), joins, measures/KPIs, missing data to source, and investigation steps clearly marked as hypotheses, not proven causes. Grounded: names not in the catalog are dropped. | Saved investigations |
| 7 | Lineage | Source → table → business entity → graph (counts), table → table (foreign keys), metric → columns; ontology version → graph. | Transformation lineage from SQL views/dbt |
| 8 | Visualization | Diagrams (Mermaid): schema ER, business ontology, lineage, and the subgraph a recommendation uses. | Interactive editing on the canvas |

## Surfaces

- App: a **Data** view with tabs Sources & schema, Business meaning,
  Ontology studio, Ask, Lineage.
- API (`/api/v1/agent/projects/{id}/data/…`), SDK and an agent tool
  (`data.recommend`) so agents get the same answers.
- Access: only projects the person can open; scans and edits need write
  access; data stays in the project.
