# Agilitas-Mind on Google Cloud

One VM runs the server, Postgres (pgvector) and Caddy (HTTPS). Files and the
database live on a persistent disk, and are backed up to Cloud Storage every
night.

```
Browser ──HTTPS──▶ Caddy ──▶ llm-wiki-server ──▶ Postgres + pgvector
                                     │
                    persistent disk /srv/llm-wiki (workspaces, settings, db)
                                     │ nightly
                              Cloud Storage bucket (backups)
```

Why a VM, not Cloud Run: the server keeps chat streams and sessions in
memory, so it must run as a single instance with a normal filesystem. A VM
with a disk is the cheapest way to get that. Cloud Run would need Filestore
for the files (from about $200/month) and a single instance anyway.

## Cost (asia-south1, approximate, before tax)

| Item | Monthly |
|---|---|
| VM e2-standard-2 (2 vCPU, 8 GB) | ~$55 |
| Disks: 50 GB data + 30 GB boot (pd-balanced) | ~$9 |
| Static IP | ~$3 |
| Backups bucket, Secret Manager, Artifact Registry | ~$1–3 |
| Cloud Build | ~$0.50 per image build |

Model API usage (chat, embeddings) is billed by your model provider.

## Deploy

1. Choose a domain name, for example `wiki.yourcompany.com`.
2. Write the model settings to two local files, never committed (same JSON as `server.example.env`):
   - `llm.json`, for example `{"provider":"openai","apiKey":"…","model":"…","maxContextSize":200000}`;
   - `embedding.json`, for example `{"enabled":true,"endpoint":"https://api.openai.com/v1/embeddings","apiKey":"…","model":"text-embedding-3-large"}`.
3. Run:
   ```bash
   PROJECT=<gcp-project> DOMAIN=wiki.yourcompany.com ADMIN_EMAIL=you@yourcompany.com \
   ORG_NAME="Your company" LLM_JSON=./llm.json EMBEDDING_JSON=./embedding.json \
   deploy/gcp/deploy.sh
   ```
4. At your DNS provider, add an A record for the domain pointing to the IP the script prints. Caddy then obtains the HTTPS certificate on its own.
5. Read the generated admin password:
   ```bash
   gcloud secrets versions access latest --secret llm-wiki-admin-password
   ```
   Then sign in at `https://wiki.yourcompany.com`.

**Updating:** run `deploy.sh` again. It builds a new image tagged with the current commit and restarts the VM's containers. Data on the disk is kept.

## Storage

Everything lives under `/srv/llm-wiki` on the `llm-wiki-data` disk. The disk survives VM deletion (`auto-delete=no`).

| Folder | What it holds |
|---|---|
| `data/workspaces/users/<id>/Personal/` | Each person's workspace and the projects they create in it |
| `data/workspaces/shared/<id>/<Name>/` | Shared workspaces |
| `data/settings/<user>/` | Per-user app settings |
| `postgres/` | Search index, knowledge graph, history, memories, accounts |
| `secrets/` | Written at boot from Secret Manager (mode 600) |

**Backups** run at 02:30 UTC:
- a `pg_dump` to `gs://<project>-llm-wiki/postgres/`, kept for 30 days;
- a mirror of `data/` to `gs://<project>-llm-wiki/data/`.

**Restore:** `pg_restore` the dump into the `db` container, then `gcloud storage rsync` the `data/` copy back.
