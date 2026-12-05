# In-app connectors (no terminal)

Status: building (2026-12-05).

## Problem

Every connector kind (folder, SQL database, REST API) only ran when someone
started `python -m llmwiki.connector_worker` in a terminal, with secrets set
as environment variables and referenced as `"env:NAME"`. The form asked for
an environment variable name instead of a password, a REST API needed raw dlt
JSON, and a folder had to be typed as a server path. Nothing told the person
whether a runner was even alive.

## Design

One generic path for every kind; nothing in the server or the UI is specific
to SQL.

1. **Connector catalog.** A connector kind is declared once, in Python, with
   `@register_connector(...)`: id, label, description, category, default mode
   and a list of typed fields (`text`, `secret`, `number`, `select`, `folder`,
   `list`, `json`, `toggle`). It also says how to build the dlt source and,
   optionally, how to `discover` what it can sync (tables and columns,
   endpoints, files). The runner publishes the catalog to the server; the UI
   renders every form from it. Built in: folder, SQL database (Postgres,
   MySQL, SQLite, SQL Server, or a URL), REST API (simple form), GitHub.
   Developers add kinds in their own module and list it in
   `LLM_WIKI_CONNECTOR_PLUGINS`; they appear in the app's dropdown.
2. **Secrets in the app.** Fields of type `secret` are typed in the form,
   encrypted at rest (AES-256-GCM, key in `LLM_WIKI_SECRET_KEY` or a 0600 key
   file in the data dir) and never sent back to a browser — only "saved".
   The runner receives them when it claims a run or a probe, over the worker
   token. `env:NAME` still works for operators who prefer it.
3. **Managed runner.** The server starts the connector runner itself when a
   Python with `llmwiki` and `dlt` is found (`LLM_WIKI_CONNECTOR_PYTHON`, or
   auto-detected), restarts it if it dies, and reports its state in Settings
   → Connectors. Running it by hand on another machine still works.
4. **Probes.** "Test connection", "Load tables" and "Browse folders" are short
   jobs the runner answers within seconds; the form turns the answer into
   checklists and dropdowns (which tables, the title column of each, which
   columns become shared values).
5. **Developers.** The same operations are an API under
   `/api/v1/agent/projects/{id}/connectors` (catalog, list, create, probe,
   run, delete) usable with an API key, in the Python SDK
   (`client.connector_*`), and as tools in the agent integrations; custom
   kinds via `register_connector`.
