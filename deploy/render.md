# Deploying on Render

`render.yaml` at the repository root is a Render Blueprint. It creates:

| Render resource | What it runs | Plan in the Blueprint |
|---|---|---|
| Web service `memoryx` | Web app + API (`Dockerfile.server`), with a 10 GB disk for project files | standard |
| Background worker `memoryx-ingest-worker` | Builds wikis from imported files (`Dockerfile.worker`) | starter |
| Private service `memoryx-neo4j` | Neo4j Community 5.26 for Cypher (Graph → Cypher), 10 GB disk | standard |
| Postgres `memoryx-db` | Postgres 16; the server enables pgvector itself | basic-1gb |

All of these are paid Render plans (disks need one). Change the plans in
`render.yaml`, or in the dashboard, before launching.

## Launch

1. Push this repository to GitHub (Render reads `render.yaml` from it).
2. In Render: **New → Blueprint**, connect the repository, pick the branch.
3. Fill in the values Render asks for:
   - `LLM_WIKI_ADMIN_EMAIL`, `LLM_WIKI_ADMIN_PASSWORD`: the first admin, created on the first start.
   - `LLM_WIKI_LLM`, `LLM_WIKI_EMBEDDING`: the models, as JSON (see `server.example.env`).
4. **Apply.** The first server build compiles the Rust server in Docker and takes a while.
5. Open `https://memoryx.onrender.com` (the web service's URL) and sign in as the admin.

## What differs from running it on your own machine

- **Neo4j runs as its own private service**, not started by the server, because
  Render services cannot start Docker containers. It has no password but is
  reachable only on Render's private network, and only over HTTP (Bolt is off).
- **MinerU is off** (`LLM_WIKI_MINERU=off`): Render has no GPUs. PDFs are read
  with PDFium. To use MinerU, run it on a GPU machine and set
  `LLM_WIKI_MINERU` to its URL.
- **Connectors** run inside the server's container, with drivers for Postgres,
  MySQL and Databricks preinstalled (`Dockerfile.server`). Add others there.
- **One server instance.** Its disk holds the project files, and a Render disk
  belongs to one instance. Scale imports with more ingest workers instead.
- Render gives service addresses as `host:port`. The server and worker accept
  that form for `LLM_WIKI_INTERNAL_URL`, `LLM_WIKI_NEO4J` and
  `LLM_WIKI_SERVER_URL`. The server takes its public URL from
  `RENDER_EXTERNAL_URL` (so sign-in cookies are secure over HTTPS).

## Moving existing data

The Blueprint starts empty. To bring a local installation over, restore a
`pg_dump` of the local database into `memoryx-db` (Render dashboard →
database → connection details), and copy the data folder's `workspaces/`
onto the server's disk (`/var/lib/llm-wiki/data`), e.g. with Render's shell.
