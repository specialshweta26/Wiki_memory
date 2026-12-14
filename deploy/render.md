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
   - `LLM_WIKI_ADMIN_EMAIL`, `LLM_WIKI_ADMIN_PASSWORD`: the first admin, created on the first start. The password must contain at least 10 characters.
   - `LLM_WIKI_LLM`, `LLM_WIKI_EMBEDDING`: the models, as JSON (see `server.example.env`).
4. **Apply.** The first server build compiles the Rust server in Docker and takes a while.
5. Open `https://memoryx.onrender.com` (the web service's URL) and sign in as the admin.

## Connect an MCP client

In **Settings → API + MCP**, create a personal API key. Point your client's
Streamable HTTP connection at `https://memoryx.onrender.com/mcp` and set its
`Authorization: Bearer lwk_…` header to the key. The hosted tools use your project
permissions. Pass `project_id` on project calls when you need a project
other than the default.

## Agents and products (API keys, webhooks)

Same keys page (**Settings → API + MCP → Manage keys**):

- **Service key** for a product with many end users: send each end user's id
  as `userId` and their memories stay apart. Give it only the scopes it
  needs (for example memory read and write) and, if you like, an expiry, its
  own request rate and a daily quota.
- **Webhooks**: an `https://` endpoint that receives memory changes, signed.
  Render web services have public addresses, so a receiver hosted on Render
  works; private and internal addresses are refused.
- **API description** for other languages: `https://memoryx.onrender.com/api/v1/agent/openapi.json`.
- Default limits for keys without their own: `LLM_WIKI_RATE_PER_SECOND`
  (20) and `LLM_WIKI_RATE_BURST` (60) on the web service. They are shared by
  every instance through Postgres.

See `sdk/AGENT-INTEGRATION.md` for the details.

## Storing project files in a bucket (optional)

By default the server keeps project files on its Render disk. A bucket adds
a version history for every file (restore earlier versions) and lets more
than one server instance run, since the files no longer live on one disk.
Any S3-compatible store works; Cloudflare R2 has no download fees.

1. In Cloudflare: **R2 → Create bucket** (e.g. `memoryx-files`), then
   **Manage R2 API tokens → Create API token** with *Object Read & Write* on
   that bucket. Note the access key ID, the secret, and your account ID.
2. On the `memoryx` service in Render, set:
   - `LLM_WIKI_STORAGE` = `s3://memoryx-files/memoryx`
   - `LLM_WIKI_S3_ENDPOINT` = `https://<account-id>.r2.cloudflarestorage.com`
   - `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` = the token's keys
3. Redeploy. On start the server says `durable files in s3://…` in its log,
   and adopts existing projects into the bucket the first time it opens them.

For AWS S3 leave `LLM_WIKI_S3_ENDPOINT` empty and set `LLM_WIKI_S3_REGION`
to the bucket's region. The disk stays useful as the server's working copy.
To run several server instances, remove the disk from the service (Render
does not scale services with a disk): each instance then keeps its working
copy on its own storage and pulls what the others changed from the bucket.

## What differs from running it on your own machine

- **Neo4j runs as its own private service**, not started by the server, because
  Render services cannot start Docker containers. It has no password but is
  reachable only on Render's private network, and only over HTTP (Bolt is off).
- **MinerU is off** (`LLM_WIKI_MINERU=off`): Render has no GPUs. PDFs are read
  with PDFium. To use MinerU, run it on a GPU machine and set
  `LLM_WIKI_MINERU` to its URL.
- **Connectors** run inside the server's container, with drivers for Postgres,
  MySQL and Databricks preinstalled (`Dockerfile.server`). Add others there.
- **One server instance** unless project files are in a bucket (above): a
  Render disk belongs to one instance. Scale imports with more ingest workers.
- Render gives service addresses as `host:port`. The server and worker accept
  that form for `LLM_WIKI_INTERNAL_URL`, `LLM_WIKI_NEO4J` and
  `LLM_WIKI_SERVER_URL`. The server takes its public URL from
  `RENDER_EXTERNAL_URL` (so sign-in cookies are secure over HTTPS).

## Moving existing data

The Blueprint starts empty. To bring a local installation over, restore a
`pg_dump` of the local database into `memoryx-db` (Render dashboard →
database → connection details), and copy the data folder's `workspaces/`
onto the server's disk (`/var/lib/llm-wiki/data`), e.g. with Render's shell.
